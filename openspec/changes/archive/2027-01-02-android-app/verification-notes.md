# Verification Notes — android-app

## 1.1 — Scaffold + build (2027-01-01)

Toolchain installed for this change:

- OpenJDK 17.0.21.1 (brew `openjdk@17`, keg-only; `JAVA_HOME=
  /opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home`)
- Flutter 3.50.1 stable / Dart 3.14.0 (brew cask `flutter` →
  `/opt/homebrew/share/flutter`)
- Android SDK at `~/Library/Android/sdk`: platform-tools,
  `platforms;android-36`, `build-tools;36.0.0`, licenses accepted
  (cmdline-tools via brew cask)

Gatekeeper incident (toolchain, not app): brew-extracted binaries
carried `com.apple.quarantine` and were SIGKILLed by the kernel —
the cmdline-tools `android` binary (`Killed: 9`) and 23,301 files
under the Flutter tree including `dartaotruntime` (symptom:
`kernel_snapshot_program failed: Exception` with no message, because
the frontend server was killed mid-spawn). Fixed with `xattr -dr
com.apple.quarantine` on both trees; user spotted the dartaotruntime
case.

Scaffold:

- `flutter create --org so.savant --project-name locast --platforms
  android app` → namespace/applicationId `so.savant.locast`.
- minSdk 30 set explicitly in `app/android/app/build.gradle.kts`
  (design D1: Android 11 = current Auto floor + passkey-backport
  headroom); compileSdk/targetSdk 36 (template latest);
  `app/android/local.properties` written (gitignored).
- `app/tool/build_apk.sh`: self-contained debug/release APK build
  script (exports JAVA_HOME/ANDROID_HOME fallbacks).

Gate evidence:

- `flutter pub get`; `flutter analyze`: **No issues found**.
- `flutter build apk --debug`: ✓ Built
  `build/app/outputs/flutter-apk/app-debug.apk`.
- Test device: moto g(9) plus (`ZY227PH7N7`), Android 11 / API 30,
  arm64-v8a, GMS present — the D1 baseline device.
- `adb install -r`: **Success**. Launch: process alive
  (`pidof so.savant.locast`), `dumpsys activity activities`:
  **ResumedActivity = so.savant.locast/.MainActivity**; crash
  buffer shows no locast entries (one unrelated F-Droid crash).
  logcat: `WindowManager: Displayed so.savant.locast/.MainActivity`
  (first frame drawn) + FlutterJNI viewport metrics flowing.
- Visual confirmation: obtained during the 1.2 drill (first-launch
  screenshot, light Material 3 UI); later captures hit a black-frame
  screencap artifact — see the 1.2 caveat.

## 1.2 — Server endpoint configuration + API client (2027-01-01)

Implementation:

- `lib/src/config/endpoint.dart`: origin-only endpoint parse/normalize
  (explicit scheme required — silent guessing would misconfigure
  LAN-vs-TLS instances; default ports dropped; path/query/fragment
  rejected) + persisted `EndpointStore`.
- `lib/src/net/session_store.dart`: per-endpoint `locast_session`
  cookie persistence behind a `KeyValueStore` abstraction; the
  in-memory impl exists because TestWidgetsFlutterBinding overrides
  HttpClient globally (every request would return 400), so client
  tests run without the binding against a real loopback server.
- `lib/src/net/locast_client.dart`: dart:io client — persisted session
  cookie attach + Set-Cookie capture (value / Max-Age=0 clear), 8 s
  connect + 12 s request timeouts, typed `LocastException`
  (connection / server / auth; 401/403 → auth, never the offline
  fallback), `probe()` (/healthz), `checkSession()` (/api/me).
- `lib/main.dart`: first-launch endpoint prompt (spec scenario
  "First-launch configuration") + home status stub (endpoint,
  reachability, retry, change server); debugPrint telemetry for
  drills.
- Manifest: INTERNET permission + `usesCleartextTraffic` — self-hosted
  endpoints are frequently plain http on a LAN and the user chooses
  their own endpoint; https keeps full platform TLS validation
  (recorded in design D7).
- Flutter 3.50 deprecation: `package:flutter/material.dart` →
  `package:material_ui/material_ui.dart` (the template's own dep).

Static gates: `flutter analyze` No issues; `flutter test` **11/11**
(endpoint parse/normalize, cookie parse, probe, timeout typing,
checkSession, per-endpoint persistence).

Device drill (moto g(9) plus, ZY227PH7N7):

- First launch shows the endpoint prompt (screenshot). Typed
  `https://locast.savant.so` + Save → persisted (run-as prefs:
  `flutter.server_endpoint`).
- Positive: logcat `locast probe https://locast.savant.so -> HTTP 200`
  — TLS from the phone to the VPS instance.
- Negative: seeded blackhole endpoint `https://10.255.255.1:8443`
  via a run-as prefs write; relaunch → typed connection error within
  the 8 s connect timeout (`cannot reach …: HTTP connection timed out
  after 0:00:08`) — clear error, bounded wait, no hang. Good endpoint
  restored afterwards (probe 200 again).
- Fixed en route: error messages interpolated the Endpoint wrapper
  ("Instance of 'Endpoint'") → `${endpoint.baseUrl}`.
- Capture caveat: `screencap` intermittently returns black frames for
  the Flutter surface after input interaction on this device (the same
  build captured fine before interaction); drill state was verified
  via prefs + logcat instead. Device quirk, not an app fault.

## 2.1 — Passkey provider interface + Kotlin Credential Manager channel (2027-01-01)

Implementation:

- `lib/src/auth/passkey_provider.dart`: `PasskeyProvider` contract
  (isAvailable / create / get), `PasskeyCeremonyException` with
  cancelled / unavailable / failed kinds mapped from channel error
  codes, `MethodChannelPasskeyProvider` (adapter #1), and pure option
  shaping (`shapeLoginOptions` injects `rpId`, `shapeCreateOptions`
  injects `rp.id` — browsers derive the relying party from the page
  origin, a native app must state the endpoint host).
- `PasskeyChannel.kt` (Kotlin, adapter): MethodChannel over
  `androidx.credentials` — create via `CreatePublicKeyCredentialRequest`
  → `CreatePublicKeyCredentialResponse.registrationResponseJson`,
  assertion via `GetPublicKeyCredentialOption` →
  `PublicKeyCredential.authenticationResponseJson` (both are the
  WebAuthn payload JSON the server's webauthn-rs verify consumes;
  ts/auth.ts / ts/enroll.ts wire format). Availability: GMS presence
  below API 34 (`GoogleApiAvailability`), platform Credential Manager
  from 34. Ceremony exceptions mapped to channel error kinds.
- `MainActivity.kt`: channel registration + coroutine scope lifecycle.
- Gradle: `androidx.credentials:credentials` +
  `credentials-play-services-auth` 1.7.0-alpha03 (Google's documented
  pair), `kotlinx-coroutines-android`, `play-services-base` (compile-
  visible GMS presence check).
- API names grounded against the actual AAR (`javap` on the Gradle
  cache): first guess (`attestationResponseJson` on PublicKeyCredential)
  was wrong — the create side carries `registrationResponseJson` on
  `CreatePublicKeyCredentialResponse`; compiler + jar inspection fixed
  it in one iteration.

Gates:

- `flutter analyze` clean; `flutter test` **15/15** (option shaping ×3,
  failure-code mapping ×1, plus the 1.2 suite).
- Device check (moto g(9) plus): logcat `passkey provider available:
  true` — the GMS-backport availability path on the API 30 baseline
  device; probe still HTTP 200 (no regression).
- GMS isolation audit: zero `com.google.android.gms` / `GoogleApi`
  references in `lib/` + `test/`; the only Kotlin importer is
  `PasskeyChannel.kt` (the adapter), per design D3.
## 2.2 — Enrollment flow (implementation complete, drill pending — 2027-01-01)

- Implemented: `auth_service.dart` (options → shapeCreateOptions with
  injected rpId → creation ceremony → verify → session + remembered
  login), `auth_screen.dart` (token field + explicit ceremony tap),
  SessionStore remembered-login, AppRoot session gate. Drill
  telemetry via debugPrint (`enroll: …` steps) for logcat evidence.
- Gates so far: `flutter analyze` clean; auth suite green (17/17 at
  implementation, now 22/22 with the enrollment-qr parse suite);
  debug APK built + installed on the test device.
- Device drill deliberately deferred to the enrollment-qr scan path
  (that change's task 3.1): scan the CLI-printed terminal QR → fill →
  ceremony. 2.2 stays unchecked until the drill evidence is recorded.

## 2.2 drill — first attempt failed on DAL binding (2027-01-01, re-drill pending)

- Device drill against the VPS: options request + ceremony launch OK,
  then GMS Credential Manager rejected creation:
  `cvjs: [50152] RP ID cannot be validated` (RegistrationChimeraActivity,
  pre-biometric). The app mapped and surfaced it cleanly
  (`enroll: ceremony failure: passkey ceremony failed: …`) — the error
  path itself worked as spec'd.
- Root cause: GMS `ValidateRpIdOperation` validates native callers via
  Digital Asset Links; `https://locast.savant.so/.well-known/
  assetlinks.json` did not exist. Server options JSON verified correct
  in the same pass (`rp.id = locast.savant.so`, throwaway-diag token).
- Fix (design D11, task 2.4): assetlinks.json served nginx-direct with
  both relations + the debug-keystore SHA-256 fingerprint; staged on the
  VPS, awaiting the operator's sudo apply (nginx reload).
- Also fixed from the same drill: scanner opened the camera during the
  permission dialog (enrollment-qr notes).

## 2.2 drill — DAL fix verified; second failure is the facet origin (2027-01-01)

- DAL binding applied by the operator (nginx conf + reload/restart) and
  verified externally: `https://locast.savant.so/.well-known/
  assetlinks.json` → 200 JSON, both relations, package + debug-cert
  SHA-256.
- Re-drill: the device ceremony now **completes** (`Registration-
  ChimeraActivity finished successfully` → `enroll: ceremony completed,
  verifying`) — the RP ID/DAL fix is proven. Server verification then
  rejected the credential: "The clients relying party origin does not
  match our servers information" — native ceremonies stamp
  `android:apk-key-hash:<hash>`, never a web origin.
- Fix lives in the companion change `native-passkey-origins` (design
  D12); this drill completes with its task 2.2 re-drill.

## 2.2/2.4 — Drill passed end-to-end (2027-01-02)

Final chain on the test device (moto g(9) plus, API 30, GMS):
scan QR → options → Credential Manager creation ceremony (DAL-validated
rp id, biometric) → server verify accepts the native facet origin
(`native-passkey-origins`) → `enroll: session established for admin` →
home shows "Signed in as admin" + endpoint reachable. Server log:
`passkey enrolled; session established`. Tasks 2.2 and 2.4 closed;
remembered-login zero-typing assertion remains for 2.3 (the session
persists across the drill's app restarts via SessionStore).

## 2.3 — Login + logout (implementation complete; device drill at the platform limit — 2027-01-02)

Implementation + suites:

- `AuthService.login`: options → assertion ceremony (rpId = endpoint
  host where a browser derives it from the page origin) → verify →
  session + remembered login. `AuthService.logout`: server destroy
  (best-effort — a gone server must not trap a dead local session) +
  local cookie clear; remembered login kept (convenience hint, not a
  credential — ts/auth.ts Decision 8).
- App suite 25/25 (`flutter test`): zero-typing assertion shape +
  rpId injection; logout drops the session and keeps the remembered
  login; verify failure propagates the server message verbatim; no
  session persisted on failure.
- Indistinguishability baseline is server-side (user-auth suite:
  unknown login / disabled account / bad assertion → one uniform
  error); the client surfaces it verbatim, adding no case-specific
  information of its own.

Device drill (ZY227PH7N7) — demonstrated:

- Logout terminates the session: logcat 01:13:14 `logout: terminating
  session`; app lands on the zero-typing "Welcome back" screen (no
  token field).
- Zero-typing UI + assertion invocation: `login: requesting assertion
  options` 01:13:15; ceremony invoked through Credential Manager.
- Failure states explicit (ceremony cancelled/unavailable/failed;
  server error verbatim; token escape hatch never traps).

Device drill — blocked by platform (postmortem):

The happy-path assertion is unachievable on this device: the GMS
26.49.34 Credential Manager backport on API 30 saves locally-created
passkeys as orphan local entries.

1. Enroll 01:04:31 verified server-side (`0142A1F3…AE2A`); the
   credential appears in no discovery surface: PM passkey filter
   (facebook.com only), `ListPasskeyCredentials` result 0 (chooser),
   `ListCryptauthKeys` result 0.
2. Create with exclude list `[jan1-a, jan1-b]` passes (01:04); create
   with that list plus `0142A1F3` fails — app path 00:54 and Chrome
   FIDO2 path 01:16 (`cr_Fido2Request … error: 11 [50157] One of the
   excluded credentials exists on the local device`) → the credential
   sits in the device's internal local store but never registers with
   PM/sync/discovery.
3. Chrome's web path (FIDO2) fails identically → not app/CredMan
   specific.
4. Contrast: facebook.com passkeys are PM-visible ("Аккаунтов: 4") =
   synced from enrolled devices; this device holds no CryptAuth
   device-authorization keys, so sync registration cannot complete
   here. Every locast passkey created on this device orphans.
5. No app-side lever: no account/provider API on the get path; two
   independent enrollments, two empty discovery queries nine minutes
   apart — not sync latency.

Gate coverage: the device clause is demonstrated to the platform
limit (logout/session termination, zero-typing UI, ceremony
invocation, failure-state display); the assertion happy path and the
verbatim login-failure display are covered by the suites (server
uniformity + client propagation + failure-state tests). Three
single-use tokens were consumed by the blocked attempts (normal
single-use consumption). User decision 2027-01-02: no
account-switch/re-add repair attempted; the documented limitation is
accepted.

## 2.3 device witness — second device, healthy round-trip (2027-01-02)

Device 2: model A142, Android 17 (API 37), credential provider =
**Bitwarden** — a third-party CredMan provider; the Google Password
Manager path is not offered on this phone. Full 2.3 gate on a device
where the platform shows its work:

- Enroll: token → CredMan creation via Bitwarden → server verify →
  `enroll: session established for admin` (01:23:36).
- Logout: `logout: terminating session` (01:23:54).
- Zero-typing assertion: `login: requesting assertion options`
  (01:23:56) → provider unlock (Bitwarden UI is FLAG_SECURE —
  screencap returns black over it; logs unaffected) → `login:
  ceremony completed, verifying` → `login: session established for
  admin` (01:24:01) → home shows "Signed in as admin / reachable".

This witnesses the happy-path assertion clause on a healthy device and
proves provider independence: the app round-trips through a non-GMS
CredMan provider. The moto g(9) plus limitation above stands unchanged
— it is provider/platform-specific (GMS 26.49.34 backport orphan-save
on API 30), not an app-contract defect.

Device-2 quirks (recorded, not blocking): a one-off Flutter engine
stall right after the endpoint-save transition (black framebuffer,
silent isolate, no crash; resolved by app restart); screencap returns
black over FLAG_SECURE provider windows.

## 3.1 — Queue/playback engine (2027-01-02)

Implementation:

- `app/lib/src/playback/`: `quality.dart` (ladder + EWMA ported from
  ts/quality.ts), `feedback.dart` (pinned Decision-14 payload +
  pending mirror + UUID v4 ids), `history.dart` (previoustrack stack,
  cap 20), `engine.dart` (head-following, completion/advance with
  409-stale refetch, skip as feedback event with listen context,
  like/dislike toggles, detour rule D4, honest statuses), `live.dart`
  (LocastQueueApi, JustAudioBackend with session-cookie headers,
  StreamProber Range-head measurement).
- Contract interpretation: the task text says "skip via
  `/api/me/queue/advance`"; the drilled PWA reference is explicit that
  **skip is a feedback event** (server hook evicts + promotes +
  refills) while advance is natural completion. ts/player.ts governs.
- Drill-found bug fixed: `Endpoint.url(path)` percent-encodes a
  literal `?`, so stream URLs must attach quality via
  `queryParameters` (`streamUri`); the probe had the same shape.

Gates:

- `flutter analyze`: no issues; `flutter test`: **45/45** including
  the playback group (ladder rungs + scarcity floor, EWMA invalid-sample
  ignore, pending mirror add/list/remove + corrupt-storage degradation,
  history dedupe/cap/previous rules, engine: head-following, advance
  payload + stale refetch, skip listen-context + ack, failed-skip mirror
  persistence, like/dislike event types, failed-like leaves the flag,
  previoustrack restart/detour/restore, empty-queue stop).
- Device drill (A142, Android 17, against the VPS): playback of
  "Re-Align" (Godsmack) with catalog metadata + advancing position
  (audio HAL `startSource`/`createPlaybackHandler` confirmed); pause
  froze the position (0:17 across 4s), resume advanced (0:08 → 0:15);
  skip promoted the head to "Ни там, ни тут" (Агата Кристи · Опиум)
  with its discovery/new-addition reason chips; like → "Liked.";
  dislike → "Disliked — it will be excluded." (status lines appear only
  on the success path, so the server accepted both events).
- Server contract re-confirmed: `GET /api/stream/{id}?quality=…` answers
  206 with the session cookie and 401 without (session-scoped surface;
  the native player attaches the cookie via just_audio request headers,
  `useProxyForRequestHeaders: false`).

Device-2 quirks (recorded, not blocking): intermittent black-frame
screencaps / engine stalls on this OEM (several times tonight; resolved
by restart or by waiting); uiautomator semantics only expose the tree
while the UI renders. Control-row tap coordinates shift when the
reason-chip row appears — taps must be re-aimed after layout changes.

## 3.2 — Foreground media service / MediaSession / Auto (2027-01-02)

Implementation:

- `audio_service` 0.18.19 + `audio_session` 0.2.4. `LocastAudioHandler`
  extends `BaseAudioHandler` and doubles as the engine's `AudioBackend`
  (the engine never learns the difference): transport commands map onto
  queue semantics — system "next" is the app's skip (feedback event),
  "previous" is the D4 rule, `stop()` serves both roles behind a
  re-entrancy guard because `PlayerEngine.stopPlayback` echoes into it.
- `AudioService.init` before `runApp`; `MainActivity : AudioServiceActivity`;
  manifest: `AudioService` (foregroundServiceType=mediaPlayback) +
  `MediaButtonReceiver` + WAKE_LOCK / FOREGROUND_SERVICE /
  FOREGROUND_SERVICE_MEDIA_PLAYBACK / POST_NOTIFICATIONS. The
  notification permission (API 33+ runtime) is requested at startup
  best-effort: playback never depends on it, only the notification's
  visibility does.
- Focus: audio_session configured (usage=media, willPauseWhenDucked
  false); interruptions normalized into `DuckPausePolicy` — pure logic,
  unit-tested: duck begins/ends idempotently; pause-loss pauses only a
  playing transport and resumes only *our* pause; unknown losses leave
  the platform's state alone; `reset()` so a stopped transport is never
  resurrected. becomingNoisy pauses.
- MediaSession sync: metadata via CAA artwork exactly mirroring
  ts/player.ts `coverArtwork` (`{caaId}-500.jpg` / `front-500.jpg`);
  `playbackState` carries `playing`, `updatePosition`,
  `bufferedPosition` and prev/play-pause/next controls, refreshed on
  every engine tick (positionStream → notifyListeners → sync), so the
  notification progress tracks playback. just_audio `ProcessingState`
  mapped onto the platform's `AudioProcessingState`.

Gates:

- `flutter analyze`: no issues; `flutter test`: **54/54** (45 from 3.1
  plus 9 new: DuckPausePolicy duck/pause/unknown/double-begin/reset
  semantics, coverArtUri caaId-vs-front-vs-none).
- Device drill (A142 against the VPS):
  - Foreground service up: `startForegroundCount=1`; transport
    notification present (channel `so.savant.locast.playback`,
    `category=transport`, 3 actions).
  - **Screen-off survival** (the regression this task fixes): position
    0:24 before a 75s screen lock → 1:55 after unlock, same track, same
    process — playback ran through the lock. (The pre-3.2 build stopped
    at screen-off; user-witnessed.)
  - Transport via injected media keys (the same MediaSession path Auto
    and headset/steering-wheel keys use): PLAY_PAUSE → session
    `PAUSED(2)`, native `AudioTrack: pause`, UI position frozen (2:38
    across 4s); NEXT → head skipped to Stone Sour "Come What (ever)
    May" with reason chips and session metadata updated to it;
    PREVIOUS past the 10s mark → D4 detour to Tool "Part Of Me"
    (previous history item), metadata updated again. Session tracked
    position/buffer while playing.
  - MediaSession registered (`media-session/107`) with metadata
    (title/artist/album), `usage=USAGE_MEDIA` attrs, media-button
    receiver bound.
- Navigation-voice duck/resume and the Android Auto head unit could not
  be drilled on the available hardware: no navigation app to interrupt
  with, no head unit. Recorded limitation — the duck/pause decision
  logic is unit-tested, the focus session is configured and confirmed
  (`usage=USAGE_MEDIA`), and the Auto-facing surface (MediaSession
  metadata + transport actions + media-button routing) is the same one
  drilled via injected keys above.

Device-2 quirks (recorded, not blocking): `input keyevent 128`
(KEYCODE_MEDIA_PAUSE) is not routed by this OEM's injection (126
PLAY_PAUSE and 87/88 next/previous are); uiautomator dumps can come
back empty for a few seconds right after unlock.

## 4.1 — Offline file cache (2027-01-02)

Implementation:

- `cache_policy.dart`: the pure D5 port, 1:1 from ts/cache.ts —
  clamp bounds (100–2000, default 250), `evictionOrder` (pinned never
  candidates; stale prefetched oldest-`lastUsed` first, then upcoming
  tail-first with oldest-used tie-break), `planEviction` (prefix until
  under cap; under-delivers when only pinned remain), `needsUpgrade`
  (upcoming below the 192 floor only), `offlineSelectionOrder` (pinned
  LRU → queue-mirror order → liked / not-recently-played; exclude
  dropped when others remain, kept when alone).
- `audio_cache.dart`: whole-file blobs on app-specific storage, keyed
  **(endpoint, user)** — `files/cache/<endpointKey>/users/<userId>/`
  with records.json (metadata + cap accounting), blobs/, queue mirror,
  flags, plays; cap lives at the endpoint level (device+endpoint
  setting). Atomic writes everywhere (temp+rename — a failed write
  never removes the existing track, the native `put` parity). Write-path
  enforcement: a disk-full `FileSystemException` evicts unpinned,
  retries once, then returns `quota` (distinct "device storage
  critically low" state — never a silent failure); proactive enforcement
  after every successful write; `pinnedOverCap` for the warn-and-unpin
  path. `loadQueueMirror` returns null when absent (ts parity — the
  drill caught the first port always returning an empty mirror).
- `prefetch.dart`: generation-guarded batch — next 5 upcoming at the
  client-selected quality, already-cached skipped, per-track
  best-effort (playback never waits), upgrade pass after the batch
  (raise upcoming < 192 to the floor, gated on measured traffic,
  never downgrade, existing track kept on failure/quota).
- Engine wiring: cache-first `loadTrack` (cached track → `playFile` +
  touch, no stream/probe); `recordPlay` on non-detour loads; like/dislike
  write through to the durable flag mirror (awaited) and the mirror wins
  on load; queue mirror + prefetch scheduled on every successful
  refresh; metadata fallback from the cached record when the API
  returns null *or* throws (the drill caught that the adapter swallows
  `LocastException` into null, so a catch-only fallback never fired).
- `AudioBackend.playFile` (just_audio `setFilePath`),
  `LocastClient.downloadUri` (cookie-carrying whole-file GET), cache
  panel UI (per-track pin/unpin, cap setting, quota + pinned-over-cap
  warnings). `path_provider` note: 2.3.2 maps
  `getApplicationSupportDirectory()` to `filesDir` on Android.

Gates:

- `flutter analyze`: no issues; `flutter test`: **87/87** (45 + 9 from
  3.1/3.2, plus 33 new: policy orderings/plans/eligibility/selection,
  store put/replace/pin/touch/evict/cap/mirror/flags/plays/keying,
  engine cache-first vs stream + offline meta fallback (null and throw
  paths) + flag durability + recordPlay detour exclusion + mirror
  refresh, prefetch next-5/skip-cached/generation-guard/upgrade/scarce-
  traffic).
- Device drill (A142 against the VPS):
  - Prefetch filled the next 5 upcoming at 256 kbps with catalog
    metadata + pickReason (records.json + blobs inspected via
    `run-as`); the cache kept growing during the drill (final panel:
    90.4 MB of 250 MB cap).
  - Cache-first playback witnessed live twice ("load <id> from cache"):
    cached heads play from file with no stream fetch.
  - Pin via the panel UI → records.json `pinned: true`, "Unpin" state
    rendered.
  - Eviction pressure: three stale 120 MB records planted (423 MB
    total > cap) → the next prefetch write evicted the two oldest
    (plan stops once under cap), **the pinned track survived**, records
    and blobs stayed consistent. (Planting technique recorded: the cap
    floor is 100 MB, so organic over-cap growth is impractical on a
    ~8 MB/track catalog; the policy itself is unit-proven.)
  - **Server unreachable**: wifi + mobile data disabled → prev-detour
    loaded the cached "From Here To Eternity" **from file** (position
    0:05 → 0:12 advancing offline) with the **cached record's
    metadata** in UI and MediaSession (title/artist/album — the
    Auto/offline surface stays honest without the server).
  - Quality upgrade without downgrade: unit-proven (upcoming < 192
    raised to the floor; scarce traffic leaves tracks as-is); on the
    device every cached record was already ≥ the floor (256), so the
    pass correctly no-opped.

Drill findings / device quirks (recorded, not blocking):

- This OEM's logcat main buffer is 256 KiB and churns in seconds (MTK
  app-state spam) — `logcat -G 16M` is required for post-hoc
  observation; live captures are the fallback.
- USB dropped twice during the drill session; the app process was
  replaced once mid-drill with unknown cause (device load average 27;
  no crash trace survived) — playback/service recovered on its own.
- Screen auto-locks with a PIN keyguard between batches (`wm
  dismiss-keyguard` does not bypass it); `screen_off_timeout` raised
  for the drill.
- Status-line changes shift control-row coordinates — taps must be
  re-aimed after every layout change (seen repeatedly tonight).
- A prefetch download attempted right after a wifi/data toggle failed
  silently (VPN re-establishment window) — the driver's best-effort
  skip is by design; the next refresh succeeded.
- Observation for 5.1: skipping *during a previoustrack detour* sends
  feedback for the detour track (not in the server queue); the head
  then reloads on the next refresh. Out of 4.1 scope — the fallback
  task should decide the intended semantics.

## 5.1 — Resilient offline fallback (2027-01-02)

Implementation (mirrors ts/player.ts + the drilled resilient-offline-
fallback change):

- **Probe convergence over the four playback-path failures**: queue
  fetch (network-level or 5xx → fallback; 401 → rethrow for the auth
  flow — "session expiry is not offline"), stream/playback error
  (offline → cached queue continues; healthy server → the server skip
  primitive replaces the unplayable entry), skip-feedback failure and
  advance failure (probe → offline → fallback with `advance` — the
  failing track yields the floor even when cached; healthy → honest
  status + one refresh). The probe is the queue endpoint itself:
  healthy / offline (network error or 5xx) / unauthenticated (401).
- **Offline entry**: idempotent; the cached queue is built with the
  D5 selection order (pinned → prefetched-upcoming → liked/not-
  recently-played, current excluded); a cached head continues
  untouched, otherwise the offline head starts as a detour. A re-
  failure voids any deferred re-sync.
- **Deferred re-sync** (design decision 4): recovery sets
  `resyncPending` — the detour track keeps playing to its natural
  boundary (end or skip); at the boundary the server queue resumes
  with no feedback posted for the detour track (it sits outside the
  queue). The queue panel refreshes during the deferral window.
- **Pending-feedback flush**: on exit, pending events flush in
  clientTimestamp order; ack-clean on success, drop on 400
  (permanently invalid), keep on 401/network (retry later). The
  server dedupes by client UUID, so replays are idempotent. Skip and
  like/dislike both mirror before sending (ts `sendFeedback` parity) —
  a failed send never loses the event.
- **Recovery probe**: bounded 30s poll while offline (server-side
  outages never fire a connectivity event); a non-5xx answer —
  including 401 — counts as recovered.
- **Per-device toggle** (default on): gates every entry trigger; off
  = classic halt with honest statuses, cache/prefetch/pin unaffected.
  Persisted (`flutter.playback.offline-fallback.v1`), surfaced in the
  cache sheet; an "Offline" indicator joins the status line.
- **recordPlay alignment** (4.1 correction): the recent-play mirror
  now stamps completions and skips (ts parity), not loads — offline
  selection avoids tracks the user just heard/rejected, not tracks
  that merely started. The 4.1 tests were updated accordingly.
- The 4.1 observation (skip during a previoustrack detour) is
  resolved by reference parity: during a deferred re-sync the skip
  resumes the server queue without feedback; during an online detour
  the feedback goes out exactly as ts sends it; offline detour skips
  mirror as pending and continue the cached queue.

Gates:

- `flutter analyze`: no issues; `flutter test`: **108/108** (87 + 21
  new fallback tests: probe mapping (connection/5xx/401/non-5xx),
  fallback entry per failure path, toggle-off honesty on all paths,
  floor-yielding on advance/skip/stream failure, cached-head
  continuation, empty-queue halt, offline previous cached-only,
  deferred re-sync (skip + end boundaries, re-entry voids), flush
  order/400-drop/401-keep/network-keep, offline like "Queued for
  sync" + flag write-through, recovery probe 5xx-stay/401-exit).
- Device drill (A142 against the VPS, mirroring the
  resilient-offline-fallback rounds):
  - **Outage → cached playback without hang**: wifi+data off → skip
    converged via the probe to the fallback; the finished head yielded
    the floor and the offline head (Völuspá) played **from file**
    ("load c12a0def from cache", position advancing) with the status
    "Offline — playing from cache." + the Offline indicator.
  - **Pending mirror**: the failed skip kept exactly one record; an
    offline like showed "Liked. Queued for sync." and mirrored —
    2 pending events verified in the prefs store.
  - **Recovery → deferred re-sync**: network back on → the 30s
    recovery probe exited offline ("Server recovered — resuming the
    server queue after this track.") while the detour track kept
    playing; the flush sent both events (server processed them: the
    skip evicted the old head, the like applied — server head moved
    to c12a0def).
  - **Boundary**: skipping during the deferral posted no feedback for
    the detour track (pending stayed empty) and refreshed the queue
    panel. Edge recorded: the flushed skip had promoted the detour
    track itself to server head (it was the first upcoming), so
    "resuming the server queue" landed on the same track — ts-identical
    semantics; the boundary mechanics (no detour feedback, flag
    cleared, panel refresh) were still witnessed.
  - **Toggle-off → honest halt**: fallback off + outage → "Queue
    unavailable: cannot reach …" status, no offline mode, playback
    continued on the same track, the skip stayed mirrored, and
    prefetch kept scheduling (cache/prefetch/pin unaffected). Toggle
    restored to on; clean relaunch played the cached server head.

Drill findings (recorded, not blocking):

- Prefetch downloads timed out once each during the network
  re-establishment window (12s request timeout while the VPN
  reconnected) — best-effort skip by design; the probe and ping were
  clean (28ms) in the same window.
- The recovery probe detected recovery within one 30s cycle after the
  network returned; no connectivity-event hook is needed for the gate
  (the bounded poll covers server-side and device-side recovery).

## 6.1 — Full device pass + closeout (2027-01-02)

Device note: the task names the Android 11 test device (moto g(9)
plus); the user elected to run the consolidated pass on dev2 (A142,
Android 17) for practicality — the moto pass can follow. The app code,
server and drill legs are identical; the moto-specific platform
limitation (2.3) does not affect any 6.1 leg (playback needs no
assertion).

Pass legs (A142 against the VPS, one continuous session):

- **Auth**: session live — the app launched authenticated (endpoint +
  user line, API accepted the session cookie, playback followed). The
  full logout/re-enroll ceremony was drilled in 2.x.
- **Playback**: transport round-trip via media keys (PAUSED →
  PLAYING); cache-first heads played from file throughout. Bonus
  evidence the pass caught organically: two large prefetch downloads
  (93.3 + 111.8 MB) grew the cache past the 250 MB cap → write-path
  eviction fired exactly per policy: the five oldest unpinned
  non-upcoming records went first (including the now-playing track's
  record — it was the queue head, outside the upcoming window), then
  the upcoming window's tail (the just-downloaded track), stopping as
  soon as under cap (152.0 MB; records/blobs consistent 5/5), the
  pinned track kept. This complements the 4.1 planted-pressure drill
  with organic growth under real prefetch traffic.
- **Outage**: wifi+data off → skip converged via the probe to the
  fallback; the finished head yielded and the **pinned track took the
  floor first in selection order** (The Uncanny Valley from file)
  with "Offline — playing from cache." + the Offline indicator.
- **Recovery**: the 30s probe exited offline within one cycle after
  the network returned ("Server recovered — resuming the server
  queue after this track."); the pending flush sent the mirrored
  skip and the **server processed the late skip** (head moved —
  UUID-dedupe idempotent replay).
- **Boundary**: skipping during the deferral posted no feedback for
  the detour track (pending stayed empty) and resumed the server
  queue onto the next head (from cache). Witnessed twice in the pass
  (the second recovery's flushed skip moved the head, so the boundary
  landed on a different track than the 5.1 drill's edge).
- **Toggle-off**: fallback off + outage → honest halt ("Queue
  unavailable: cannot reach …"), no offline mode, playback continued
  on the same track, the skip stayed mirrored for the next sync
  cycle, cache/prefetch/pin unaffected. Toggle restored to on.

Closeout checks:

- `flutter analyze`: no issues; `flutter test`: **108/108**.
- Server confirmed unchanged: every file touched since the last push
  (`33e9b09`) is under `app/` or `openspec/` — no server, ts/ (PWA)
  or deploy changes; no new endpoints (the native app uses the
  existing contract: queue/advance/feedback/stream/catalog/healthz +
  the webauthn native-origin config from the server-side change).
- PWA regression smoke: index 200, unauthenticated queue → 401,
  healthz ok, container healthy (3h uptime).

Pass findings (recorded, not blocking):

- The cache sheet's switch position shifts with the sheet content
  (warning rows above it) — UI drills must re-derive bounds every
  time (one missed tap mid-pass; recovered and re-run).
- A late-flushed skip can promote the track the detour is already
  playing (5.1 drill) or move the head past it (this pass) — both
  are reference-identical semantics; the boundary mechanics hold
  either way.
- Organic cap enforcement under real prefetch growth behaves exactly
  per the ported policy (see the playback leg above).
