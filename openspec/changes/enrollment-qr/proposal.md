# Proposal

## Why

Enrollment tokens reach users as URLs the admin pastes or types; the Android app's first drill exposed the friction (a long single-use token typed into a phone field). The codebase already renders terminal QR codes for TOTP otpauth URIs (`qrcode::QrCode::to_debug_str`, bootstrap admin setup) — the same affordance for the enrollment URL closes the loop: the admin's terminal shows a scannable code, the phone scans it, and the token lands in the app without typing.

## What Changes

- **Server CLI (print side)**: every enrollment-URL mint point (`locast user create`, `locast token issue`, bootstrap admin setup) prints the URL together with a terminal QR code encoding the same URL, reusing the existing `qrcode` rendering pattern.
- **Admin web (mint side, owner-requested extension)**: the authenticated admin view gains enrollment-token issuance — a form page (`/admin/enrollment`) plus an `AdminUser`-guarded JSON endpoint — presenting the issued token's QR as a **copyable image** (server-rendered SVG from the qrcode module matrix, no new dependencies; copy-image rasterizes to PNG for the clipboard, with copy-URL as fallback). Account create/disable stay CLI-only.
- **Android app (read side)**: new `enrollment-qr` requirement — the auth screen offers camera scan of the QR (`mobile_scanner` + runtime CAMERA permission), parses the enrollment URL, checks the URL host against the configured server endpoint, and fills the token field; the creation ceremony remains an explicit tap. Camera denied/absent → clear state, manual entry remains.
- **No server contract change**: the QR transports the same enrollment URL the `/enroll` page and the native ceremony already consume. PWA unchanged (manual entry stays).

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

- `user-auth`: the administrator-enrollment requirement gains the QR-print obligation + scenario.
- `android-app`: ADDED requirement "Android client enrolls by scanning the enrollment QR code" (a new requirement name, so it does not collide with the in-draft `android-app` change's requirements; archives after it).

## Impact

- Rust CLI output only (no behavior change beyond the extra printed QR); `cargo test` stays the gate.
- Flutter app: two plugin deps (`mobile_scanner`, `permission_handler`), a scanner screen, pure URL-parse logic with tests; CAMERA permission declared.
- Drill synergy: completes the pending `android-app` task-2.2 device drill through the scan path instead of typing.