# Proposal

## Why

The library lives on a desktop machine with no uptime SLA and the server runs on a stable VPS with the library remotely mounted. When the mount drops, playback dies completely: the stream handler gates on source-file existence *before* consulting the cache, so even a perfectly valid cached artifact cannot be served, and the queue keeps offering tracks that cannot play. The transcode cache exists but fills only on demand, evicts by access recency with no regard for listening patterns, and nothing plans queues around what is actually playable right now. With a 20 GiB cache budget and a 2–5 MiB/s home uplink, the entire 109-hour catalog fits warm at the default rung (192 kbps ≈ 8.8 GiB) — so the cache can become the offline reservoir: the server keeps planning queues from cached tracks until the mount returns, fills slowly in the background without monopolizing bandwidth, and — when the library outgrows the budget — makes room for newer additions over older, seldom-listened tracks.

## What Changes

- **Cache-first serving**: the stream handler resolves the cache key from catalog data alone and serves a Ready artifact without touching the source; source unreachable and no artifact → retryable 503 (not 404). Strict rung semantics while degraded: a requested rung with no artifact yields the retryable error so the client skips.
- **Artifact registry**: a SQLite registry of cached artifacts (track, rung, fingerprint, size, state) kept in sync with the on-disk set — the substrate for playable-now queries, cache statistics, and orphan cleanup when library files change.
- **Warm-set policy**: proactive warming of catalog tracks at the configured default rung within the cache budget, filled by **slow event-driven background batching** (scan discoveries enqueue; queue-head pre-warm stays the fast lane; any initial backlog trickles at the same throttle). Playback transcodes always outrank fill work.
- **Pressure-ranked eviction**: when the warm set exceeds a budget watermark, evict by retention score — recency of library addition plus decayed listening heat, with a grace floor protecting freshly warmed, not-yet-played tracks. Queue membership and active streams are hard pins; eviction is per-track.
- **Degraded-mode queue planning**: while a library root is degraded (health state from the stacked change `library-availability-resilience`), the sequencer restricts picks to now-playable (cached) tracks and replaces unplayable upcoming queue entries; warming and eviction freeze during the outage; recovery re-widens the queue to the full catalog.
- **Observability & configuration**: warm-set coverage and degraded state on the status surface; config knobs for fill concurrency, rate cap, watermark, grace period, and score weights; cache budget via the existing transcode cache settings (real instance: persistent cache dir, 20 GiB).
- Depends on `library-availability-resilience` (root health state; corrected availability semantics). Stacked on it; no breaking changes.

## Capabilities

### New Capabilities

- `library-cache`: the host-local warm set lifecycle — artifact registry, throttled background fill, retention-ranked pressure eviction, degraded-mode freeze, and budget enforcement.

### Modified Capabilities

- `audio-delivery`: serving gains outage semantics — Ready artifacts serve without source reachability, and an outage miss is a retryable service-unavailable rather than not-found.
- `personal-sequencing`: queue planning gains degraded mode — selection restricted to the cached set while a root is unreachable, unplayable upcoming entries replaced, full-catalog planning restored on recovery.

## Impact

- New warm-cache module (registry, fill queue, scoring, eviction) alongside `src/stream.rs`; `src/stream.rs` serving path reordered (cache-first, 503 semantics).
- New migration (additive): artifact registry table; startup reconciliation of registry against the cache directory.
- `src/indexer.rs`: scan outcomes feed the fill queue (small hook); root health consumed from `library-availability-resilience`.
- `src/queue.rs` / sequencer: playable-now filtering, degraded transition pruning, re-widening.
- `src/config.rs`: new `[cache]` section with validation; `src/main.rs` wiring, status surface, queue-head pre-warm hook (completes Decision 4's orphaned hook).
- Client: verify the player treats 503 as skip-and-advance (adjust only if it does not).
- Real instance: persistent host-local `cache_dir`, `cache_max_mb` raised to 20480; deployment requires `library-availability-resilience` first.