# Proposal

## Why

`native-passkey-origins` made companion-native passkey ceremonies work by
listing facet origins in `webauthn.native_origins`, but the spelling forces
the operator to base64url-encode a signing certificate hash by hand before
it can be configured. Operators naturally have the colon-hex SHA-256 in
hand instead (keytool prints it; `assetlinks.json` stores it), and several
trusted keys are expected over the app's lifetime (debug → release, any
alternate channel deliberately trusted).

## What Changes

- **Config**: `webauthn.native_key_hashes` (default empty) — a list of
  APK signing certificate SHA-256 hashes (colon-hex or bare hex). Each
  expands server-side to its `android:apk-key-hash:<base64url>` facet
  origin and joins the allowed-origin list; the existing
  `native_origins` spelling stays and may be mixed. Fail-fast on any hash
  that is not a 32-byte SHA-256 (a mistyped entry must never silently
  configure a trust line that never matches).
- **No behavior-contract change**: the set of accepted origins is
  identical in semantics — same exact-match facet acceptance, same web
  origin validation — so no spec delta (`skip_specs: true`).
- Docs: example config + README table note the hash-first spelling.

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

(none — operator config ergonomics over the accepted-origin behavior
`native-passkey-origins` already specified)

## Impact

- `src/config.rs` (one defaulted field), `src/webauthn.rs` (expansion
  helper + builder loop + tests), docs.
- VPS config may migrate to the hash spelling at leisure; both work.