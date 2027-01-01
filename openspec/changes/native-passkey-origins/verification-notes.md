# Verification Notes — native-passkey-origins

## 1.1 — Server facet-origin acceptance (2027-01-01)

- `webauthn.native_origins` (config.rs, serde default — old configs load)
  parsed as URLs and appended via `append_allowed_origin`, the
  webauthn-rs 0.6 documented mechanism for native app-specific origins.
- E2E test `native_facet_origin_accepted_when_configured`: the same
  facet-origin registration credential is rejected (400, "registration
  failed" — the exact drill failure) without the config, and completes
  with a session cookie when the facet is configured.
- Gate: `cargo test` **230 passed, 0 failed**.

## 1.2 — App origin telemetry (2027-01-01)

- `auth_service.dart` decodes the provider-stamped
  `clientDataJSON.origin` (base64url → JSON) and debugPrints it before
  verify; a facet mismatch is now diagnosable from logcat without a
  server redeploy.
- Gates: `flutter analyze` clean; `flutter test` **22/22**.

## Drill evidence (pending 2.2)

- First drill attempt (2027-01-01, android-app 2.2): device ceremony
  completed (`RegistrationChimeraActivity finished successfully`) but
  the server rejected verification — `registration verification failed
  error=The clients relying party origin does not match our servers
  information` (docker logs). This change's fix targets exactly that.
- Expected re-drill evidence: logcat `enroll: clientDataJSON origin:
  android:apk-key-hash:…` matching the configured facet, then
  `enroll: session established for …`.