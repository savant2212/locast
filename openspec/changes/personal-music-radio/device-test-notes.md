# Device test notes — Android (Galaxy A14, Android 17, Chrome 159)

Run: 2026-12-27, device `A142` (Samsung Galaxy A14, 1084×2412), server on the
dev host via `adb reverse tcp:18099`. Test surface: Chrome tab + installed PWA
(WebAPK). Fixture library: 10 × 3-min FLAC tones, varied artists/genres.

## 7.3 — MVP smoke results

| Check | Result |
| --- | --- |
| Passkey enrollment → session | ✅ Samsung credential sheet ("This device"); enrollment ends signed in (Decision 8) |
| App shell | ✅ player, queue with pick-reason chips (`familiar`/`floor`, `discovery`/`new-addition`), cache panel, import panel |
| Autoplay policy | ✅ Chrome blocks autoplay; app degrades gracefully ("Autoplay was blocked — press play to start.") |
| Playback | ✅ whole-file Opus transcode server-side (192k default ladder); client plays via `blob:` object URLs from IndexedDB |
| Skip | ✅ head advances; `feedback_events` row with listened position (9.6 s / 180 s) + pick reasons |
| Like / Dislike | ✅ optimistic UI + server rows; dislike eviction persists across sessions (track gone from later queues) |
| PWA install | ✅ (after icon fix, below) WebAPK package, launcher icon, "App installed" notification |
| Standalone launch | ✅ isolated WebAPK storage → login view; remembered login ("tester2 — zero typing") |
| Passkey login (standalone) | ✅ assertion ceremony completes; player renders |
| Offline fallback | ✅ blob playback survives network loss; offline mode engages on OS `offline` event ("Offline — playing from cache."); feedback queues as pending ("…Queued for sync."); reconnect auto-syncs the full pending queue (server rows verified, pending store drains to 0) |
| Prefetch | ✅ automatic refill after actions (3 → 8 tracks, ~4.3 MB each at 192k) |

## Issues found on device (fixed during the run)

1. **Manifest had no icons** → Chrome Android refused install ("This app
   cannot be installed"). Fixed: `scripts/make-icons.mjs` (dependency-free
   PNG generation: radio-wave glyph, `any` + `maskable` at 192/512) and
   manifest `icons` entries. Install flow then completed end-to-end.
2. **Stale-bundle deploy hazard**: the cache-first SW precaches `/static`
   shell assets, and `cache.addAll`'s fetches can be served from the
   browser's *HTTP* cache (no `Cache-Control` from `ServeDir` → heuristic
   freshness), baking a stale `app.js` into every future SW install. Fixed:
   `Cache-Control: no-cache` (+ ETag revalidation) on `/static` responses;
   regression test `static_assets_revalidate_via_no_cache`.
3. **Player never entered offline mode on the OS `offline` event** — only
   on stream/fetch failures. With WiFi cut mid-playback (blob playback
   unaffected), a like reported "Like failed: Failed to fetch" even though
   the event *was* queued for sync. Fixed: `window.offline` →
   `enterOfflineMode()`; verified on device ("Liked. Queued for sync.").

## Observations (not app defects)

- **WebAPK standalone window does not render under `am start` automation**
  (transparent H2O pass-through, zero page loads) while a **launcher tap
  works perfectly**. Device/OneUI quirk with the `SameTaskWebApkActivity`
  path; recorded, no app-side action.
- **WebAPK storage is *not* isolated on this build**: the installed app and
  Chrome tabs share the profile's cookies/IndexedDB/localStorage (the
  standalone window showed the tab's exact cache state). An earlier
  standalone login-view sighting was the server being briefly down
  (`checkSession` fetch failure), not isolation. The standalone window is
  also CDP-targetable while it is the active window.
- **Offline *start-up* shows the login view** (session check can't reach the
  server). Consistent with "offline selection honors per-user identity" —
  identity is unverifiable offline. Recorded as a design consideration, not
  a defect: mid-session offline fallback (the specified scenario) works.
- `adb reverse --remove-all` left a stale forward active on this adb
  version (test-harness gotcha, recorded to avoid false "offline" results).
- **Background-tab freezing stalls in-page work**: a 100 MB IndexedDB write
  ran >15 min without progress while its tab was backgrounded; the identical
  write took **203 ms** with the window active. Test-harness gotcha (keep
  the target window foregrounded during CDP-driven storage tests), not an
  app defect.
- Chrome's quota estimate visible in-app: origin ~10 GB quota of a 113 GB
  data partition with ~24 GB free (`navigator.storage.estimate()`).

## 6.6 — Storage-quota spike results

Device: 113 GB data partition, ~24.9 GB free at test time; Chrome origin
quota ~10.0–10.3 GB (dynamic with free disk).

| Check | Result |
| --- | --- |
| `persist()` — Chrome-tab context | ✅ `persisted()` false at launch → app-style request **granted** → `persisted()` true after |
| `persist()` — installed PWA (standalone) | ✅ `persisted()` **true** in the standalone window; app's first-pin `persist()` request granted; no declined-advisory rendered |
| App cap enforcement | ✅ cap 100 MB applied over a 293 MB store → evicted to 93 MB (≤ cap), 20 unpinned records dropped |
| Pin protection | ✅ pinned track (4.1 MB) survived eviction untouched; UI row: "93 MB of 100 MB cap · 1 pinned" |
| 10 MB stepping beyond the app cap | ✅ 25 × 10 MB writes took the store 43 → 293 MB with **no** `QuotaExceededError` (Chrome origin quota ~10 GB ≫ app cap; quota errors only arise under real disk pressure) |
| Granted vs requested vs free | granted ~10.06 GB quota (grew to ~10.3 GB as disk freed); requested up to 293 MB in-store; device free ~24.9 GB |
| ~100 MB blob object-URL playback | ✅ 100 MB silent WAV stored (203 ms write), played via `blob:` object URL (currentTime advancing, duration 594 s as computed) |
| Upgrade replacement semantics | ✅ atomic single `put` replaced the 100 MB record with the "256k" variant in 22 ms (old blob dropped only on success); failure-path behavior under real quota pressure recorded in the disk-fill section below |
| Disk-fill phase (<2 GB free) | see below — failure modes mapped, distinct guidance state unit-verified for both real error classes, **real cache survived with no silent loss** |

### Disk-fill phase (free space driven to 18 MB, ~25.4 GB of filler)

- **Chrome's origin quota stays decoupled from live disk availability**
  (~10 GB nominal even at 1.7 GB free; 10 MB stepping wrote +400 MB with no
  error). `QuotaExceededError` therefore does **not** occur from disk
  pressure alone on this build.
- **Real FS exhaustion surfaces differently by layer**: a 200 MB IDB write
  failed as `DataError("Failed to write blobs (InvalidBlob)")` (50/100 MB
  writes still succeeded at ~350 MB free); at ~20 MB free even a 43 MB
  download failed earlier, at the network layer ("Failed to fetch").
  **Fix landed:** `isQuotaError()` now maps the blob-write `DataError` to
  the quota path so the distinct "Device storage critically low" guidance
  fires for the error class this device actually emits; regression-tested
  for both `QuotaExceededError` and `DataError` in `scripts/test-cache.mjs`
  (including pinned-record survival). On this build under *extreme*
  pressure failures surface before the write path (fetch layer), so the
  exact copy was verified at unit level + failure-mode mapping rather
  than a live UI repro.
- **The system self-heals under pressure**: within ~1–2 minutes Android's
  low-storage daemon + Chrome's storage purge reclaimed ~1–2 GB (app
  caches; the test's synthetic records were purged mid-run). Free space
  recovered from 18 MB to ~950 MB without intervention.
- **No silent cache loss while persistent**: throughout the pressure and
  purge activity, every *real* cached track record survived (16 records /
  99 MB intact and playable after cleanup); only synthetic test records
  were purged. `persisted()` remained true across all of it.
- **Recovery verified**: filler deleted → 27.5 GB free → IDB writes
  succeed again, cache panel normal (0 pinned after test unpins), playback
  resumes (streaming + cache paths both exercised).