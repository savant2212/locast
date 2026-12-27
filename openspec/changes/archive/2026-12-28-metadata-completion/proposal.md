# Proposal

## Why

Real-library testing (Dec 2026, 1,360 files on the `/Volumes/music` SMB share) exposed the gap: a substantial share of the collection is untagged or partially tagged — live bootlegs (`MONSTER MAGNET/2. Live/...`), single-folder releases (`Агата Кристи - 1995 - Опиум, ALAC`), and rips with missing fields. Current counts on the live instance: **47 tracks with no title, 42 with no artist, 52 with no album**. Those rows surfaced during listening as blank/"Unknown title" queue entries — bad UX in the one place users actually look.

Meanwhile the directory structure of the library is rich and consistently personal (`Artist/…/Year - Album/NN - Title.ext`), and filenames carry track numbers and titles — but the indexer only uses tags. A title-only filename fallback already landed during the live test; this change generalizes it to artist/album/title, and adds the missing human loop for whatever derivation cannot confidently fix.

Library research (Dec 2026): for the *filename* half there is a purpose-built Rust crate — `trackparse` (spec-driven, cross-validated against JS/Python/Go/C ports, no `unsafe`, no regex, total function, one dependency) — validated by spike against the real library's messiest filenames. For the *directory* half no library exists (beets, DroppedNeedle, kumi, Linthra all hand-roll folder heuristics), and locast's conventions are personal anyway — so the directory walker is hand-rolled, fixture-driven, and conservative.

## What Changes

- **Indexer — path/filename metadata derivation**: when tag probing yields an empty artist, album, or title, derive the missing fields from the file's position in the library tree (conservative directory rules) and from its filename (via `trackparse`, Filename mode). Tags always win; derivation fills empty fields only and never fabricates values it is not confident about. Existing incomplete rows heal on rescan (the re-probe trigger is widened from title-only to artist/album/title).
- **Admin — "Bad metadata" review page**: a new authenticated admin page (`/admin/metadata`) listing every track still missing artist, album, or title after derivation, showing source location and the missing fields. Each row is **playable in place** (preview stream at the lowest ladder rung — identification is the point) and **editable** (new per-track metadata edit endpoint). Edits persist across rescans and are never overwritten by probing or derivation.
- Out of scope: writing tags back to source files; new MusicBrainz lookups (enrichment already covers MBID-driven repair); a provenance/"derived" column (deferred — see design Decision 5); clearing fields back to empty (edits set values only, v1); fuzzy cross-directory guessing.

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

- `library-indexing`: two added requirements — (1) missing metadata is completed from library paths and filenames; (2) an authenticated admin page reviews and repairs tracks with incomplete metadata, with in-place preview playback and persistent edits.

> Stacking note: `library-indexing` is introduced by the not-yet-archived `personal-music-radio` change. Archive (or sync) that change first so this delta applies onto the main spec cleanly. This change also builds on the real-library fixes already in the tree from that testing (scan serialization, COALESCE-empty-only metadata backfill, re-probe trigger, title-only filename fallback — the last one is generalized here).

## Impact

- `src/indexer.rs`: derivation wired into the probe → insert/re-probe paths; re-probe trigger widened; title-only fallback replaced by the new module.
- New module (e.g. `src/pathmeta.rs`): pure, fixture-tested derivation functions (directory rules + `trackparse` adapter).
- `Cargo.toml`: new dependency `trackparse` (pinned 0.8.x — young crate, see design Decision 1).
- `src/admin.rs` + `src/main.rs` + `templates/`: new page, nav link on existing admin templates, new edit endpoint.
- No schema migration expected (no provenance column in v1); no client (PWA) changes.
- Verification target: the live real-library instance (counts of empty-field tracks must drop after a rescan; review page must handle the remainder).