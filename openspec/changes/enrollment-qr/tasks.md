# Tasks

## 1. Print side (server CLI)

- [x] 1.1 `print_enrollment_qr` helper (qrcode terminal rendering, same style as the TOTP QR) called at every enrollment-URL mint point: bootstrap admin setup, `user create`, `token issue`. Gate: `cargo test` green; terminal output shows the QR under the URL.

## 2. Read side (Android app)

- [ ] 2.1 Pure parse logic `parseEnrollmentQr(raw, rpId)` (scheme, `/enroll` path, `token` param, host match) with dart tests; `mobile_scanner` + `permission_handler` deps; scanner screen with runtime CAMERA permission; auth-screen "Scan QR" wiring (fill token, explicit ceremony; mismatch/denial states per spec). Gate: `flutter analyze` clean; dart tests green; debug APK builds and installs.

## 3. Drill

- [ ] 3.1 Issue a token on the VPS (`locast token issue <existing login>`), scan its terminal QR with the test phone, complete the ceremony; session established; record evidence in the change's verification notes (this also completes the `android-app` task-2.2 device drill through the scan path).