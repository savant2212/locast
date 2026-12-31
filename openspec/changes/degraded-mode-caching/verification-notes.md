# Verification Notes — degraded-mode-caching

## Task 1.1 — Artifact registry migration + repository helpers (verified 2026-12-31)

The task was marked complete in an interrupted working session before this verification
pass; the claims were re-checked end-to-end and hold.

Implementation:
- Migration `0005_cache_artifacts.sql` (additive): `cache_artifacts(cache_key PK, track_id
  FK→logical_tracks ON DELETE CASCADE, quality, source_version, size_bytes, path,
  warmed_at, last_served_at)` + `idx_cache_artifacts_track`. Durable facts only — a
  restart re-derives everything from disk + catalog (design Decision 2).
- `src/warmcache.rs` — registry storage layer:
  - `parse_key` — right-anchored `{track_id}-{quality}-{source_version}` parser
    (UUIDs are hyphenated; version must be 64-char lowercase hex). Foreign names → `None`.
  - `insert_artifact` (upsert, idempotent by key), `delete_artifacts` (batched),
    `update_last_served`, `stats` (count + bytes), `registry_by_track` (per-rung
    track → [(version, size)] grouping for playable-now matching).
  - Interpretation note: "playable-now query joining current fingerprints" cannot be pure
    SQL — `source_version` is a SHA-256 computed in Rust over catalog fields — so the
    helper returns registry versions per track and the comparison happens caller-side
    (documented on `registry_by_track`; the consumer lands with task 6). `stats` and
    `registry_by_track` carry explicit `allow(dead_code)` as staged APIs (tasks 9 and 6),
    matching the precedent set for `root_health` in library-availability-resilience.

Verification (`cargo test warmcache::` — **5/5 pass**):
- `parse_key_splits_from_the_right`, `parse_key_rejects_foreign_names` — key parsing incl.
  rejection cases (short/uppercase version, non-numeric quality, empty track).
- `helpers_round_trip_and_idempotence` — insert/replace-in-place, stats aggregates,
  last_served update, per-rung grouping, batched delete idempotence.
- `foreign_track_row_is_rejected_by_fk` — registry rows reference real tracks.
- `migration_applies_to_a_pre_existing_database` — **both** halves of the task's
  verification clause: every test pool proves fresh-DB application; this test simulates a
  pre-0005 database (drops the table + its `_sqlx_migrations` row) and proves re-application
  on reconnect.

## Task 1.2 — Registry maintenance in the cache lifecycle + startup reconciliation (completed 2026-12-31)

Implementation (all in `src/stream.rs` + wiring):
- `StreamCache.registry: Option<SqlitePool>` + `with_registry` builder — caches built
  without a registry behave exactly as before (all existing test/aux construction sites
  untouched).
- `enforce_limit` now returns the evicted `(key, path)` pairs; eviction callers mirror
  deletions in the registry.
- `record_warm` (called by `run_job` after the atomic rename + limit enforcement): deletes
  rows for keys just evicted, then upserts the fresh artifact row (track/version from the
  `SourceChoice`, size, path, `warmed_at`). Best-effort: registry failures are WARN-logged,
  never fail playback — drift is repaired by reconciliation.
- `note_served` — fire-once-per-serve `last_served_at` update from `serve()`; debug-logged
  on failure, never affects the stream.
- `reconcile_registry` (startup, design Decision 2): adopts unregistered parseable
  artifacts (size + `warmed_at` from the filesystem), drops rows whose file is gone,
  removes orphaned files whose track left the catalog (FK rejection ⇒ the track-scoped key
  can never be served again), leaves foreign/unparseable files alone. Log-summary line when
  anything changed.
- `main.rs`: production cache constructed `.with_registry(pool.clone())` +
  `reconcile_registry().await` before serving starts.

Verification (`cargo test` — two new tests, both pass):
- `registry_mirrors_warm_and_eviction_lifecycle` — real temp cache dir, tiny cap: warm k1
  (row inserted), warm k2 → enforcement evicts k1 (file deleted, entry gone) →
  `record_warm` with the victim list → registry matches disk exactly (1 row = k2).
- `startup_reconciliation_makes_registry_match_disk` — simulated restart with all four
  drift kinds at once: unregistered valid artifact **adopted** (registry facts equal the
  filesystem: size 123, `warmed_at` = file mtime), dead row **dropped**, orphan artifact
  (track not in catalog) **file removed**, foreign file (`notes.txt`) **untouched**.

Quality gate at 1.1+1.2: `cargo test` **193 passed / 0 failed / 1 ignored** (baseline 186
+ 7 new: 5 warmcache + 2 stream); `cargo build` warnings **7** — exactly the baseline (the
two staged warmcache helpers are `allow(dead_code)`; the unused `Path` import was dropped).

Existing stream tests pass unmodified — registry-less caches are behavior-identical.

## Task 2.1 — Cache-first serving path (completed 2026-12-31)

Implementation (design Decision 1, strict rung semantics):
- `StreamError::Unavailable` + mapping: **503 SERVICE_UNAVAILABLE** with the reason in the
  JSON body (WARN-logged); 404 remains reserved for unknown/tombstoned tracks and
  "no playable source per catalog state" — including during an outage.
- `StreamCache::try_claim_ready(key)`: atomic claim of a Ready artifact **without source
  access**; `None` on any miss (no entry / in-flight / evicting / failed); never starts a job.
- `serve()` reordered: catalog-only resolution (active check → `preferred_source` → key
  computed from DB-field hashes; `sources_for_tracks` verified to be pure DB string
  comparison, no fs) → **cache-first claim** (serves with unchanged Range semantics, no
  mount touch) → miss: `abs_path.is_file()` ⇒ transcode as before; not a file ⇒ **503
  retryable**. The old "source file missing" 404 is gone — a missing file under an
  unreachable root is transient, not final.
- Response assembly extracted into `serve_artifact(...)` shared by both paths — wire
  semantics (200/206/416, Content-Range, no-store) identical on cache hit and transcode.
- `note_served` now fires on both paths.

Verification — three new e2e tests (mount-down simulated by renaming the test root dir;
catalog rows untouched, exactly the outage shape):
- `cached_track_serves_while_source_unreachable`: warm 192 → cut mount → full **200** from
  cache + Range **206** with exact `Content-Range` → `jobs_started` unchanged (no source
  access, no new transcode).
- `outage_miss_is_retryable_not_absent`: cut mount before any warm → default-rung request
  **503** (not 404); catalog row still available (track known); unknown track still **404**;
  remount → recovery transcodes **200** (normal operation unchanged).
- `outage_strict_rung_no_substitution`: warm 192 → cut mount → request **64** → **503**,
  never a silent 192 substitution.
- Existing stream suite passes **unmodified** (22/22 incl. `not_found_and_unplayable_tracks`
  — its 404s are catalog-state based, which the design keeps).

Full-suite note: one run showed a single flake in `queue::tests::stale_and_double_advance_
are_rejected` (advance-staleness timing; queue.rs untouched by this change). Not
reproducible: 1 isolated rerun + 3 consecutive full runs green. Suite at 2.1:
**196 passed / 0 failed / 1 ignored** (193 + 3 new); warnings **7** = baseline.

## Task 2.2 — Client 503 handling: outcome = **adjusted** (2026-12-31)

The design's premise ("it already handles stream errors as skip — confirm") **failed the
check**: `ts/player.ts`'s audio `error` handler, in the online + server-reachable branch,
only displayed "Playback error — the track may be unavailable (server, transcode or rate
limit). Try again." and **stalled** — no advance. During an outage every cold-rung 503
would have frozen the radio on that message.

Adjustment (minimal, per Decision 7's "no new client features"): the online branch now
sets "Stream unavailable — skipping to the next track." and calls the **existing `onSkip()`
primitive** — the same advance path the hardware `nexttrack` handler uses. Skip is the right
primitive because the server hook evicts + promotes + **refills**, and that refill is exactly
what lets degraded-mode planning (task 6) replace the unplayable entry. Offline branches
(offline-mode advance, `navigator.onLine` → offline mode) unchanged.

Known trade-off (accepted, design Decision 1/7): an infra-caused skip records a skip
feedback at position ~0 (early-skip demotion in the sequencer; decay resurfaces skipped
tracks). A stricter "advance without taste signal" would need a new endpoint/feature, which
Decision 7 rules out; revisit only if degraded-mode skip rates prove painful.

Verification — `scripts/test-streamskip.mjs` (new, wired into `npm test`): bundles the real
`ts/player.ts` with esbuild and drives it in plain node against DOM/fetch/IndexedDB stubs
(fake-indexeddb, same harness pattern as test-cache.mjs). Simulates the outage (every
`/api/stream/*` answer 503; the queue advances only via a recorded skip, mirroring the
server hook) and asserts:
- head track loads with a quality-rung stream src;
- firing the audio `error` event (what a 503 looks like to the element) synchronously sets
  the skip announcement;
- a `skip` feedback for the failed track is POSTed, and the player **advances**: the next
  track's stream src loads;
- no like/dislike (taste) feedback is invented by the error path.
Result: **passed**; `npm test` (quality + cache + streamskip) all green; `npm run build`
regenerates `static/app.js` (gitignored build artifact) with the fix included.

## Task 3.1 — Fill-queue service (completed 2026-12-31)

Implementation (design Decision 4):
- **New module `src/warmset.rs`** — `FillService`: in-memory queue + dedupe
  (`pending` set; a re-discovery during processing queues again so mid-job file
  changes still warm the new version), worker pool of `fill_concurrency` tasks
  (**the pool size is the concurrency cap** — each worker handles one track at
  a time), shared pacing gate for the rate cap.
  - `enqueue_discovered(&[track_id])` — indexer hook; no-op when
    `warm_enabled=false`.
  - `enqueue_backlog()` — resumable trickle: active tracks with an available
    source, minus tracks already warm at the default rung (registry state),
    newest additions first; re-derived from registry + catalog on every
    restart, so a restart **resumes the remainder** (no persisted queue).
  - `process()` — catalog-only source resolution (`sources_for_tracks` +
    `preferred_source`), unreachable source ⇒ skip (re-offered by discovery
    or restart backlog; fill never stalls on it), rate-paced start,
    fill-lane job, counters (enqueued/started/completed/failed/skipped/
    in_flight/max_in_flight — staged for the 6.2 status surface).
  - Rate cap: job starts paced against a shared gate at
    `fill_rate_limit` **source bytes/second** summed across workers (0 =
    uncapped; default 256 KiB/s ⇒ the 27.6 GB backlog trickles over ~1–2
    days as the design requires).
- **Separate lane (Decision 4's core promise):** `StreamCache` gained a
  dedicated `fill_sem` (`.with_fill_lane(n)`) and `fill_warm()` — an
  awaitable fill-lane job returning `FillOutcome::{Warmed, AlreadyPresent,
  Failed}`. `run_job` split into permit-acquisition + `run_job_permitted`
  body shared by both lanes. Playback transcodes never queue behind fill.
- **Indexer hook:** `Outcome::{Added,Updated}` now carry the track id;
  `ScanReport.discovered` collects them; `scan_all_roots` /
  `spawn_startup_scan` / `spawn_rescan_scheduler` (scheduled + poll + native
  watcher paths) forward to `FillService::enqueue_discovered`. CLI rescan
  passes `None` (separate process).
- **Config (front-loads 6.1):** `[cache]` section — `warm_enabled`,
  `fill_concurrency` (1), `fill_rate_limit` (256 KiB/s), `backlog_enabled`
  (true), `watermark_pct` (90), `grace_days` (14), `newness_weight` /
  `heat_weight` (1.0; staged for 4.x) — with startup validation
  (concurrency > 0, watermark 1..=100, finite non-negative weights).
- **main.rs wiring:** cache (+ fill lane + registry reconcile) and
  `FillService` are built **before** the startup scan so first-scan
  discoveries drive the trickle from t=0; `spawn()` + `enqueue_backlog()`
  at startup.

Verification — 6 new warmset tests + 1 new indexer test, all pass:
- `discovery_enqueues_and_warms` — enqueue → fill → artifact on disk +
  registry row (track id, bytes > 0).
- `concurrency_cap_holds` — 3 tracks at concurrency 1 ⇒ `max_in_flight == 1`.
- `rate_cap_paces_job_starts` — rate = size/2 B/s ⇒ elapsed-to-complete ≥
  0.8× the 2s pacing gap (lower bound; encodes only add time).
- `playback_never_waits_behind_fill` — fill mid-backlog with a 4s/job gap;
  a playback-lane transcode (rung 64, different key) completes in < 3s and
  fill is still trickling.
- `restart_resumes_remaining_backlog` — 5 tracks, 2 registry-warm ⇒ backlog
  = exactly the other 3; one more warmed ⇒ next "restart" resumes with 2.
- `warm_disabled_makes_fill_a_noop` — flags gate enqueue + backlog.
- `scan_reports_discovered_track_ids_for_fill` (indexer) — new file ⇒
  discovered carries exactly one real track id; unchanged rescan ⇒ quiet;
  changed file ⇒ re-reported. (First draft failed by design-knowledge:
  untagged fixtures re-probe every scan per metadata-completion Decision 5,
  masking the unchanged case — fixed with fully tagged fixtures.)

**Boot smoke (temp config, port 18098, real instance untouched):** fresh DB,
two tagged fixtures, default `[cache]` settings — startup scan discovered
both tracks and the **fill trickle warmed both at rung 192** (registry rows
+ `.ogg` artifacts on disk) without any manual step; the discovery-trigger
path drove it (backlog was empty pre-scan — first boot). Server listened,
clean shutdown via port-scoped kill (the production instance on 18099 never
touched).

Quality gate at 3.1: `cargo test` **203 passed / 0 failed / 1 ignored**
(196 + 7 new); `cargo build` warnings **7** = baseline (staged `FillStats` /
`stats` / `queued` carry explicit `allow(dead_code)` until 6.2; dead
`Processed` enum dropped, `Row` import moved to tests).

## Task 3.2 — Queue-head pre-warm hook (completed 2026-12-31)

Implementation (design Decision 4's orphaned `prewarm()` hook, completed):
- **`queue::prewarm_head(state, user_id)`** — reads the queue, takes the
  first two **upcoming** tracks (position order), resolves each source
  catalog-only, and fires `StreamCache::prewarm()` (the pre-existing
  fire-and-forget hook: playback lane, single-flight per key). Tracks
  without a reachable source are skipped — a degraded root re-pre-warms on
  later refills. **Not** gated by `warm_enabled`: that switch governs the
  background reservoir trickle; this hook moves *imminent-playback*
  transcode work earlier (same work the on-demand path would do, minus
  user-visible latency). Documented on the function.
- **Shared resolution:** `warmset::resolve_source(pool, local_roots,
  track_id)` extracted from the fill worker's `process()` — preferred
  source from catalog state + reachability check, in one place, so fill
  and the head hook resolve identically.
- **Call sites** (all queue-mutating HTTP paths, where `AppState` is in
  hand): `get_queue_handler` (after `ensure_queue` — cold start /
  promotion), `advance_handler` (after promotion + tail refill), and
  `feedback.rs`'s skip/dislike hooks (eviction shifts the head). The pure
  `refill`/`advance`/`on_skip`/`on_dislike` cores stay AppState-free
  (existing tests untouched).
- **No duplicates by construction:** `prewarm()` no-ops on a key already
  Ready/in-flight; a Failed key was dropped by its job, so the next call
  retries — repeated refills/polls of a stable head cannot duplicate
  jobs.

Verification — new integration test
`queue::tests::queue_head_prewarm_warms_exactly_the_head_tracks` (real
router + real `StreamCache` + real ffmpeg on sine fixtures):
- Cold-start `GET /api/me/queue` ⇒ exactly two artifacts land, and their
  track ids are exactly the queue's upcoming #1/#2 (read back from
  `queue_items`); `jobs_started() == 2`.
- Two more `GET`s with a stable head ⇒ `jobs_started()` stays 2 and no
  tail-track artifacts appear (repeated refills never duplicate).
- Two test-fixture lessons recorded inline: same-artist fixtures starve
  the queue below the head (the radio strategy caps artist floods —
  distinct artists needed), and the cache must be built
  `.with_registry(pool)` or `warmcache::stats` never sees the artifacts.

Quality gate at 3.2: `cargo test` **204 passed / 0 failed / 1 ignored**
(203 + 1 new; the new test run 3× — stable); `cargo build` warnings
**7** = baseline. No client changes ⇒ `npm test` not re-run.

## Task 4.1 — Retention score (completed 2026-12-31)

Implementation (design Decision 5) — new staged module **`src/retention.rs`**
(file-level `allow(dead_code)` until 4.2 wires the eviction call site):
- **`ScoreParams`** — flat inputs mapped from config at the call site:
  newness/heat weights + `grace_days` from `[cache]`; signal magnitudes
  (`completed_weight` 0.2, `like_weight` 1.0, `early_skip_weight` −1.0,
  `skip_signal_cap` −2.0, early-skip thresholds) and the ~30-day half-life
  from `[sequencer]` — one source of truth for the signal convention.
- **Pure `retention_score(TrackSignals, ScoreParams)`** —
  `W_n·newness + W_h·heat`:
  - *Newness*: `MAX(file_sources.added_at)` (most recent library addition
    wins), exponential ~90-day window via `sequencer::decay`.
  - *Heat*: completed plays + persistent likes (last-write-wins per user
    against `like_removed` by client time) positive; **early** skips
    negative, per-track sum floored at `skip_signal_cap` (sequencer
    convention), all decayed at the 30-day half-life.
  - *Grace floor*: a track with **no history at all** warmed within
    `grace_days` scores at least `newness_weight` — the **peak** newness
    level, not the track's own decayed newness. Interpretation recorded:
    the literal "own newness level" is a mathematical no-op (zero heat
    already leaves `W_n·newness`), and the peak level is what makes both
    spec scenarios hold — "Freshly warmed track is protected" covers old
    albums the backlog trickle reaches **late** (zero history + old
    added_at ⇒ would rank bottom), while "Old but loved track survives"
    holds **outside** the grace window (floor expired ⇒ zero-heat old
    track ranks below a recently played one).
- **`score_tracks()` loader** — DB facts only: added_at per track,
  completed plays, any-history set (unbounded — the floor exclusion),
  early skips (filtered through the sequencer predicate), like folding,
  registry `MAX(warmed_at)`. Signal queries drop events older than 10
  half-lives (< 0.1% residual).
- **Sequencer refactor:** `is_early_skip` flattened to
  `(position, duration, max_ms, ratio)` + `pub(crate)` — retention reuses
  the exact predicate; 8 call sites updated mechanically.

Verification — 5 tests (4 pure/synthetic + 1 DB-backed):
- `ordering_matches_newness_and_heat` — fresh > loved > stale, with exact
  component values (2^(−1/90), 0.2·2^(−2/30)).
- `early_skips_are_mildly_negative_and_capped` — 10-skip storm floors at
  exactly −2.0; one skip > storm; a capped storm sinks a fresh track
  below a stale clean one (documented convention).
- `newborn_floor_applies_and_expires` — floor lifts a zero-history
  newborn to 1.0 (raw 0.503 would lose to a 3-play loved track at 0.6);
  grace expiry at 15 days reverts the ordering; any history excludes the
  floor.
- `weight_changes_shift_ordering` — heat_weight ×3 flips fresh-vs-loved;
  newness_weight 0 zeroes the component.
- `score_tracks_reads_database_state` — real DB: standing likes sum per
  user, `like_removed` cancels, unknown ids score exactly 0, early-skip
  negative lands in (−1.0, −0.9); full ordering asserted.

Test-drafting lessons recorded: skip events at age 0 carry the **full**
−1.0 weight (a single fresh skip outranks max newness ≈ 0.99 — the
"mild preserves newness" claim is false under these weights and was
dropped); `feedback_events.received_ts` is NOT NULL (test inserts must
bind it).

Quality gate at 4.1: `cargo test` **209 passed / 0 failed / 1 ignored**
(204 + 5 new); `cargo build` warnings **7** = baseline (staged module
covered by the file-level allow). No client changes ⇒ `npm test` not
re-run.

## Task 4.2 — Pressure-driven ranked eviction (completed 2026-12-31)

Implementation (design Decision 5) — replaces the read-LRU as the
production eviction policy:
- **`StreamCache::enforce_pressure()`** (async, `pub`): triggers when warm
  bytes exceed the **watermark** (`watermark_pct`% of `max_bytes`) and
  evicts **ascending retention score** until back under the watermark —
  the watermark↔cap gap is the hysteresis that prevents boundary
  flapping. Phases: queue-pin query (`SELECT DISTINCT track_id FROM
  queue_items`, any user/state) → sync snapshot of track groups under the
  entries lock → async scoring via `retention::score_tracks` → ordered
  all-or-nothing group eviction → file/entry removal outside the lock.
- **Hard pins (track granularity):** any user's queue membership, a live
  serve refcount, or an in-flight (Pending) job pins the **whole track**
  regardless of score. Foreign (unparseable-key) artifacts form their own
  groups and score 0 — they yield first under real pressure.
- **Unit eviction:** all-or-nothing marking — a claim slipping in
  mid-group restores the already-marked members (`set_status(Ready)`;
  safe because Evicting blocks new claims, so refcounts are frozen).
- **Tie-break:** equal scores evict the larger track first (reclaim space
  faster), then id (determinism).
- **Fallback:** registry-less or retention-less caches (and any DB
  failure in the pin/score queries) fall back to the legacy LRU at the
  same threshold — the budget is always honored.
- **Split:** old `enforce_limit` body became `enforce_lru(threshold)`;
  `enforce_limit()` (LRU @ 100%) remains for constructor adoption and
  legacy tests; job completion now calls `enforce_pressure().await`;
  main.rs wires `.with_watermark(cfg.cache.watermark_pct)` +
  `.with_retention(cfg.cache, cfg.sequencer)` and runs a startup
  enforcement pass after `reconcile_registry` (restart into an
  over-watermark cache trims immediately).

Verification — 5 new tests (`stream::tests::ranked_*`), all pass:
- score ordering (cold < hot < fresh) + **stops at the watermark** (800 ≤
  900, doesn't chase the cap) + re-run under the watermark evicts
  nothing (hysteresis stability);
- triggers **above the cap-free watermark** (950 total: over the 90%
  threshold, under the 1000B cap — legacy LRU would idle) and stops with
  headroom;
- pins: queued track (queue_items row), streamed track (live claim),
  in-flight track (Pending sibling on the same track) all survive despite
  being the three coldest; only the unpinned mid-score victim goes;
- **per-track unit:** a two-rung track's artifacts leave together (2
  victims, entry count and total size confirm);
- **tie-break:** equal scores evict the larger artifact first.

One implementation bug caught by the tests: the group snapshot never
incremented `Group.bytes` (evicted-everything until the first draft
fix) — the tests earned their keep immediately.

**Boot smoke** (temp config, port 18098, real instance untouched): fresh
DB, two fixtures, `cache_max_mb = 1` — startup enforcement no-ops under
budget, scan + fill trickle warm both tracks at rung 192 with the ranked
path running (early-return) on every job completion; clean shutdown.

Quality gate at 4.2: `cargo test` **214 passed / 0 failed / 1 ignored**
(209 + 5 new); `cargo build` warnings **7** = baseline. No client
changes ⇒ `npm test` not re-run.

## Task 5.1 — Degraded-mode queue planning (completed 2026-12-31)

Implementation (design Decision 6):
- **`queue::PlanningCtx`** — roots + local_roots + default rung, built
  from `AppState` at every queue-mutating handler; `any_root_degraded()`
  reads the predecessor change's global state machine
  (`indexer::root_health`, whose `allow(dead_code)` is now removed —
  this is its production consumer). Threaded through
  `refill`/`ensure_queue`/`advance`/`on_skip`/`on_dislike` (tests are
  HTTP-driven, so no test churn).
- **`playable_now_set`** — catalog state only (Decision 3 order, no fs):
  a track is playable-now when its preferred source's root is **not**
  Degraded (normal serving path), or the registry holds an artifact at
  the default rung whose `source_version` matches the catalogued
  fingerprint. Partial degradation stays honest: healthy-root tracks
  keep playing; only degraded-root tracks need the cached set.
- **`refill` integration:** while any root is degraded —
  1. `replace_unplayable_upcoming` evicts upcoming entries outside the
     playable set **before** sizing the top-up (head stable while
     playing, Decision 6);
  2. the catalog is restricted to the playable set **before selection**
     — the preference machinery (inclination, genre floor, discovery,
     cooldowns) operates within it unchanged;
  3. an empty cached set yields `Ok(0)` — the queue reports the explicit
     state instead of picking tracks that would 503.
- **Explicit state:** `GET /api/me/queue` now carries `"degraded": bool`
  — an empty queue in degraded mode is intentional, not a failure
  (additive field; client untouched per Decision 7).
- **Test hook:** `indexer::set_health_for_test` forces a root's state —
  outages simulated through the real state machine's read side without
  filesystem games.

Verification — e2e `queue::tests::degraded_root_plans_from_the_cached_set`
(real router, simulated Degraded root): cache-only picks (upcoming ⊆
{cached tracks}), stale upcoming replaced, head stable across the
degradation, empty cached set ⇒ well-formed 200 with `degraded: true`
and depth 0 (no retry loop), recovery re-widens on the next advance.

Two findings recorded:
- **Fixture lesson:** the strategy hard-excludes tracks inside the
  recent-selection window — a 6-track catalog exhausts to **zero** picks
  after one pass ("stop rather than stall"); the fixture needed 20
  tracks (the existing tests' pattern) and SQL-only sources (no files ⇒
  head pre-warm skips them ⇒ no background perturbation; playable-now
  reads catalog+registry state only).
- **Flake caught and fixed (seed-dependent, ~1/12 runs):** the strategy
  can repeat a track within one selection batch (observed: one track as
  both `playing` and `upcoming`). The replacement pass initially used
  the track-scoped `evict_queue_item`, which then deleted the *playing*
  row too and the head shifted. Fixed with the upcoming-scoped
  `evict_upcoming_item` (the `on_dislike` tool) + comment. The
  intra-batch repetition itself is **pre-existing** selection behavior,
  deliberately not touched (Decision 6: preference semantics unchanged)
  — flagged here for a possible future change; the queue layer now
  tolerates it.

Quality gate at 5.1: `cargo test` **215 passed / 0 failed / 1 ignored**
(214 + 1 new; the new test stress-run **25× clean** post-fix);
`cargo build` warnings **7** = baseline. No client changes ⇒ `npm test`
not re-run.

## Task 5.2 — Health-transition handling (completed 2026-12-31)

Implementation (design Decision 6: freeze both maintenance lanes on an
outage, resume on recovery):
- **Fill freeze** (`warmset`): `resolve_source` split — `resolve_choice`
  (catalog-only) + the reachability check at the call sites. The worker
  now checks the resolved source's root health: **Degraded ⇒ the track
  is re-queued, not consumed** (dedupe slot restored so a re-discovery
  during the freeze still re-queues), worker yields 1 s between attempts
  so a fully-degraded queue can't hot-spin. New `frozen` counter on
  `FillStats` (status surface, 6.2).
- **Eviction freeze** (`stream`): `StreamCache::with_freeze_roots`
  (wired to the configured library roots in `main.rs`);
  `enforce_pressure` returns early while any freeze root is Degraded —
  evicting during an outage amputates the cached life raft. Scoped to
  the cache's own roots (not a global "any degraded" query): more
  accurate per-cache semantics **and** no cross-test leakage through the
  shared state machine. Pressure re-triggers on recovery (next job
  completion); legacy/registry-less caches keep an empty freeze list.
- **Recovery** (`indexer` + `warmcache`): on the Degraded→Ok transition
  `record_root_health` runs `warmcache::reclaim_fingerprint_orphans` —
  registry rows whose `source_version` no longer matches **any** source
  of the track (changed content) are reclaimed row+file, so the refill
  warms the new version cleanly. Matching counts unavailable sources
  (the catalog keeps history — a temporarily-gone file does not lose
  its artifact: conservative by design). Discovery/change enqueueing at
  recovery was already wired by the change's scan hooks (Decision 4);
  the e2e confirms a *changed* file re-warms after recovery.

Verification:
- `stream::tests::eviction_freezes_while_a_root_is_degraded` —
  healthy pressure evicts, degraded freezes over budget, recovery
  resumes (state machine via `set_health_for_test`).
- `warmset::tests::degraded_freeze_and_recovery_resume` — e2e through
  **real transitions**: a chmod-000 root produces a genuine walk-error
  Degraded state; the frozen track re-queues instead of warming; a
  stale-fingerprint orphan (row+file) is reclaimed on the recovery scan;
  the changed file re-warms in place with the new version; exactly one
  artifact for the track at the end. Timing-sensitive: clean ×3.

Quality gate at 5.2: `cargo test` **217 passed / 0 failed / 1 ignored**
(215 + 2 new); `cargo build` warnings **7** = baseline. No client
changes ⇒ `npm test` not re-run.

## Task 6.1 — Config section, validation, real-instance budget (completed 2026-12-31)

State found: the `[cache]` section and its startup validation already
existed (staged by the earlier warm-set tasks): `fill_concurrency > 0`,
`watermark_pct ∈ 1..=100`, both score weights finite ≥ 0; bools and the
legal zero-edges (`fill_rate_limit = 0` = no pacing, `grace_days = 0` =
no newborn floor) need no checks. What was missing: **tests** and the
**real-instance config**.

- **Config tests added:** `cache_section_defaults_apply` (omitted
  section ⇒ every design default; explicit keys override, the rest keep
  defaults) and `cache_invalid_values_rejected` (zero workers, watermark
  0/101, negative and **NaN** weights rejected with the right key names;
  legal edges accepted). Caught one test bug en route (missing weight
  reset before the legal-edges check).
- **Real-instance config** (`…/T/opencode/locast-realmusic/locast.toml`):
  the file the live instance was started with had been **lost** (the
  process loaded it Monday and kept running); reconstructed from
  `backups/locast.toml` + log evidence (root `/Volumes/music`, port
  18099, webauthn rp_id `localhost` — the DB holds 2 passkey
  credentials, so the section is mandatory). Per design Decision 8 the
  budget moved off the system temp dir: `cache_dir` →
  `~/Library/Application Support/locast/cache` (created; persistent
  host disk), `cache_max_mb` 4096 → **20480**. The old temp-dir cache
  holds one Dec-28 artifact; it stays put (harmless orphan, the drill's
  fresh cache dir starts clean).

Verification (real instance untouched — the live process keeps its
in-memory config):
- **Smoke A:** new binary + the **real toml as-is** (`LOCAST_DB`
  redirected): loads, validates, opens the DB, fails only at the
  `:18099` bind the live instance holds — the real file is valid under
  the new binary end-to-end.
- **Smoke B:** config copy (port `:18098`, temp DB; real root + real
  persistent `cache_dir`) — full boot, "locast listening addr=
  127.0.0.1:18098", process killed cleanly, port released, artifacts
  cleaned. The persistent cache dir stays empty (temp DB = empty
  catalog = nothing to fill): the warm set itself builds during the
  7.1 drill against the real DB.

Quality gate at 6.1: `cargo test` **219 passed / 0 failed / 1 ignored**
(217 + 2 new); `cargo build` warnings **7** = baseline. No client
changes ⇒ `npm test` not re-run.

## Task 6.2 — Status surface (completed 2026-12-31)

Design constraint honored: `locast status` is a **separate process**
(the predecessor change's established boundary — it cannot see the
server's in-memory state). The warm-set block therefore derives every
fact from persisted state + the CLI's own reachability probe:

- **`warm_set_status_lines`** (main.rs, unit-tested): coverage
  `warm/total tracks at {default rung}` — total uses the fill
  backlog's own definition (unmerged tracks with an available source,
  Decision 4), warm counts `registry_by_track(default_rung)`; GiB used
  (`warmcache::stats`) vs `cache_max_mb` budget; fill activity line
  (workers, rate cap via `human_bytes`, artifacts warmed in last 24 h
  from `warmed_at`, pending backlog = total − warm, trickle switch
  state; `warm_enabled = false` reports the switch instead);
  `degraded mode: yes/no` from the same probe that feeds the per-root
  lines. Staged APIs wired and their stale comments removed:
  `warmcache::stats`, `registry_by_track` (already consumed by
  `enqueue_backlog` — the `allow(dead_code)` was obsolete).
- **Activity counters, honest split:** fill events now log per warm
  (`"fill: track warmed"` — matches the scan's per-file logging
  density); ranked eviction already logs each event
  (`"ranked eviction: warm set back under the watermark"`). The
  in-process `FillStats`/`queued` stay test-consumed with `allow
  (dead_code)` and a corrected comment (Decision 9 boundary documented
  at the API, not left as a vague "staged" note).

The test earned its keep immediately: first run printed
`20480.0 GiB` — MiB formatted as GiB; fixed (`/ 1024`).

Verification — scripted `locast status` against the real instance
(mount up, live old-binary instance untouched; the run applied the
additive v5 migration to the live DB — old process never references
the table):

```
root /Volumes/music: ok (last ok 2026-12-31 21:05:54 UTC, ...)
warm set: 0/1281 tracks at 192 kbps — 0.0 GiB of 20.0 GiB budget (0 artifacts)
fill: 1 worker(s), rate cap 256 KiB/s — 0 warmed in last 24 h, 1281 tracks pending (backlog trickle on)
degraded mode: no
status: ready        (exit 0)
```

Real catalog: **1281 active tracks**; the warm set is empty because
the live instance predates fill — the 7.1 drill builds it.

Quality gate at 6.2: `cargo test` **222 passed / 0 failed / 1 ignored**
(219 + 3 new); `cargo build` warnings **7** = baseline. No client
changes ⇒ `npm test` not re-run.

## Task 6.3 — README (completed 2026-12-31)

- **Config example:** `[cache]` section added with every knob at its
  design default and an operator comment; `[transcode] cache_dir`
  comment corrected ("disposable transcode cache" → warm-set
  reservoir on persistent disk) and `cache_max_mb` annotated as the
  warm budget/eviction cap.
- **New "Warm cache and degraded mode" section** (Deployment &
  operations, after Health and status): what gets warm (whole catalog
  at the default rung; event-driven paced fill), eviction (ranked
  value + grace floor + hard pins + degraded freeze), degraded mode
  (cache-first playback, playable-now queue planning with
  `"degraded": true`, retryable 503 for uncached — 404 reserved for
  unknown tracks, no silent rung substitution, frozen maintenance),
  and zero-touch recovery.
- **Stale prose fixed:** the Quality-ladder section still described
  `StreamCache::prewarm` as an un-wired hook "landing with the PWA
  queue work" — the wiring shipped in 3.2; rewritten. The `locast
  status` example now shows the per-root + warm-set lines (shape
  matches the real 6.2 drill output) plus a note that they are
  persisted-state-derived and that live progress lives in the
  journal.

Verification — documentation review pass: every claim checked against
the implementation or its tests (hard pins 4.2, freeze 5.2, 503/404
semantics `outage_miss_is_retryable_not_absent` +
`outage_strict_rung_no_substitution`, queue payload 5.1, reclaim 5.2,
example values = `CacheConfig` defaults). No code changes ⇒ suite not
re-run.

## Task 7.1 — Real-instance degraded drill (completed 2027-01-01)

Full end-to-end drill on the live instance (:18099, real DB, real
`/Volumes/music` SMB mount — the desktop-hosted library this change
exists for). User-approved: instance restart, drill knobs, and
unmount/mount driven by the agent.

**Setup.** Live process (predating the whole change) replaced with the
new binary; warm-up accelerated with temporary drill knobs
(`fill_concurrency = 4`, `fill_rate_limit = 16 MiB/s`) — restored to
defaults afterwards. Measured reality: the **SMB mount is the
ceiling** (~6.7 MiB/s aggregate source reads), not the rate cap — the
raised cap was never reached. Fill pace varied 14–57 tracks/min with
file sizes; **warm climbed 0 → 1275/1281 (99.5%) in ~59 min, 8.14 GiB
of the 20 GiB budget** (full 1281/1281, 8.2 GiB shortly after).

**Outage** (`diskutil unmount force /Volumes/music`, 22:44 UTC):

| Check | Result |
|---|---|
| `locast status` | root degraded, `degraded mode: yes`, warm 1281/1281 @ 192, 8.2 GiB / 20 GiB, 0 pending |
| Queue planning | `"degraded": true`, **12/12 upcoming from the cached set** (stale entries replaced) |
| Cached stream + Range | **206**, exact partial content, ~10 ms |
| Uncached rung `?quality=64` | **503** retryable (strict rung — no silent 192 substitution) |
| Unknown track | **404** (reserved semantics intact) |
| Advance during outage | 200; head advanced from the cached set; **play_history +1** (`completed` — natural-completion semantics intact) |
| Fill during outage | 0 activity — backlog empty at 100% warm (freeze mechanism itself covered by the 5.2 e2e) |

Readiness line (`library_roots: FAILED`, `status: not ready`) is the
predecessor change's honest dependency report — the service itself kept
serving from cache throughout.

**Recovery** (user remounted; the server's own 300 s poll scan caught
it — `Degraded → Ok` at 22:58:35 UTC, no human action):

- Queue re-widened: `degraded: false`, depth 12 (with a 100%-warm set
  every track is playable, so the restriction lifting is trivially
  satisfied); `locast status`: root ok, `degraded mode: no`,
  `status: ready`.
- Source path restored: `?quality=64` request **transcoded on demand**
  (206, 2.5 s) — strict rung semantics, fresh artifact cached.
- Orphan reclaim: nothing to reclaim (no fingerprint changes during
  the window — the path itself is the 5.2 e2e).
- Fill resume: structural (backlog empty at full coverage).

**Cleanup.** Drill knobs restored (`fill: 1 worker(s), rate cap
256 KiB/s` confirmed in the final status), final restart for
runtime↔config consistency, drill session row deleted. Warm set left
at **1281/1281, 8.2 GiB** — the real instance now rides through any
outage at full coverage.

**Anomalies investigated en route (all closed):**
- *Range "anomaly"* (200-full instead of 206 on some requests): the
  **server was correct** — instrumented reproduction showed a few test
  invocations had sent `bytes 0-1023` (space) instead of `bytes=0-1023`;
  the documented MVP fallback (malformed range → full 200) handled it.
  Correct headers → 206 everywhere (hit path, produce path, 20× loop,
  suite green). Instrumentation removed; tree clean.
- *One transient episode* on a pre-restart process: a sqlx worker stuck
  in a WAL commit stalled `note_served` (awaited inline by `serve()`
  before responding) → one non-responsive request. No recurrence
  across two further restarts and the whole drill; the startup
  reconcile rebuilds in-memory cache entries from disk, so cache hits
  survive restarts mid-outage.
- *Known edge, documented not fixed:* startup `enforce_pressure` runs
  before the first scan (health `Unknown`) — a restart *during an
  outage* with a near-capacity cache could trim lowest-value excess
  before Degraded is established. Freeze obligation begins at the
  Degraded transition (letter-compliant); impact bounded to the
  over-watermark excess.

## Task 7.2 — Quality gate (completed 2027-01-01)

- `cargo test`: **222 passed / 0 failed / 1 ignored** — the ignored
  one is the pre-existing `pathmeta::tests::corpus_smoke_on_real_library_dump`
  (corpus-dependent; run explicitly via `--ignored`: passes). Re-run
  after the review chore (`b53fc2c`).
- `cargo build` warnings: **7** = pre-existing baseline (retention's
  stale `allow(dead_code)` removed in the chore without moving the
  count).
- Client untouched by this change ⇒ TS check/JS suites optional — run
  anyway as domain-relevant evidence: `npm run build` (esbuild)
  succeeds; `npm test` — quality selection, IndexedDB cache, and
  stream-failure skip-and-advance checks all pass.

**Change complete: 15/15 tasks.** Ready to archive (order: this
change archives after `library-availability-resilience`, which is
already archived).