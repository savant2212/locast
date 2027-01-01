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
## 2.1/2.2 — Deploy + re-drill (2027-01-02, passed)

- Deploy in ordering: CI image published for c6e1e1a1…; VPS container
  recreated on it (revision label == HEAD), config backup taken, then
  `native_origins` added to the [webauthn] section before first start;
  service healthy, healthz 200 local + external. Rollback containers
  kept (locast-qr, locast-old).
- Re-drill logcat chain (test device, fresh token):
  `passkey provider available: true` → `enroll: requesting
  registration options` → **`enroll: clientDataJSON origin:
  android:apk-key-hash:xDBtgkbZNoRja6W0HAEXfZ3x4AKEo-gssOXY7zaupb8`**
  (byte-identical to the configured facet — the telemetry's purpose) →
  `enroll: ceremony completed, verifying` → `enroll: session
  established for admin` → probe HTTP 200.
- Server: `passkey enrolled; session established
  user_id="1ac354f4-8932-4b1f-b162-82903cacd315"` — no origin
  rejection this time.
- Device screen: signed-in home shows the endpoint
  (https://locast.savant.so), "Signed in as admin", "reachable".
