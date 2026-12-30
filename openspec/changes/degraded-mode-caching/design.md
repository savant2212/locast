# Design

## Context

See proposal.md — Why for the incident history, topology (desktop library without uptime SLA ↔ VPS server), and the capacity facts. The stacked change `library-availability-resilience` must land first: it supplies the per-root health state (ok/degraded, last successful scan) this design consumes, and the corrected availability semantics (no mass-flagging on failed walks; re-discovery clears flags).

Current-state facts that shape the approach:

- `stream.rs` serves `GET /api/stream/{id}?quality=…`: resolves the preferred source from the catalog, checks `abs_path.is_file()` (**404 when the mount is down, before any cache lookup**), computes `source_version` = SHA-256 over the source's DB fields (path/mtime/size — resolvable **without** touching the mount), then `get_or_transcode`: whole-file ffmpeg transcode (bounded concurrency 2, 600 s timeout, single-flight per key) → atomic rename into `cache/transcode` → serve with Range/206, `no-store`.
- Eviction today: refcounted read-LRU at `cache_max_mb`; never deletes an active stream. `prewarm()` exists as Decision 4's head-pre-warm hook but has **zero production callers**.
- Quality: ladder 64/128/192/256, default 192 (Decision 5); the client requests 192 normally and only drops rungs under measured throughput scarcity.
- Numbers for the real library: 1356 files, 109 h audio, 27.6 GB source (464 FLAC / 879 MP3); full-library warm at 192 ≈ **8.8 GiB** vs the agreed **20 GiB** budget (2.3× headroom); home uplink **2–5 MiB/s** shared with household use.
- Signals for retention scoring already exist: `play_history` (completed/partial/skip per user, `event_ts`), `feedback_events` (like/dislike…), and Decision 6's decay convention (~30-day half-life).

## Goals / Non-Goals

**Goals:**

- An outage degrades coverage, never service: every track with a valid artifact keeps playing from cache; the queue keeps being planned from the cached set; recovery needs zero human action.
- The warm set maintains itself within budget: slow background fill paced to the uplink, eviction that prefers newer additions over older seldom-listened tracks.
- Playback latency is never harmed by cache maintenance (fill yields to serving, always).

**Non-Goals:**

- Caching source files or mirroring the library (transcoded artifacts only).
- Multi-rung warming: the warm set is the default rung; scarcity rungs stay on-demand.
- Client-side changes beyond verifying 503 handling; PWA offline tier (IndexedDB cache) is untouched.
- Per-user cache partitioning, cross-device cache sync, new admin pages.

## Decisions

### 1) Cache-first serving path with strict rung semantics during an outage

Reorder `serve()`: resolve source and compute the cache key **from catalog data only** → consult the cache → Ready artifact serves immediately (no mount access, Range semantics unchanged). Only a miss proceeds to the source: reachable → transcode as today; **unreachable → 503 retryable** (never 404 — the track is known, the source is just absent right now).

While degraded, the **requested rung is served strictly**: no cached artifact at that rung → 503, client skips.

- **Why strict:** the normal client requests the default rung (192), which is exactly what the warm set holds, so the degraded path hits cache ~always. Substituting a different rung (e.g., serving 192 to a client that measured scarcity and asked for 64) risks stutter on the leg the client already flagged as slow; a loud skip beats a stutter. 404 stays reserved for unknown/tombstoned tracks and "no playable source" per catalog state.
- **Alternative rejected:** silently clamping to any cached rung. Reconsider only if degraded-mode skip rates prove painful.

### 2) Artifact registry in SQLite, reconciled at startup

New table `cache_artifacts` (`cache_key` PK, `track_id`, `quality`, `source_version`, `size_bytes`, `path`, `warmed_at`, `last_served_at`), written on atomic rename and removed on eviction/delete. Startup reconciliation adopts unregistered files and drops rows whose files are gone (the cache constructor already sweeps stale temp files; the registry extends this to drift).

- **Why:** "which tracks are playable right now" must be a cheap indexed query — the sequencer asks it on every degraded refill and the status surface on every poll. A directory scan is O(entries) and racy mid-eviction. The registry also gives orphan cleanup (Decision 6) a key-based handle and cache statistics a source of truth.
- **Alternative rejected:** deriving playability from filesystem listing + key parsing. Works, but couples the sequencer to storage layout and pays the scan cost on hot paths.

### 3) Warm target: the whole catalog at the default rung, within budget

Warm set = every active track's artifact at `quality.default_level` (192), maintained while total warm bytes ≤ budget (`cache_max_mb`; real instance 20480). Full library ≈ 8.8 GiB → today the entire catalog fits with 2.3× headroom for growth.

- **Why 192 only:** Decision 5 makes it the client's normal request; scarcity rungs are rare and cheap to serve on demand. **Why whole-catalog:** at household scale the library fits, and "everything is warm" makes degraded mode indistinguishable from normal mode — the strongest form of the user's requirement. When growth eventually exceeds the budget, Decision 5's ranked eviction takes over automatically.
- **Alternative rejected:** hot-subset warming by play heat alone. Unnecessary while the catalog fits; it would also leave new albums cold until played.

### 4) Slow, event-driven fill — no library-wide batches

Fill is a throttled background queue with three trigger sources:

```
  scan discovers new/changed file ──┐
  queue refill: upcoming #1/#2 ─────┼──> fill queue ──> worker(s): concurrency ~1,
  (optional) backlog trickle ───────┘                   rate-capped, resumable
        (fast lane: head pre-warm bypasses the queue      │
         so a fresh album's first plays are never cold)  v
                                              artifact + registry row
  streaming transcodes: separate lane — fill NEVER delays a playback request
```

- **Why event-driven, not batch:** the scan already knows precisely what is new (it reports added/updated), so warming follows library change naturally at trickle pace — the user's "do not transcode whole library in one batch" constraint is native to the design. The initial 27.6 GB backlog trickles at the same throttle (≈1–2 days at conservative rates) instead of bursting the household uplink; the throttle, worker count, and backlog on/off are config.
- **Why a separate lane:** the radio outranks the reservoir, always. Fill workers hold their own small concurrency (default 1) against the streaming semaphore (2), and a playback request never waits behind fill.
- This completes Decision 4's orphaned `prewarm()` hook: queue refill calls it for the head tracks; the queue-head fast lane is the hook's original intent.

### 5) Pressure-only, retention-ranked eviction

Eviction runs **only under cap pressure**: when warm bytes exceed a watermark (e.g., 90% of budget), evict lowest retention score until back under. Score components (weights configurable):

- **Newness** — decayed recency of the track's library `added_at` (≈90-day window): the user's "newer additions win" preference.
- **Heat** — decayed aggregate listening signal across users (completed plays + persistent likes positive; early skips mildly negative), reusing Decision 6's ~30-day half-life convention: the "seldom-listened loses" preference.
- **Grace floor** — a track warmed within `grace_days` and never played scores at least at its newness level, so a just-arrived album is never the first eviction candidate (**the newborn trap**: zero history would otherwise rank it lowest).
- **Hard pins** — any user's queue membership, active stream refcount, in-flight job: never evicted regardless of score.
- Granularity is **per-track** (all of a track's artifacts go together); ties evict the larger artifact first to reclaim space faster.

- **Why pressure-only:** in normal mode an evicted track is still playable on demand — eviction only shrinks the *degraded-mode reservoir*. So there is no correctness pressure to re-rank continuously, and scoring at eviction time reads fresh DB state (heat/newness are current by definition). This kills churn (evict→rewarm oscillation) and eliminates any periodic full-catalog ranking pass. Watermark hysteresis (evict down to the watermark, not to 100%) prevents flapping at the boundary.
- **Alternative rejected:** continuous reconciler ticking over the whole catalog to converge the warm set to an ideal ranking. Same outcomes at the margins for far more machinery; revisitable if degraded-mode coverage quality ever demands proactive re-warming.

### 6) Degraded mode: plan from the cached set, freeze maintenance

On a root-health transition to **degraded** (state from `library-availability-resilience`):

- **Sequencer:** candidates restricted to *now-playable* tracks — registry has a Ready artifact at the default rung whose `source_version` matches the catalogued fingerprint. Preference machinery (inclination, genre floor, discovery, cooldowns) keeps operating **within** the restricted set; discovery/discovery-skips semantics unchanged.
- **Queue transition:** upcoming entries that are no longer playable are replaced from the cached set on the next refill (head stable while playing, per Decision 6's tail-recompute rule).
- **Freeze:** fill and eviction pause for the degraded root(s) — fill has no source to read, and evicting during an outage amputates the life raft.
- **Recovery:** healthy scan clears availability flags (predecessor change) → new/changed discoveries enqueue for fill, orphaned artifacts (registry rows whose fingerprint no longer matches the catalog) are reclaimed, and the queue re-widens to the full catalog on subsequent refills.
- **Empty cached set:** if degraded with nothing playable, the queue reports an explicit empty/degraded state — no retry loops, and the status surface shows coverage so the operator understands.

### 7) Client: 503 means skip

Verify the PWA player treats a stream 503 as skip-and-advance (it already handles stream errors as skip — confirm, adjust only if the check fails). No new client features; the degraded experience is "radio keeps playing from cache, unknown tracks skip."

### 8) Configuration

New `[cache]` section (validated at startup): `warm_enabled`, `fill_concurrency` (default 1), `fill_rate_limit`, `backlog_enabled`, `watermark_pct` (default 90), `grace_days` (default 14), score weights (newness/heat), eviction tie-break fixed. Budget reuses `[transcode] cache_max_mb` / `cache_dir`. Real instance: `cache_dir` on a persistent host disk (never the system temp dir it points at today) and `cache_max_mb = 20480`.

### 9) Visibility

`locast status` (and the existing health surface) gains: per-root health (from the predecessor), warm coverage (tracks warm / total, GiB used / budget), degraded-mode indicator, fill/evict activity counters. No new admin pages in v1.

## Risks / Trade-offs

- [Warm-set churn from shifting scores] → pressure-only eviction + watermark hysteresis + grace floor; in normal mode churn is harmless (on-demand fallback), so no proactive re-ranking is needed.
- [Fill contends with household bandwidth] → concurrency 1 + rate cap + multi-day trickle; `backlog_enabled`/`warm_enabled` knobs to throttle or stop.
- [Registry drift after manual filesystem edits] → startup reconciliation adopts/deletes rows to match disk.
- [Degraded with an empty or tiny cache] → explicit degraded queue state + coverage stats on status; the 20 GiB budget makes this a non-event for the current catalog.
- [VPS CPU during backlog fill] → bounded fill concurrency; encode work spreads over days, never races playback (separate lane).
- [Frequent file edits on the desktop churn fingerprints] → old artifacts become orphans, reclaimed by cleanup/pressure; the new version re-enters the fill queue via the scan-discovery trigger.
- [Heat aggregation across users] → household-scale cache is shared by design (keys are user-independent); per-user partitioning is explicitly out of scope.

## Migration Plan

1. Deploy `library-availability-resilience` first (health state + marking gate + flag reset); verify the real catalog self-heals.
2. Deploy this change: additive migration (`cache_artifacts`), new config section with conservative defaults, serving-path reorder.
3. Real-instance config: persistent `cache_dir`, `cache_max_mb = 20480`; enable warm + backlog trickle; observe coverage climb to ~100% over the first days.
4. Rollback: `warm_enabled = false` halts fill/eviction changes immediately; the serving reorder and registry are inert under the old behavior; migration is additive (table simply unused).

## Open Questions

- (none blocking) Initial score-weight and grace-period values are tunable config, chosen at implementation (suggested defaults: newness window 90 d, heat half-life 30 d reused from Decision 6, grace 14 d).
- (deferred) Scheduling windows for the backlog trickle (e.g., overnight-only) — a config refinement if the household link ever complains.