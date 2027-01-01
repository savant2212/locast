# Design

## Context

The native Android client is mandatory for Android Auto, reliable background playback, and native passkey ceremonies — the PWA cannot be a first-class Android citizen. The client baseline was just generalized (`generalize-client-semantics`): playback, server-interaction, and auth semantics are implementation-neutral, so the app implements them rather than re-defining them. Decisions locked with the user: Android first (iOS out), **Android Auto mandatory**, scope **B** (core radio + full offline semantics; import deferred), **minSdk 30** (Android 11 — the available GMS-enabled test device is the baseline), GMS-less devices out of scope for now but **not precluded** by the architecture.

## Goals / Non-Goals

**Goals:**

- A sideloaded Android app satisfying the neutral baseline + the `android-app` platform requirements.
- The drilled PWA behaviors (probe fallback, deferred re-sync, toggle, pending sync) mirrored natively with identical semantics.
- Auth isolated behind a provider interface so the GMS dependency stays swappable.

**Non-Goals:**

- Server changes (none assumed; drill-found gaps become separate changes).
- ListenBrainz import, catalog browse/search, head-unit queue browsing, widgets (phase-2 candidates).
- iOS, Play Store distribution + Auto review.
- GMS-less support in v1 (only the portability guarantee).

## Decisions

1. **minSdk 30 (Android 11), targetSdk latest.** The baseline test device is Android 11 (GMS-enabled); Android 11 is exactly the current Android Auto floor — Google's requirements list Android 11 for both wired and wireless projection (the wired minimum was raised from 9 in Nov 2026) — and Credential Manager passkeys work from API 28 via the Play-services backport, so API 30 clears auth with margin and sits at the Auto floor (supported, zero headroom if Google raises it again). No functional branching expected in this stack between 30 and current (version-specific bits — foreground-service-type enforcement, Credential Manager backport vs platform — are absorbed by dependencies). targetSdk latest keeps newer-device behavior current; sideloading makes Play target-API policy moot.
2. **Audio stack: `audio_service` + `just_audio` (media3).** The established Flutter route for foreground media service + MediaSession + notification controls; Android Auto discovers the MediaSession (head-unit transport + metadata). Alternatives: bare platform channels to ExoPlayer (more control, materially more work), `just_audio` alone (no Auto-grade session/notification management). Pinned versions; fallback route = bare media3 channel if plugin maturity bites.
3. **Auth: Kotlin channel + passkey-provider interface.** The channel exposes ceremony operations (register, login, credential management) to Dart; the GMS Credential Manager backport (`androidx.credentials`) is **adapter #1**. The server contract is standard WebAuthn (`webauthn-rs`: options → ceremony → verify); `ts/webauthn.ts` is the payload reference. GMS stays module-isolated: a dependency audit keeps `com.google.android.gms` out of everything but the auth adapter. Future adapters (no app-code change): platform-native Credential Manager (API 34+, local passkeys without GMS), FIDO2 transport (USB/BT security keys). A GMS-less device gets the spec'd "authentication unavailable" state, not a crash.
4. **Transport: `previous` restarts the current track.** The route audit shows no user history endpoint (`/api/me/queue` is upcoming-only), so the head unit's previous control cannot replay a past track server-side; restarting the current track is server-free, predictable, and the common radio-app convention. Revisit if history playback is ever added.

5. **Cache: native files, baseline semantics, endpoint-scoped keys.** App-specific file storage; the pure selection logic (`offlineSelectionOrder`) ports 1:1 to Dart; cache/mirror/flag state keyed by **(server endpoint, user)** — the PWA's same-origin assumption does not exist natively, and multi-instance safety is cheap now, expensive later. Cap default 250 MB per baseline; platform storage limits are the advisory outer bound.
6. **Fallback: mirror the drilled PWA flow.** Probe convergence over the four playback-path failures, `advance` semantics at fallback entry, deferred re-sync at the natural boundary, pending-feedback mirror + flush on recovery, per-device toggle (default on) gating every entry trigger — semantics frozen by `generalize-client-semantics`; `ts/player.ts` is the implementation reference.
7. **HTTP/session.** Dart HTTP client with a persistent cookie jar (the server's session cookie); server URL in app settings; all API/stream traffic to the configured endpoint; platform TLS validation. Cleartext: self-hosted endpoints are frequently plain http on a LAN and the user chooses their own endpoint, so the manifest allows cleartext (`usesCleartextTraffic`); https endpoints keep full certificate validation.
8. **Project layout: `app/` in this repo.** Version-locked with the server contract (one repo, one review surface); the Rust server and the PWA stay untouched.
9. **Distribution: GitHub releases, sideloaded APK.** Android Auto discovers sideloaded media apps over USB/wireless projection — no store review needed for v1. A release workflow (or local builds initially) produces the APK; serving the APK from the locast server itself is a later option.
10. **Verification: device drills on the Android 11 test device.** Auth (enrollment + remembered login + failure indistinguishability), playback + lock-screen/Auto controls (head unit when available; the desktop head unit/emulator otherwise — a recorded limitation), outage drill (fallback → deferred re-sync → recovery flush) against the VPS, toggle-off halt. Static gate: `flutter analyze` + dart tests for the ported pure logic (selection order, pending queue).
11. **Digital Asset Links binding for native enrollment (drill finding, 2027-01-01).** GMS's `ValidateRpIdOperation` validates the RP ID for native callers via Digital Asset Links: `https://<rpId>/.well-known/assetlinks.json` must list the app package + signing-cert SHA-256, or creation fails with `[50152] RP ID cannot be validated` before any biometric prompt. The binding is served nginx-direct (house pattern for `/.well-known` content, never proxied) with both relations (`get_login_creds` + `handle_all_urls` — creation requires the latter). The fingerprint covers the debug keystore (the release build type is debug-signed until a real release key exists — design D9's sideload path); a signing-key change means re-serving the file. Google caches DAL responses up to an hour, so a stale negative can outlive the fix briefly. The server's options JSON itself is unaffected (`rp.id` from `webauthn.rp_id`); the app's rpId injection stays.
12. **Native facet origins → companion change `native-passkey-origins` (drill finding, 2027-01-01).** After the DAL fix, the device ceremony completes but server verification rejects it: Credential Manager stamps `clientDataJSON.origin` as `android:apk-key-hash:<hash>` — never a web origin — and webauthn-rs's origin check accepts only configured https origins. This proposal anticipated exactly such a gap ("any server work found becomes a separate change"), so the fix lives in `native-passkey-origins`: config-driven acceptance of the app's own facet origin (W3C WebAuthn L3 §13.4.9 companion-native pattern; same trust statement as the DAL file). Code comments referencing "design D12" point here.

## Risks / Trade-offs

- **Credential Manager backport is the secondary passkey path** (GMS) — mitigated by the provider interface; proven in the auth drill on the test device.
- **Auto behavior varies by head unit** — drill on the user's head unit when available; emulator/desktop-head-unit coverage is partial (recorded limitation).
- **Plugin maturity** (`audio_service`/`just_audio`) — pinned versions; the bare-media3 fallback route exists but is materially more work.
- **Contract gaps found during drills** (e.g., session-cookie nuances in a native client) — would become separate server changes, not silent app-side workarounds.
- **Aged test device** may confound performance observations in drills — noted per drill round.
- **Endpoint-scoped cache** adds a keying dimension the PWA never had — small now, but every cache read/write must carry it.