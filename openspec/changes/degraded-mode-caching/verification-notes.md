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