# Proposal

## Why

The PWA cannot be a first-class Android citizen: proper **Android Auto** integration (head-unit transport controls + rich metadata), reliable **background playback** (foreground media service, audio focus), and native **passkey** ceremonies all require a native app. Android Auto support is mandatory for the next client, and the device-availability reality (an Android 11 GMS-enabled test device) makes Android the first native target — iOS explicitly out of scope. The just-generalized client baseline (`offline-playback`, `audio-delivery`, `user-auth`, …) defines the semantics any client must satisfy identically; this change adds the platform implementation and the Android-specific requirements.

## What Changes

- **New Flutter app** (proposed layout: `app/` in this repo — version-locked with the server contract), Android-only for now.
- **New capability `android-app`** with six requirements: passkey authentication (platform Credential Manager via a provider interface — GMS adapter first, portability to GMS-less preserved), playback with Android Auto + media-controls integration, background playback continuity, native track cache (baseline cache semantics on platform storage), resilient cache fallback (baseline fallback semantics incl. the debug toggle), and server-endpoint configuration (self-hosted instances).
- **Platform decisions**: minSdk 30 (Android 11 — the available test device, GMS-enabled) with latest targetSdk; `audio_service` + `just_audio` (media3) for the foreground media service / MediaSession; a Kotlin auth channel exposing a passkey-provider interface (GMS Credential Manager backport as adapter #1 — the only GMS touchpoint; everything else GMS-free); GitHub-release sideloading.
- **No server changes assumed** — the native client consumes the existing contract (queue/feedback/stream/auth endpoints, session cookie). Device drills may surface contract gaps; any server work found becomes a separate change.
- **Out of scope (phase-2 candidates)**: ListenBrainz import, catalog browse/search, head-unit queue browsing, iOS, Play Store distribution + Auto review, widgets/tiles. GMS-less devices are out of scope for now; the architecture must not preclude them.

## Capabilities

### New Capabilities

- `android-app`: the Android client's platform requirements — passkey auth (native ceremony mechanics), Android Auto + media-control integration, background playback, native cache, resilient fallback + toggle, server-endpoint configuration.

### Modified Capabilities

(none — the native client satisfies the generalized baseline as-is; `offline-playback`/`audio-delivery`/`user-auth` semantics are unchanged and referenced, not restated)

## Impact

- New code: Flutter app under `app/` (Kotlin auth channel included); CI build/release workflow for sideloaded APKs.
- No changes to the Rust server, the PWA, or the deployment; no new endpoints.
- Verification: device drills on the Android 11 test device (auth, playback + Auto, outage fallback + recovery, toggle-off halt) recorded in the change's verification notes; Flutter analyze/test as the static gate.
- Recorded threads unaffected (PWA follow-ups, the 504 investigation).