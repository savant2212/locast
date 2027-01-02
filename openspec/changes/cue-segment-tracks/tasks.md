# Tasks — cue-segment-tracks

## 1. Cue parsing (pure, unit-tested)

- [x] 1.1 Cue-sheet parser in Rust: parse `.cue` text (FILE / TRACK / INDEX / TITLE / PERFORMER, album-level headers), UTF-8-first with latin-1 fallback, non-split detection (exactly one distinct FILE + ≥ 2 TRACK entries + referenced file present) vs already-split detection (per-track FILE entries → ignore), INDEX 01 MM:SS:FF → ms conversion (FF = 1/75 s), segment boundaries (track start = INDEX 01, end = next start, final end = probed file duration; INDEX 00 ignored). Unit tests with fixtures: single-file multi-track cue, per-track-FILE cue, malformed cue, non-UTF-8 cue, multi-CD pair. Gate: `cargo test` green, parser unit cases pass.

## 2. Data model

- [x] 2.1 Migration: `track_segments` table (track_id, file_source_id, start_ms, end_ms; FKs, index on file_source_id); confirm/relax `file_sources.track_id` nullability for segmented files (the LEFT JOIN already tolerates null). Gate: migration applies cleanly on a copy of the production DB; existing data untouched.

## 3. Indexer integration

- [x] 3.1 Scan flow: locate sidecar cues beside audio files; non-split → derive segments (duration from the existing probe), tombstone any superseded whole-album track, insert segment tracks (cue TITLE/PERFORMER with album-level/pathmeta fallbacks, segment duration), null the file's `track_id`; per-track-FILE cues ignored; unparseable cue → single-track indexing + report line. Gate: unit tests over a fixture library (non-split dir, split dir, uncued long file, malformed cue).
- [x] 3.2 Re-derivation on rescan: changed source re-derives its segments (old set tombstoned), removed source retires them, split-ified file re-derives the same way; dedupe grouping skips segment tracks. Gate: unit tests for each transition; tombstoned ids keep history FKs intact.
- [x] 3.3 Catalog/queue exposure: segment tracks surface with segment duration + cue-derived title/artist (no giant tracks in the catalog after a rescan of a cue album). Gate: catalog query tests; queue planning sees segments as ordinary tracks.

## 4. Streaming

- [x] 4.1 `stream.rs`: segment-aware source resolution (segment track → offsets → file source; preferred-source logic unchanged for ordinary tracks); input-side `-ss`/`-to` transcode into the existing per-track cache (key unchanged); served duration = segment duration. Gate: unit tests for resolution + offset plumbing; ordinary tracks unaffected.
- [ ] 4.2 Accuracy drill: A/B segment boundaries against expected cue times on a real album (Nightwish CD1) — first/last/middle segments, gap handling; range/seek works within a segment artifact. Gate: measured boundaries within cue-frame tolerance; skip/advance on a segment plays the right song.

## 5. Cache & warm integration

- [x] 5.1 Warm-set fill treats segments as active tracks (song-sized artifacts at the default rung under the existing rate cap); orphan reclamation sweeps the tombstoned giants' artifacts after supersession; degraded-mode freeze applies per segment. Gate: registry/backlog tests; production observation task in 6.1.

## 6. Production drill

- [ ] 6.1 Deploy to the VPS and run the migration drill: rescan re-derives the 91 cue-referenced files (~900 segment tracks expected; catalog counts recorded), giant-track artifacts reclaimed, a formerly-giant album now plays as real songs (skip advances per song), PWA prefetch pulls song-sized blobs, degraded-mode serving of a Ready segment works with the library root unreachable. Gate: evidence recorded in verification-notes.md; analyze/tests green.

## Workflow follow-up

- Record drill evidence in the change's verification-notes.md as tasks complete.
- Archive via openspec (sync the `library-indexing` + `audio-delivery` deltas into the main specs) once 6.1 is witnessed.