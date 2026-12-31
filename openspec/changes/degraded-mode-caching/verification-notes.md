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