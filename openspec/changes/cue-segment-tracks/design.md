# Design — cue-segment-tracks

## Context

See proposal.md — Why. Current state that shapes the design:

- Indexer model: `file_sources` (keyed root_path + rel_path, `track_id` FK, sampled fingerprint, duration, tags) → `logical_tracks` (stable identity, dedupe grouping by normalized artist/album/title + duration tolerance). `LEFT JOIN logical_tracks` on `file_sources.track_id` already tolerates a null track id (unavailable-file handling).
- Streaming: whole-file transcode cached under `{track_id}-{quality}-{source_version}`; single-flight, cache-first serving resolved from catalog data alone, refcounted LRU eviction, degraded-mode freeze, orphan reclamation (`warmcache` registry reconciliation).
- Library facts (verified on the VPS): 126 sidecar `.cue` files; the non-split pattern is one FLAC + one multi-track cue (+ `.log`/`.accurip`/artifacts); already-split albums carry per-track-`FILE` cues (ignored safely); the library mount is CIFS, read-only to the container; server-local disk has ~24G free.
- Clients (Android app, PWA) and the queue/sequencer consume plain tracks: id, title, duration, stream URL.

## Goals / Non-Goals

**Goals**

- Cue-referenced single-file albums become per-track segment tracks with real titles/durations, indistinguishable from ordinary tracks for every consumer (queue, cache, clients, Auto).
- Segment artifacts in the transcode cache are song-sized and participate in the existing warm/registry/eviction/degraded machinery unchanged.
- Deterministic, repeatable migration: rescan re-derives segments; superseded whole-album tracks tombstone cleanly; history survives.

**Non-Goals**

- No embedded-chapter parsing (FF_METADATA CUE chunks) — the library uses sidecar cues exclusively (verified).
- No writes to the library mount; no materialized split files anywhere.
- No client-side changes (Android app, PWA untouched).
- No handling of genuinely long UNCUEd content (live sets, mixes stay single tracks).
- No per-segment MusicBrainz recording enrichment (cues carry no MBIDs).
- Cache cap-vs-disk sizing is the companion change `cache-headroom-guard`.

## Decisions

### 1. Virtual segments, not materialized splits

Segments are rows referencing the source file with offsets; nothing is written. Rationale: server disk cannot hold ~29 GB of split copies (24G free, also holding DB/backups); the library mount is read-only (and host-write blocked); per-segment transcode artifacts are strictly smaller than whole-album ones. Alternatives rejected: materialized splits (storage-infeasible; violates state-local-to-disk for CIFS output anyway), offline pre-split CLI (permanent ops burden, re-runs per new album).

### 2. Cue detection and parsing rules

- **Parse sidecar `.cue` text only** (`.accurip`/`.log` ignored — the `.cue` sidecar accompanies them).
- **Non-split detection**: cue declares exactly one distinct `FILE` AND ≥ 2 `TRACK` entries AND the referenced file exists under the cue's directory AND the file is indexed as a single track → segment it.
- **Already-split detection**: cue `FILE` entries are per-track (one FILE per TRACK, or N distinct FILEs) → ignore the cue entirely (AiC [restored] pattern; those albums index normally today).
- **Offsets**: `INDEX 01` per track, MM:SS:FF with FF = 1/75 s → ms = (mm·60 + ss)·1000 + FF·1000/75. Track start = its `INDEX 01`; segment end = next segment's start (inter-track gaps belong to the preceding segment's tail — standard cue playback); final segment ends at the probed file duration. `INDEX 00` (pregap) ignored.
- **Encoding**: UTF-8 first, latin-1 fallback (Russian collections in the library); never fail the scan on a cue — unparseable cue → single-track indexing + a report line (spec scenario).
- **Multi-CD** (CD1/CD2 dirs, each with its own cue + file): each cue is independent — falls out naturally.

### 3. Data model — a segment table, logical tracks stay canonical

`track_segments(track_id, file_source_id, start_ms, end_ms)` — one row per segment track. `logical_tracks` stays the canonical identity (feedback/selection FKs, dedupe grouping, catalog all unchanged); `file_sources` stays 1:1 with files; the segmented file's `track_id` goes null (the LEFT JOIN already tolerates it) and the segment table owns the association. Alternatives: offset columns on `logical_tracks` (conflates "one recording across encodings" with "a slice of one file" — breaks the dedupe model) and a synthetic album container track (extra identity with no consumers).

### 4. Segments are excluded from dedupe grouping

A segment track is derived from one specific file at fixed offsets; grouping it with tag-based duplicates of the same song would let `preferred_source` pick a source the offsets don't describe. Dedupe grouping skips segment tracks (they group with nothing; the existing ambiguity review is unaffected). Trade-off accepted: the same music indexed split AND non-split can play twice under different titles — visible, honest, and the admin can prune the library side.

### 5. Segment streaming via input-side seek

`stream.rs` transcodes a segment with ffmpeg input-side `-ss <start> -to <end>` (fast FLAC seek-table seek, sample-accurate after discard-until-target), into the existing per-track cache keyed `{segment_track_id}-{quality}-{source_version}` — keying, single-flight, cache-first serving, warm fill, registry, degraded freeze and orphan reclaim all apply unchanged because a segment is a track id. Catalog duration for a segment track = segment duration (clients see real lengths). Verification task: A/B segment boundaries against expected cue times on a real album (Nightwish CD1).

### 6. Migration — supersede cleanly with tombstones

First scan after deploy: cue detection → segment derivation → the whole-album track is **tombstoned** (existing 404 semantics; NOT deleted — feedback/selection FKs keep their history rows intact, no remapping table) → segment tracks created → the file's old cache artifacts become orphans and the existing registry reconciliation sweeps them. A changed/removed source re-derives or retires the same way; a file that becomes split (per-track files replacing the album file) re-derives identically. Rollback: segments are deterministic from library content — restoring the previous binary simply indexes the album file as one track again (tombstoned segments 404 as retired).

## Risks / Trade-offs

- **CIFS read amplification**: each segment transcode input-seeks within the source over the network share. FLAC seek tables make late-track seeks cheap; a file without a seek table decodes from the start (worst case = today's whole-file cost). Each segment transcodes once per rung; fill rate cap still protects the link.
- **Cue encoding quirks**: non-UTF-8 cues fall back to latin-1 — titles may be mojibake on exotic encodings; graceful by design, visible in the admin catalog.
- **Migration burst**: 91 files re-derived on the first scan — cue parsing + ffprobe only (cheap); segment artifacts warm at trickle pace under the existing fill rate cap, song-sized.
- **Dedupe exclusion** (Decision 4): split + non-split duplicates of the same album can coexist — accepted, admin-visible.
- **Pregap/gap edge cases**: hidden tracks and write gaps are best-effort via INDEX 01 semantics; pathological cues degrade to the unparseable-cue path.

## Migration Plan

1. Deploy with the feature; the next scheduled/rescan pass re-derives the 91 cue-referenced files (segments in, giant tracks tombstoned).
2. Watch: catalog counts (91 → ~900 segment tracks expected), giant-artifact orphan reclamation, first giant-track play now plays a real song.
3. No data surgery, no client updates, no config changes.

## Open Questions

None blocking — direction (virtual segments) and migration flavor (supersede cleanly) confirmed by the operator.