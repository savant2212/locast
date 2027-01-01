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