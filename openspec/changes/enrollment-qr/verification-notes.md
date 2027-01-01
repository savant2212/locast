# Verification Notes — enrollment-qr

## 1.1 — CLI terminal QR at every mint point (2027-01-01)

- `print_enrollment_qr` helper (qrcode crate, the same block rendering
  the bootstrap TOTP otpauth QR already uses) called from all three
  enrollment-URL mint points: bootstrap admin setup, `user create`,
  `token issue`.
- Gates: `cargo test` **228 passed, 0 failed**; throwaway-config run
  (`LOCAST_CONFIG` temp toml + temp sqlite, `user create qrtest`):
  prints `created …`, the enrollment URL, and a 37-row terminal QR of
  that URL beneath it.

## 2.1 — Android scan path (2027-01-01)

- `parseEnrollmentQr` (pure): scheme + `/enroll` path + `token` param +
  host match vs the configured endpoint; rejections typed
  (notEnrollmentUrl / hostMismatch / missingToken) — a QR minted by
  another server never spends its token here (design D2).
- `ScanScreen`: mobile_scanner 7.5.1 first-detection pop; runtime
  CAMERA request via permission_handler; denial → explanation screen,
  manual entry untouched (spec scenario).
- Auth screen: "Scan QR instead" → fill token field + status; ceremony
  stays an explicit tap (design D3). Manifest: CAMERA permission.
- compileSdk/targetSdk bumped 36 → 37: permission_handler_android
  requires API 37 (design D1's "targetSdk latest" already anticipated
  movement; minSdk stays 30). SDK platform 37 + build-tools 37.0.0
  installed.
- Gates: `flutter analyze` clean; `flutter test` **22/22**; debug APK
  builds + installs on the test device.

## 1.2 — Admin-web issuance with copyable QR image (2027-01-01)

- `GET /admin/enrollment` (AdminUser-guarded page) + `POST
  /api/admin/enrollment/issue` (AdminUser-guarded JSON): returns
  `{login, url, svg}`; unknown login → 404; no session → 401 (the
  AdminUser extractor's uniform rejection).
- `qr_svg`: dependency-free SVG from the qrcode module matrix
  (`qr[(x, y)]`, 4-module quiet zone, crispEdges) — same crate/render
  path as the verified CLI terminal QR; the browser displays it and
  rasterizes to PNG for the clipboard (copy-image), copy-URL fallback.
- Nav link added to all four admin templates.
- Gate: `cargo test` **229 passed, 0 failed** incl.
  `admin_web_issues_enrollment_token_with_qr_image` (three-factor admin
  login fixture → unauthenticated 401, authenticated issuance 200 with
  `/enroll?token=` url + `<svg` payload, unknown login 404, page
  renders).
## 2.1 addendum — scanner permission ordering (drill finding, 2027-01-01)

- Drill feedback: the first scan entry opened the camera while the
  runtime permission dialog was up; the grant never restarted it, so
  the user had to re-enter the screen. `ScanScreen` now gates on an
  explicit camera state (requesting → ready/denied): the `MobileScanner`
  builds only after the grant; denial keeps the explanation + manual
  entry. No re-entry needed.

## 3.1 — VPS drill (2027-01-02, passed)

- Token issued on the VPS for an existing login; the terminal QR was
  scanned with the test phone through the app's scan path — this drill
  is also where the scanner permission-ordering bug surfaced (user had
  to re-enter scan mode; fixed in the 2.1 addendum, re-exercised
  cleanly afterwards).
- Ceremony completed and the session was established (full chain and
  server-side evidence in native-passkey-origins' verification notes —
  the same drill also closed android-app task 2.2's device drill).
