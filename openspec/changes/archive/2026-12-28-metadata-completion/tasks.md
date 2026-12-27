# Tasks

## 1. Filename derivation adapter (`trackparse`)

- [x] 1.1 Add `trackparse` to `Cargo.toml` pinned to the validated 0.8.x version; create the `pathmeta` adapter module exposing `derive_title(stem, dir_artist) -> Option<String>` implementing design Decision 3 (Filename mode; `full_title` when the parsed artist is absent or agrees with the directory artist, verbatim stem-minus-track-number on conflict; digits-only/empty stems fall back to the trimmed stem, never NULL when a stem exists); verify with unit fixtures over the real-library spike stems (`11. March Or Die`, `01 Through Glass (Single Edit)`, `04 - Вечная любовь`, `02 Nytt Land - Völuspá (…)`, `10. 2 A.M.`, `05. Hallucination Bomb␣`, `12-Some Song`, `3) Track Three`, `05. Nightmare-The Dreamtime` conflict case, `07`, `REMASTER`).
- [x] 1.2 Expose the parsed track number from the adapter (for potential display/ordering use) and document the crate-swap boundary (single module, pinned version) in a module comment; verify the adapter compiles isolated (no indexer imports leak into it) and `cargo test pathmeta` passes.

## 2. Directory derivation

- [x] 2.1 Implement `derive_from_dirs(dir_segments, stem) -> (artist, album)` in `pathmeta` per design Decision 4: top-level-directory artist with parenthetical/collection-suffix normalization, single-directory `Artist - …` split, album-dir walk with structural-dir skipping (numbered type labels, CD/disc markers, `_`-prefixed, whitelist) and album cleaning (artist prefix, leading year, trailing `[catalog]`, trailing `, FORMAT`); verify with fixtures mirroring every real-library shape listed in design.md Context (Mötörhead, Iron Maiden, Stone Sour, MONSTER MAGNET CD subdir, Агата Кристи, Nytt Land, `_Sample`), including ambiguity cases that must yield empty fields.
- [x] 2.2 Add corpus smoke verification: run both derivation functions over all real-library rel_paths available on the test instance and record the fill/empty distribution in the change notes (expected: large drop in empty artist/album/title; spot-check ~10 derived values by hand); verify no derived value overwrites a tagged one in the report.

## 3. Indexer integration and healing

- [x] 3.1 Wire derivation into `scan_file`: after probing, fill empty artist/album/title from `derive_from_dirs` + adapter (tags win; replace the title-only `filename_title` fallback, keeping its tests' intent); verify new untagged fixtures under realistic directory shapes index with derived fields, and tagged fixtures are byte-identical to pre-change behaviour.
- [x] 3.2 Widen the unchanged-row re-probe trigger from title-only to artist/album/title empty (design Decision 5) so existing incomplete rows heal on rescan; verify with a test that pre-seeds a NULL-artist source row and a rescan completes it while non-empty values (including a simulated manual edit) survive.
- [x] 3.3 Verify the full indexer suite stays green (including the scan-serialization and dedupe tests) and that derivation runs off the request path (inside `scan_root`, covered by `SCAN_GUARD`); record `cargo test` results.

## 4. Admin review page

- [x] 4.1 Add the incomplete-metadata catalog query (tracks with any of artist/album/title NULL-or-whitespace, joined to first available source for `root/rel` path, stable ordering per design Decision 7, paginated with total count like the catalog page); verify with unit tests over seeded tracks (complete tracks excluded, empty-field combos included, ordering stable).
- [x] 4.2 Add `GET /admin/metadata` (AdminUser) rendering the list: known fields, missing fields visually marked, source path, duration, play control, edit form; add the nav link to all existing admin templates; verify page renders, paginates, and rejects non-admin sessions (401/403 like existing admin pages).

## 5. Metadata edit endpoint

- [x] 5.1 Implement `POST /api/admin/metadata/{track_id}` (JSON `{artist?, album?, title?, genre?, year?}`): provided fields overwrite, omitted untouched, empty-string values rejected (no clearing, Decision 5), 404 unknown track, 409 tombstoned track (mirrors `set_override`); verify auth (non-admin rejected), validation, tombstone conflict, and that saved values survive a subsequent rescan (no overwrite by tags/derivation).

## 6. In-place preview playback

- [x] 6.1 Add the per-row preview player to the review page template: `<audio preload="none" src="/api/stream/{id}?quality=64">` with a play/stop toggle (inline vanilla JS, one row at a time); verify nothing is transcoded/cached until play is pressed, playback streams for an admin session, and `play_history`/feedback/queue rows are untouched after previewing (regression test on the record_play call sites if feasible, else documented manual check).

## 7. End-to-end verification on the real library

- [x] 7.1 Restart the real-library test instance (`/Volumes/music`, isolated db) with the new binary; verify after the startup/scheduled rescan: empty-field counts drop from the recorded baseline (47 title / 42 artist / 52 album), spot-check derived values against directory names, review page lists only the remainder, preview playback works from the page, an admin edit persists across another rescan, and the edited track leaves the list when completed; record results in the change notes.
- [x] 7.2 Full quality gate: `cargo test` all green, `tsc` strict + JS suites + esbuild build unchanged-green, `cargo build` release-clean; update README/docs if the admin nav or derivation behaviour is user-visible.