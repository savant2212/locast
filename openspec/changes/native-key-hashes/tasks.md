# Tasks

## 1. Implementation

- [x] 1.1 `webauthn.native_key_hashes` config (serde default) + `facet_origin_for_key_hash` expansion (colon-hex/bare hex, case-insensitive; 32-byte SHA-256 strict; startup error quoting the offender) appended to the allowed-origin list alongside `native_origins`. Gate: `cargo test` green incl. expansion-equivalence unit test and hash-spelled e2e acceptance.
- [x] 1.2 Docs: example config + README signing-key section note the hash-first spelling and mixing. Gate: docs render; no stale spellings.