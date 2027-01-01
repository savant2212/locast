# Design

## Context

Enrollment tokens travel as URLs (`{origin}/enroll?token=…`). The admin mints them in a server-local CLI that already prints terminal QR codes for TOTP otpauth URIs (`qrcode::QrCode::new(...).to_debug_str('█', ' ')`, bootstrap setup) — the `qrcode` crate is already a dependency. The Android app (in-flight `android-app` change) currently takes the token by typing; scanning closes the friction and makes the 2.2 drill a point-the-phone-at-the-terminal exercise.

## Goals / Non-Goals

**Goals:**

- One QR affordance per mint point: URL text + terminal QR of the same URL.
- App scan path: parse → host check → fill → explicit ceremony.
- Reuse existing patterns (qrcode crate rendering; the app's typed-error surfaces).

**Non-Goals:**

- No server contract change (the QR transports the existing enrollment URL).
- No PWA change (browser camera scan + JS QR decode stays out; manual entry remains).
- No QR on the admin web views (the web admin surface is intentionally limited).

## Decisions

1. **QR payload = the full enrollment URL**, not the bare token: self-describing (a browser can open it), host-visible (the app's mismatch check needs it), and identical to what the CLI already prints as text.
2. **Host mismatch is a hard error**, not a warning: a token minted by another instance will not verify here; failing at scan time is clearer and never spends the single-use token against the wrong server.
3. **Scan fills, ceremony stays explicit**: the scanner populates the token field and stops; creating the passkey remains a deliberate tap (the Credential Manager sheet is a user-activation moment).
4. **Read side: `mobile_scanner` + `permission_handler`.** Established Flutter camera/scan route; ML Kit barcode decoding is bundled in the APK (no runtime Google Play services dependency, keeping the GMS-portability constraint of design D3). CAMERA is requested at runtime (minSdk 30); denial → clear state, manual entry remains (spec scenario).
5. **Print side: one helper, three call points.** Bootstrap setup, `user create`, and `token issue` all print the URL today; a single `print_enrollment_qr(&url)` helper keeps the rendering identical (and pipeable to a paper printer via stdout).
6. **Parse logic is pure Dart** (`parseEnrollmentQr(raw, rpId)` → token / typed rejection) so the security-relevant checks (scheme, `/enroll` path, `token` param, host match) are unit-tested without a camera.
7. **Admin-web minting (owner extension)**: trust level identical to the CLI — the endpoint sits behind the same `AdminUser` extractor (three-factor admin session). The QR is rendered server-side as SVG from the qrcode module matrix (dependency-free; the browser displays and rasterizes it); copy-image uses the clipboard PNG path with a copy-URL fallback. Account create/disable remain CLI-only, so the admin requirement's CLI-only sentence narrows to account management, not token issuance.

## Risks / Trade-offs

- **Terminal QR legibility** depends on terminal font/width; the block-style rendering is the same one the TOTP flow already uses in production — accepted, and the URL text remains alongside.
- **Single-use token + scan mistakes**: a mis-scan spends nothing (host check + fill only; the ceremony is the spending moment), so retry is safe.
- **Two new plugins** in the app (size/ML Kit bundle weight) — accepted for the drill friction removed; both GMS-free.
- **Archive ordering**: the `android-app` ADDED requirement archives after the in-flight `android-app` change (different requirement name, no collision).