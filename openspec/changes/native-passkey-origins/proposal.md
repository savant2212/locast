# Proposal

## Why

The `android-app` enrollment drill (task 2.2) surfaced a contract gap the proposal anticipated: native passkey ceremonies carry a **clientDataJSON origin that is not a web origin**. Google's Credential Manager stamps `android:apk-key-hash:<base64url(signing-cert SHA-256)>` on native callers (Google's passkey guide; W3C WebAuthn L3 §13.4.9 sanctions companion-native origin lists). The server's webauthn-rs origin check accepts only the configured https origins, so every native registration fails with `registration failed` (server log: "The clients relying party origin does not match our servers information") — after the device ceremony completes successfully. The PWA is unaffected (browsers stamp the https origin).

## What Changes

- **Server**: `webauthn.native_origins` config (default empty; `serde(default)` keeps old configs loadable) — each entry parsed as a URL and appended to webauthn-rs's allowed origins via `append_allowed_origin`, the mechanism webauthn-rs 0.6 documents for "iOS or Android native 'webauthn-like' APIs, which return different app-specific origins than a web browser would". Web origin validation is unchanged; acceptance is exact-match on the configured facet string.
- **Tests**: e2e — a facet-origin registration is rejected without the config and completes (session established) with it.
- **App telemetry**: the enrollment flow logs the provider-stamped `clientDataJSON.origin` before verify, so future provider/platform facet differences are diagnosable from logcat alone.
- **No endpoints, no PWA change, no webauthn-rs fork.**

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

- `user-auth`: ADDED requirement — the server accepts configured native app facet origins for passkey ceremonies, alongside unchanged web origin validation.

## Impact

- `src/config.rs` (one defaulted field), `src/webauthn.rs` (builder wiring + e2e test), `src/testkit.rs` (origin-parameterized fixtures), `app/lib/src/auth/auth_service.dart` (telemetry).
- Deployment: the VPS config gains `native_origins` with the app's facet hash — **after** the new binary ships (`deny_unknown_fields` means the old binary rejects the new key).
- Trust posture: accepting your own app's facet hash is the same statement as hosting its Digital Asset Links file (already required for the GMS RP-ID check, android-app design D11). GMS only stamps the facet hash for apps whose package+cert passed DAL for the rp id, so a foreign app cannot present our facet.