# Design

## Context

Follows `personal-music-radio` (see its design.md for the indexing pipeline: `scan_root` → `scan_file` → ffprobe tags → provisional logical track → dedupe). Real-library testing established the working set:

- Roots are personal SMB shares with hand-built conventions, e.g.:
  - `Mötörhead (mp3)/01 - Studio albums/1992 - March Or Die [ESCA-5641]/11. March Or Die.mp3`
  - `Iron Maiden/IRON MAIDEN - 1988 - Seventh Son Of A Seventh Son/01. Moonchild.flac`
  - `Stone Sour - Discography/Albums/2013 - House Of …/05. …mp3` (type-label middle dirs)
  - `MONSTER MAGNET/2. Live/2010 - Karma To Burn - Garage Saarbrucken/CD1/05. …mp3` (CD subdirs)
  - `Агата Кристи - 1995 - Опиум, ALAC/04 - Вечная любовь.m4a` (single-folder release)
  - `Nytt Land - Songs from Elder Edda - Sköpun ' 2016 (mp3)/02 Nytt Land - Völuspá (…).mp3`
- Already in the tree from that testing: scan serialization (`SCAN_GUARD`), COALESCE-empty-only metadata backfill on re-probe, re-probe trigger for NULL-title rows, and a title-only `filename_title` fallback (171 tests green).
- Live-instance defect counts: 47 NULL/empty titles, 42 artists, 52 albums out of ~1,360 files.
- Playback recording (`record_play`) happens only in the feedback/advance paths — never in `stream.rs` — so preview streams cannot pollute play history or preference signals.

## Goals / Non-Goals

**Goals:**
- Fill missing artist/album/title from directory structure + filename, conservatively and idempotently, without ever overwriting tag values or manual edits.
- Heal existing incomplete rows on rescan.
- Give the admin a review page for the remainder: list, listen (in place), edit — with edits surviving rescans.

**Non-Goals:**
- No writes back to source files (tags on disk stay untouched).
- No new MusicBrainz/enrichment work; no provenance column; no field-clearing operation; no PWA/client changes.

## Decisions

### 1. Filename parsing: `trackparse` crate (pinned 0.8.x), behind a thin adapter

Research summary (Dec 2026):

| Candidate | Verdict |
|---|---|
| **`trackparse`** (Rust, MIT) | **Chosen.** Spec-driven (SPEC.md + shared fixtures, byte-identical output vs JS/Python/Go/C ports); no `unsafe`, no regex/backtracking, total function (never panics, no `Result`); single dep (`unicode-normalization`); `Parser` is `Send + Sync`, cheap to clone; dedicated **Filename mode** (extension strip, `_`→space, `01-Track` numbering); parses position, artists with roles, title, `full_title`, versions (remix/edit/live), year, junk; `known_artists` guard. |
| beets `fromfilename` plugin (Python) | Not dependabable (locast is Rust; Python plugin). Borrowed idea: ordered pattern cascade, complex-first. Its regex list informed our fixtures. |
| `guessit` (Python) | Video-oriented (movies/episodes), not music. Rejected. |
| `lofty` / `audiotags` / `taglib` / `music-metadata` (Rust) | Tag *readers* for file contents — locast already probes tags via ffprobe. Not path parsing. Rejected for this feature. |
| `mediakit` (Rust, v0.1.0) | Video filenames (season/episode/codec). Rejected. |
| Hand-rolled regexes (current `filename_title`) | Superseded: missed `01 Through Glass (Single Edit)` (no separator), edition-marker handling, credit splitting. |
| Folder/directory parsing | **No library exists anywhere** — every project hand-rolls it (DroppedNeedle, kumi, Linthra, lrcget). Hand-rolled here too (Decision 4). |

Spike validation against real library stems (Filename mode, 0.8.3) — all passed except one guarded case:

| Stem | Result |
|---|---|
| `11. March Or Die` | pos=11, title=`March Or Die` ✓ |
| `01 Through Glass (Single Edit)` (no separator) | pos=1, title=`Through Glass`, version=Edit ✓ (hand-rolled version failed) |
| `04 - Вечная любовь` (Cyrillic) | pos=4, title=`Вечная любовь` ✓ |
| `02 Nytt Land - Völuspá (Hljóðs bið ek allar)` | artist=`Nytt Land`, title=`Völuspá (…)` ✓ |
| `10. 2 A.M.` (digit-leading title) | pos=10, title=`2 A.M.` ✓ |
| `05. Hallucination Bomb ` (trailing space) | trimmed ✓ |
| `12-Some Song`, `3) Track Three` | pos + title ✓ |
| `05. Nightmare-The Dreamtime` | **mis-split**: artist=`Nightmare`, title=`The Dreamtime` ✗ → guard rule, Decision 3 |
| `07`, `REMASTER` | degenerate but harmless (title = stem) |

**Risk**: young crate — first publish Nov 2026, v0.8.x, ~115 downloads, single maintainer. **Mitigations**: pin the exact version; isolate all usage behind one adapter module (`pathmeta`) so a swap costs one file; fixture tests pin behaviour on real stems; MIT license, zero `unsafe`, spec + shared fixtures make behaviour auditable. Worst case fallback: an in-house beets-style cascade — the adapter boundary keeps that cheap.

`ParseOptions::known_artists` may be seeded with artist names already present in the catalog (cheap, prevents `&`/`and` splitting of band names like `Chase & Status`-style cases).

### 2. Catalog title uses `full_title`, not `title`

`title` strips edition markers into a separate `versions` field. Dedupe (task 2.3 of `personal-music-radio`) keeps parenthetical/bracketed suffixes significant — `(Single Edit)` vs `(Album Version)` vs `[live]` are legitimately *different* tracks (different durations, separate sources). Using `full_title` (title + versions re-attached) preserves that distinction; using `title` would collapse editions and corrupt the normalized group key.

### 3. Filename artist is adopted only under a guard (Decision: directory artist wins)

The spike's one failure (`Nightmare-The Dreamtime` → artist `Nightmare`) shows unspaced dashes inside titles get mis-split. Rule for the adapter `derive_title(stem, dir_artist)`:

- Parse the stem with `trackparse` (Filename mode) → position, artists, `full_title`.
- If a parsed artist exists **and** (no directory artist exists **or** it matches the directory artist case-insensitively): use `full_title` (and the parsed artist only when the directory yielded none).
- Otherwise (parsed artist conflicts with the directory artist): treat the split as untrustworthy — title = stem minus the leading track number, verbatim (e.g. `Nightmare-The Dreamtime`); the mis-split words stay in the title.
- Degenerate stems (digits-only, empty after strip) → fall back to the trimmed stem, never NULL when a stem exists.

Conservative by construction: a wrong-but-confident split is worse than a slightly ugly verbatim title, and the review page (Decision 7) is where humans fix the rest.

### 4. Directory derivation: hand-rolled, conservative, fixture-driven

Pure function over the relative path's directory segments (root excluded) + stem. Rules, each pinned by a fixture taken from the real library:

- **Artist** — from the top-level directory, normalized: strip trailing parentheticals (`(mp3)`, `(ALAC)`…), strip collection suffixes on a whitelist (` - Discography`, ` - Compilations`, ` - Singles`, ` - Live`, ` - Demos`, ` - Bootlegs`, case-insensitive). Single-directory releases (`Агата Кристи - 1995 - Опиум, ALAC`) split on ` - `: first segment = artist.
- **Album** — walk up from the file's directory toward the artist directory, skipping structural dirs: numbered type labels (`^\d+[.-]\s…` like `01 - Studio albums`, `2. Live`, `04 - Compilations`), disc markers (`CD1`, `Disc 2`, `LP1`, `CD1/`…), underscore-prefixed helpers (`_Sample`…), and an exact-match whitelist (Albums, Singles, Demos, Studio Albums, `Singles, EPs, Fan Club & Promo`, …). First remaining dir = album candidate, then clean: strip leading `<artist> - `, strip leading `^\d{4} - `, strip trailing ` [catalog]` bracket, strip trailing `, FORMAT` / ` (FORMAT)` tokens.
- **Confidence gate**: anything ambiguous (empty after cleaning, single generic word like `Albums` leaking through) → field stays empty. Derivation never invents; the review page catches the rest.
- Genre/year are *not* derived in v1 (year is partially recoverable from album-dir prefixes, but genre is not derivable from paths at all; year stays tag/enrichment territory).

### 5. Fill-empty-only invariant; no provenance column; no clearing (v1)

- Derivation runs **after** probing and fills only NULL/whitespace fields (the existing COALESCE-empty-only backfill); tags always beat derivation; manual edits (non-empty) always beat both. This makes derivation idempotent and rescan-safe with zero schema changes.
- Consequence accepted for v1: if a file is later re-tagged, an already-derived value is not replaced (admin edit or a future provenance feature handles that).
- The re-probe trigger (currently "title empty") widens to "artist OR album OR title empty", so existing incomplete rows heal on the next rescan/scheduled pass without a special migration.
- Provenance (`derived` flag per field) deferred: it would let the review page prioritize guesses, but adds schema + backfill + UI surface; revisit only if wrong derivations prove noisy.
- No clearing operation: an edit sets values; it cannot blank a field (a blanked field would be re-derived on rescan, silently undoing the admin — inconsistent UX).

### 6. Preview playback reuses the existing stream endpoint

Per-row `<audio preload="none" src="/api/stream/{track_id}?quality=64">` — nothing is transcoded or cached until the admin presses play; the admin session (an `AuthUser`) authenticates it like any stream. Preview streams do not touch queues, `play_history`, or feedback (`record_play` lives only in feedback/advance paths — verified). The 60/min stream rate limit applies and is sufficient for review work. Inline vanilla JS in the template (admin pages carry no TS bundle; one play/stop toggle per row is not worth build plumbing).

### 7. Review page + edit endpoint

- `GET /admin/metadata` (AdminUser): tracks where artist/album/title is NULL/whitespace, each row showing available fields, the missing ones (visually marked), source `root/rel` path (first available source), duration; stable ordering (by artist, album, title with empties last, then rel_path); pagination mirroring the catalog page (limit/offset + total). Nav link added to all existing admin templates.
- `POST /api/admin/metadata/{track_id}` (JSON `{artist?, album?, title?, genre?, year?}`): provided fields overwrite, omitted fields untouched; 404 unknown track, 409 when the track is tombstoned (mirrors `set_override` semantics); empty-string values rejected as bad request (no clearing, Decision 5). Edits do not change `dedupe_state` in v1 (grouping interactions stay with the existing override controls; noted as a follow-up candidate).
- A track leaves the list automatically once all three fields are non-empty.

## Risks / Trade-offs

- **Young dependency** (`trackparse`): mitigated by pinning, adapter isolation, and fixtures (Decision 1).
- **Wrong derivations** polluting queue UI: mitigated by the confidence gates (Decisions 3–4) — empty beats wrong; review page is the corrective loop.
- **Dedupe interaction**: derived artist/album/title feed the normalized group key; two copies of a song in differently-structured folders may now group where they previously stayed separate (or vice versa). Acceptable and arguably desirable; ambiguity rules (review on conflict) already guard merges.
- **SMB scan cost**: healing re-probes unchanged files whose fields are empty — bounded by the incomplete-row count (~140), not the whole library.

## Migration Plan

None (no schema change). On deploy: the startup/scheduled rescan re-probes incomplete rows and derives; the review page appears with the nav link. Rollback = revert the binary; derived values already stored are ordinary catalog values and harmless.

## Open Questions

- (none blocking) Seed `known_artists` from catalog artist names during derivation, or keep the crate default for v1? Default-first is fine; revisit if band-name splits show up in review.