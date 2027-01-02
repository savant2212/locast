# Proposal

## Why

The library contains non-split, cue-indexed albums — single whole-album audio files with multi-track `.cue` sidecars (91 files > 15 min ≈ 29.3 GB; 65 files > 30 min ≈ 26.2 GB — Nightwish multi-edition releases, the Within Temptation album collection, Godsmack, Beseech, Agata Christie). The indexer treats each whole-album file as ONE track: skip skips the entire album, advance fires only after 80 minutes, titles are misleading (a 4-minute song title on a 75-minute file), client caches receive ~150 MB blobs against a 250 MB default cap (cap thrash, observed mid-play eviction of the playing record), and the server warm set spends 1.84 GB on 21 whole-album transcode artifacts with 80-minute refcount pins. Every client-facing layer (queue, cache, prefetch, Android Auto) assumes discrete tracks.

## What Changes

- The indexer parses sidecar `.cue` files: a cue referencing ONE audio file with MULTIPLE `TRACK` entries marks that file as non-split; the file is indexed as per-track **segments** — start/end derived from the cue's frame-accurate `INDEX 01` offsets (last segment ends at the probed file duration), per-track title/performer from the cue's `TITLE`/`PERFORMER` entries with album-level fallbacks.
- Per-track-`FILE` cues (each track its own file — the already-split Alice in Chains [restored] pattern) are detected and ignored; those albums index normally today and keep doing so.
- Genuinely long content WITHOUT a cue (live sets, DJ mixes) is untouched — only cue-referenced single files are segmented.
- Segment tracks are ordinary logical tracks everywhere downstream (queue, sequencing, catalog, dedupe, feedback): each gets its own stream endpoint, its own transcode artifact (song-sized, ~4–8 MB at the rungs in use), its own client-cache blob. `stream.rs` transcodes the segment offsets (`-ss`/`-to` against the source file) into the existing per-track cache; warm-set fill, registry, degraded-mode serving, orphan reclaim and refcounted LRU eviction apply unchanged.
- **Migration (supersede cleanly)**: on the next scan, a superseded whole-album track is replaced by its segments; historical feedback/selection rows keep referencing the retired ids as history. The retired tracks' cache artifacts become orphans and the existing reclaimer sweeps them. No id remapping table.
- **Zero client changes**: the Android app and PWA see discrete tracks with real titles and durations — their caches, prefetch, fallback and Auto surfaces work as designed (song-sized blobs stop thrashing the caps).

## Capabilities

### New Capabilities

(none — this extends existing capabilities)

### Modified Capabilities

- `library-indexing`: cue-referenced single-file albums are indexed as per-track segment tracks (cue parsing rules, already-split detection, supersede-on-rescan migration, per-segment metadata derivation).
- `audio-delivery`: segment tracks are delivered as discrete streams transcoded from their source-file offsets, with the existing range/seek, cache, warm-set and outage semantics applying per segment.

## Impact

- **Code**: `src/indexer.rs` (cue parser, segment derivation, supersede logic), `src/stream.rs` (offset transcode; cache keying unchanged — segments are track ids), DB migration (segment offsets on tracks or a segment table — design decides), `src/warmset.rs`/`src/warmcache.rs` (segments are active tracks; backlog/registry unchanged in shape), retention/orphan reclaim (superseded sources).
- **Client**: none (Android app, PWA unchanged).
- **Storage**: no duplication — segments reference the source file; transcode artifacts get smaller and finer-grained. CIFS read pattern: per-segment input seeks within the source FLAC; each segment transcodes once per rung (traffic comparable to or less than whole-file transcodes).
- **Server config**: none new — the existing `[cache]` knobs govern segment artifacts (the companion change `cache-headroom-guard` addresses cap-vs-disk sizing separately).
- **Data**: 91 existing giant tracks superseded on first rescan; their registry artifacts reclaimed by the existing orphan path.