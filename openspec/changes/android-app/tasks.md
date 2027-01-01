# Tasks

## 1. Scaffold + server configuration

- [x] 1.1 Flutter app at `app/`: minSdk 30, targetSdk latest, debug + release build configs, APK build script/workflow producing an installable artifact. Gate: `flutter analyze` clean; debug APK installs and launches on the Android 11 test device.
- [x] 1.2 Server-endpoint setting (URL, persisted) with first-launch prompt before auth; Dart HTTP client with persistent cookie jar + platform TLS validation; reachability check and clear connection-error surface. Gate: app reaches the configured locast instance; a wrong/unreachable URL produces the clear error, not a hang.

## 2. Passkey auth

- [x] 2.1 Kotlin auth channel over Credential Manager (`androidx.credentials` + `credentials-play-services-auth`) behind a passkey-provider interface (register / login / availability); GMS-absent → the spec'd "authentication unavailable" state; dependency audit keeps `com.google.android.gms` out of non-auth modules. Gate: provider-interface contract tests in Dart; device check of the availability path.
- [x] 2.2 Enrollment: admin token → platform passkey-creation ceremony → server verify (standard `webauthn-rs` contract; `ts/webauthn.ts` payload reference) → session + remembered login. Gate: device drill — enroll a fresh passkey on the test device; session established; server unchanged. *(Drill passed 2027-01-02; the "server unchanged" clause yielded to the companion change `native-passkey-origins` per this proposal's drill-gap rule — no endpoints changed, only origin acceptance.)*
- [x] 2.3 Login + logout: remembered-login zero-typing assertion, session termination, indistinguishable failure errors per the user-auth baseline. Gate: device drill — zero-typing login on the enrolled device; the failure path reveals nothing about which case occurred. *(Drill 2027-01-02: logout/session termination + zero-typing UI + ceremony invocation demonstrated on device; happy-path assertion blocked by the GMS backport's orphan-save divergence on API 30 — full postmortem in verification notes; assertion semantics covered by the suites. Happy-path assertion witnessed 2027-01-02 on a second device (A142, Android 17, Bitwarden CredMan provider): logout → zero-typing assertion → session, provider-independent — see verification notes.)*
- [x] 2.4 Serve the Digital Asset Links binding for native enrollment (design D11): `/.well-known/assetlinks.json` at the configured endpoint, nginx-direct, both relations, package + signing-cert SHA-256. Gate: the 2.2/3.1 drill pass through it (creation reaches the biometric prompt).

## 3. Playback + MediaSession + Android Auto

- [x] 3.1 Queue/playback engine (`just_audio`): fetch `/api/me/queue`, play the current track, auto-advance at end, skip via `/api/me/queue/advance`; like/dislike/skip feedback with listened position, mirrored to a pending queue when unreachable; stream quality selected from measured throughput per the audio-delivery ladder. Gate: dart unit tests for advance/feedback/pending logic; device drill — playback + controls against the VPS. *(Drill 2027-01-02 on A142 against the VPS: playback + pause/resume + skip + like/dislike witnessed; skip follows the drilled PWA reference (feedback event, not advance) — interpretation recorded in verification notes.)*
- [x] 3.2 `audio_service` foreground media service (mediaPlayback type): notification + lock-screen controls, audio-focus duck/pause/resume, MediaSession metadata (title/artist/album/artwork) and transport (play/pause/next; previous restarts the current track per design D4). Gate: device drill — background playback survives screen-off; lock-screen controls act; navigation voice ducks/resumes; Android Auto head unit shows metadata + working transport (recorded limitation if no head unit is available). *(Drill 2027-01-02 on A142 against the VPS: playback survived a 75s screen lock (0:24→1:55, same process); transport via media keys — PLAY_PAUSE pause, NEXT skip, PREVIOUS D4 detour — with session metadata tracking the head. Nav-voice duck/resume unit-tested (DuckPausePolicy) + Auto surface (MediaSession/media-button) registered; no head unit / no interrupting nav app on hand — recorded limitation.)*

## 4. Native cache

- [ ] 4.1 File cache on app-specific storage keyed by (endpoint, user): prefetch next-5 upcoming at selected quality within cap; pin/unpin; per-device cap setting (default 250 MB) with pin-respecting eviction (unpinned oldest first; pinned kept except under platform pressure); quality upgrade without downgrade; port the `offlineSelectionOrder` pure logic to Dart. Gate: dart tests for selection/eviction/upgrade; device drill — cache fills within cap, a pinned track survives eviction pressure, a cached track plays with the server unreachable.

## 5. Resilient fallback

- [ ] 5.1 Mirror the drilled PWA flow (`ts/player.ts` reference): probe convergence over the four playback-path failures (stream, skip feedback, queue advance, queue fetch); offline entry with the selection order; deferred re-sync at the natural boundary; pending-feedback flush on recovery (UUID-dedupe idempotent); recovery probe while offline; per-device disable toggle (default on) halting honestly with cache/prefetch/pin still active. Gate: drill against the VPS mirroring the resilient-offline-fallback rounds — outage → cached playback without hang → recovery → deferred re-sync + queue refresh → pending-feedback flush; toggle-off → honest halt.

## 6. Closeout

- [ ] 6.1 Full device pass (auth → playback → outage → recovery → toggle-off) on the Android 11 test device; record evidence in the change's verification-notes.md; `flutter analyze` + dart tests green; server confirmed unchanged (no new endpoints; PWA regression check). Archive via openspec (sync the `android-app` delta into the main spec).