# Design

## Context

`webauthn.native_origins` (change `native-passkey-origins`) accepts facet
origin strings with exact-match semantics. The facet string embeds a
base64url-encoded SHA-256 of the APK signing certificate; operators hold
the colon-hex form (keytool output, assetlinks.json), so configuring a
key required a manual encoding step and several trusted keys meant
several manual encodings.

## Goals / Non-Goals

**Goals:**

- Configure several trusted signing keys as pasted hashes, no encoding.
- Fail-fast on malformed entries (never a silent trust line).

**Non-Goals:**

- No wildcard / "trust any apk-key-hash" (rejected with reasons in the
  README signing-key section and android-app design D12's lineage).
- No change to accepted-origin semantics or web origin validation.

## Decisions

1. **Expansion at config-build time**: `facet_origin_for_key_hash` turns
   colon-hex or bare hex (case-insensitive) into
   `android:apk-key-hash:<base64url-nopad>`; a non-32-byte SHA-256 or
   invalid charset is a startup error with the offending value quoted.
2. **Both spellings merge**: `native_origins` and `native_key_hashes`
   append to the same allowed-origin list; mixing is allowed, order
   irrelevant (exact-match acceptance).
3. **Hash form matches the other trust point**: the accepted spelling is
   exactly what `assetlinks.json`'s `sha256_cert_fingerprints` stores, so
   one key = one paste into each place, no translation.

## Risks / Trade-offs

- A hash pasted into the wrong list (facet string into the hash list) is
  a startup error, not a silent no-op — acceptable, self-revealing.
- Case-insensitive hex parsing is lenient by design; charset/length
  strictness is the security-relevant half and stays strict.