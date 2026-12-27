# Verification notes — metadata-completion

Running record of verification evidence (task 2.2 corpus smoke, task 7.1
real-library end-to-end). Kept next to the planning artifacts like
`personal-music-radio/device-test-notes.md`.

## Task 2.2 — corpus smoke on the real library (2026-12-28)

Corpus: `SELECT rel_path FROM file_sources` from the live real-library
instance (`/Volumes/music` SMB share, isolated db) — **1,347 files**.

Run: `LOCAST_CORPUS=corpus.txt cargo test corpus_smoke -- --ignored --nocapture`

Result — derivation capability per field (independent of current tags):

| Field | Derivable | Coverage |
|---|---|---|
| artist | 1347 / 1347 | 100% |
| album | 1347 / 1347 | 100% |
| title | 1347 / 1347 | 100% |

Spot-checks (first 12 corpus entries, all `Alice in Chains`):

- `Alice in Chains [restored]/…/Facelift/01. We Die Young.flac` → artist
  `Alice in Chains [restored]`, album `Facelift`, title `We Die Young` ✓
- `…/Dirt/…` → album `Dirt`, titles `Them Bones`, `Rooster`, `God Smack`… ✓

Observations:
- Trailing non-catalog bracket tokens on artist dirs (`[restored]`) are
  kept — the same digit-gated rule that preserves `[Special Edition]` on
  albums (design Decision 4 step 3). Honest, and reviewable on the page.
- No derived value can overwrite a tagged one: `fill_derived` only touches
  empty fields and the SQL backfill is COALESCE-empty-only; pinned by the
  unit test `untagged_files_derive_metadata_from_directory_structure`
  ("tags beat derivation; empty fields still derive").

## Task 7.1 — real-library end-to-end (2026-12-28)

Instance: `/Volumes/music` SMB share, isolated db, port 18099, restarted
on the new binary (server4.log).

**Heal result** — startup rescan re-probed the incomplete rows and derived
every missing field (corpus prediction: 100% derivable — confirmed):

| Metric | Before | After (~2 min) |
|---|---|---|
| sources | 1356 | 1356 (4 legit content skips unchanged) |
| empty title | 47 | **0** |
| empty artist | 42 | **0** |
| empty album | 52 | **0** |

**Spot-checks** (derived vs directory names):
- `MONSTER MAGNET/2. Live/2010 - Corporation, Sheffield 2010 (2CD)/CD1/05.
  Hallucination Bomb .mp3` → artist `MONSTER MAGNET`, album `Corporation,
  Sheffield 2010 (2CD)`, title `Hallucination Bomb` ✓ (CD1 skipped)
- `Агата Кристи - 1995 - Опиум, ALAC/04 - Вечная любовь.m4a` → artist
  `Агата Кристи`, album `Опиум` (year + `, ALAC` stripped), title
  `Вечная любовь` ✓
- `Nytt Land - Songs from Elder Edda - Sköpun ' 2016 (mp3)/…` → artist
  `Nytt Land`, album `Songs from Elder Edda - Sköpun ' 2016` ✓
- Tags-win check: `Motörhead (mp3)/01 - Studio albums/1992 - March Or Die
  [ESCA-5641]/11. March Or Die.mp3` kept its **tag** values verbatim
  (`album: 'March Or Die [ESCA-5641]'` — ffprobe-confirmed tag; derivation
  correctly did not touch it) ✓

**Review page + preview (server-side)** with a CLI-issued admin session:
- `GET /admin/metadata` → 403 while the admin passkey is pending (correct:
  admin web access requires all three factors, Decision 8); bogus cookie →
  401 ✓. Page rendering + rows + auth gates covered by
  `incomplete_metadata_query_and_page` (router-level, real schema).
- `GET /api/stream/{id}?quality=64` with Range → **206**, `audio/ogg`,
  exact byte range ✓ — and `play_history` count unchanged (8 → 8):
  preview delivery records nothing (task 6.1 requirement; `record_play`
  exists only in feedback/queue-advance paths — grep-verified).

**Live browser pass** (completed 2026-12-28):

Issue found & fixed during this pass (user-auth surface, discovered via
task 7.1): the enroll page auto-started `navigator.credentials.create()`
right after `await fetch(options)`. Firefox (the browser in use) rejects
that with `NotAllowedError: "CredentialsContainer request is not allowed"`
when the tab is not active at call time or activation is lost — exactly
what happens when the enrollment link opens in a background/unfocused tab.
Firefox on macOS itself is fine for Touch ID (it uses the macOS WebAuthn
API since FF 122); this was purely ceremony-trigger UX.

Fix (`ts/enroll.ts`): options are pre-fetched on load (token consumed
there, unchanged), the auto-attempt stays as a head start, and every
failure leaves a pressable **"Create passkey now"** button — `create()`
runs directly inside the click handler (fresh activation, active tab, no
await before the call). `enroll.js` is outside the SW precache list and
`/static` is served no-cache, so the fix reaches clients on reload.
tsc strict + esbuild rebuild green. **Verified**: admin enrollment then
succeeded in the user's browser.

Live checks with the enrolled admin (CLI session + the browser session):
- `GET /admin/metadata` → **200**, renders "no tracks" + nav — the empty
  state is the outcome: derivation healed every incomplete row, so the
  review queue is empty. Row rendering/pagination/auth gates covered by
  `incomplete_metadata_query_and_page` (router-level, real schema).
- `GET /admin`, `GET /admin/catalog` → 200 (nav edits broke nothing).
- `POST /api/admin/metadata/{id}` on a real track → 200, genre updated;
  revert attempt with `{"genre":""}` → **400** — the no-clearing rule
  (Decision 5) firing correctly; the test value was restored via SQL
  (disposable test db; the API intentionally has no clear operation).
- Empty-field counts still **0/0/0** after all of the above.

Side effect observed (pre-existing dedupe behaviour, not a defect): the
heal rescan reported `review_opened=181`; total open dedupe reviews are
now 218 (214 `conflicting_groups`, 3 `duration_conflict`, 1
`missing_tags`). Derived names give the dedupe pass text keys to cluster
for the first time on the bootleg/edition-heavy folders, so pre-existing
ambiguities became visible as reviews. Resolving them is the admin's call
through the existing dedupe review page (`/admin`).

## Task 7.2 — quality gate (2026-12-28)

- `cargo test`: **180 passed, 0 failed, 1 ignored** (corpus smoke) ✓
- `cargo build`: clean, 7 warnings = pre-existing baseline ✓
- `tsc --strict` (es2022/dom): ✓ (no TS changes in this change)
- JS suites (`npm test`): quality selection + IndexedDB cache ✓
- esbuild (`npm run build`): ✓
- README updated: bad-metadata page bullet + derivation note in
  "Library roots" ✓