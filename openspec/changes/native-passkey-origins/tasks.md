# Tasks

## 1. Implementation

- [x] 1.1 Server: `webauthn.native_origins` config (serde default) + webauthn-rs `append_allowed_origin` wiring; e2e test (facet-origin registration rejected without config, session established with it); origin-parameterized test fixtures. Gate: `cargo test` green.
- [x] 1.2 App: enrollment telemetry logs the provider-stamped `clientDataJSON.origin` before verify. Gate: `flutter analyze` clean; dart tests green.

## 2. Deploy + drill

- [ ] 2.1 Ship the binary first (CI image → VPS pull + container recreate — `deny_unknown_fields` ordering), then add `native_origins` to the VPS config (the app's facet hash) and restart the container. Gate: config loads; service healthy.
- [ ] 2.2 Re-drill enrollment on the test device with a fresh token: ceremony → verify → session; logcat shows the stamped facet origin matching the configured value. Completes android-app task 2.2's device drill together with enrollment-qr task 3.1.