# Verification Notes — native-key-hashes

## 1.1 — Hash-spelled native origins (2027-01-02)

- `facet_origin_for_key_hash`: colon-hex or bare hex (case-insensitive) →
  `android:apk-key-hash:<base64url-nopad>`; unit test asserts equality
  with the hand-encoded facet string for the build-Mac debug key and
  fail-fast on wrong length / invalid charset.
- E2E `native_key_hash_list_configures_facet_acceptance`: a context
  configured via `native_key_hashes` accepts a facet-origin registration
  and ends in a session (same ceremony path as the
  `native-passkey-origins` e2e).
- Gate: `cargo test` **232 passed, 0 failed**.

## 1.2 — Docs (2027-01-02)

- `locast.server.example.toml`: commented `native_key_hashes` example
  beside `native_origins`.
- README signing-key section: hash-first spelling, mixing allowed,
  one-paste-per-trust-point note.