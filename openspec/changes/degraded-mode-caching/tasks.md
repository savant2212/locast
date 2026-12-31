# Tasks

## 1. Artifact registry and migration

- [x] 1.1 Additive migration for the `cache_artifacts` registry table (cache_key PK, track_id, quality, source_version, size_bytes, path, warmed_at, last_served_at) plus repository helpers (insert on warm, delete on eviction, playable-now query joining current fingerprints, stats aggregates). Verify: migration applies to a fresh and to an existing database; unit tests for each helper.
- [x] 1.2 Registry maintenance in the cache lifecycle and startup reconciliation (adopt unregistered files, drop rows whose files are gone; the existing stale-temp sweep stays). Verify: unit test with a real temp cache dir — after mixed warm/evict operations and a simulated stray-file/dead-row startup, registry matches disk exactly.

## 2. Cache-first serving

- [x] 2.1 Reorder the stream serving path: resolve source and compute the cache key from catalog data → consult registry/cache → Ready artifact serves with unchanged Range semantics and **no source access**; miss with reachable source transcodes as today; miss with unreachable source returns retryable 503; 404 remains unknown/tombstoned tracks only. Verify: e2e/unit — a Ready artifact serves while the root path is made unreachable; a miss under the same condition yields 503; unknown track still 404; all existing stream tests pass unmodified.
- [ ] 2.2 Verify the PWA player treats a stream 503 as skip-and-advance (adjust the client only if the check fails). Verify: scripted/JS test demonstrating advance-on-503; record the outcome (adjusted or confirmed-already-handling) in verification notes.

## 3. Warm-set fill

- [ ] 3.1 Fill-queue service: scan-discovery trigger (indexer hook enqueues new/changed sources), optional initial backlog trickle resumed from registry + catalog state after restart, bounded fill concurrency (default 1) with a configurable rate cap, on a lane that never blocks playback transcodes. Verify: integration tests — discovery enqueues; concurrency/rate caps hold under load assertions; a simulated playback request completes while fill is mid-backlog; restart resumes the remaining backlog.
- [ ] 3.2 Wire the queue-head pre-warm hook: on refill, upcoming #1/#2 trigger fast-lane pre-warm at the default rung (completing Decision 4's orphaned hook); already Ready/in-flight keys are no-ops. Verify: integration test — refilling a queue pre-warms exactly the head tracks; repeated refills do not duplicate jobs.

## 4. Eviction and scoring

- [ ] 4.1 Retention score: recency of library addition (decayed window) + decayed cross-user listening heat (completed plays and likes positive, early skips mildly negative; reuse the ~30-day half-life convention) + grace floor for recently warmed, never-played tracks; weights configurable. Verify: unit test over synthetic tracks — ordering matches newness+heat expectations, newborn floor applies, weight changes shift ordering.
- [ ] 4.2 Pressure-driven ranked eviction: when warm bytes exceed the watermark, evict ascending score until under it; hard-pin queue membership, active streams, and in-flight jobs; per-track granularity; larger-artifact-first tie-break. Verify: unit test — synthetic over-budget cache evicts in score order down to the watermark, pins survive, a track's artifacts leave as a unit, and boundary hysteresis prevents flapping.

## 5. Degraded-mode planning

- [ ] 5.1 Sequencer playable-now filtering while a root is degraded: candidates restricted to tracks with a Ready default-rung artifact matching the catalogued fingerprint; preference machinery operates within the restricted set; unplayable upcoming entries replaced on refill; empty cached set yields an explicit degraded/empty queue state. Verify: e2e with a simulated degraded root — picks are cache-only, stale upcoming entries get replaced, empty cache produces the explicit state instead of retry loops.
- [ ] 5.2 Health-transition handling: degraded freezes fill and eviction for that root; recovery resumes both (discoveries/changes enqueue for fill; orphaned artifacts reclaimed). Verify: integration test — transitions toggle maintenance activity, and a recovery scan re-queues changed files and reclaims orphans.

## 6. Configuration, visibility, docs

- [ ] 6.1 `[cache]` config section with startup validation (warm_enabled, fill_concurrency, fill_rate_limit, backlog_enabled, watermark_pct, grace_days, score weights); real-instance config updated to a persistent host-local `cache_dir` and `cache_max_mb = 20480`. Verify: config tests (defaults apply, invalid values rejected); the real instance boots with the new section.
- [ ] 6.2 Status surface: warm coverage (tracks warm / total, GiB used / budget), degraded indicator, fill/evict activity counters (per-root health lines come from `library-availability-resilience`). Verify: scripted `locast status` output check against the real instance.
- [ ] 6.3 README: document cache behavior, degraded mode, and the new config knobs. Verify: documentation review pass.

## 7. Real-instance verification

- [ ] 7.1 End-to-end degraded drill on the real library: warm coverage climbs to ~100% within budget (1356 tracks @192 ≈ 8.8 GiB ≤ 20 GiB); simulate an outage (desktop offline or root made unreachable) → status shows degraded, queue plans from cache, cached tracks stream via API (206, play history semantics intact), uncached requests surface as retryable skips; recovery → re-warm of changes and queue re-widening. Record evidence in `verification-notes.md`.
- [ ] 7.2 Quality gate: full `cargo test` green with warnings at the pre-existing baseline; TypeScript check and JS suites green if the client was touched; esbuild build succeeds.

## Workflow follow-up

- Record verification evidence (test output, drill observations) in `openspec/changes/degraded-mode-caching/verification-notes.md` as tasks complete.
- Archive order: `library-availability-resilience` archives first; this stacked change archives after it.