# Verification Notes — generalize-client-semantics

## 1.1–1.3 — Deltas + neutrality audit (complete)

Deltas authored as the specs artifact and verified against the design
vocabulary:

- **Neutrality grep** over `changes/generalize-client-semantics/specs/`:
  flavor terms (PWA, IndexedDB, browser, blob, service worker) appear
  ONLY in REMOVED-section old-name citations (offline-playback ×3,
  listen-history-import ×1) — intentional rename references. Zero
  occurrences in generalized requirement/scenario text.
- **Diff review** (semantic preservation): every change is actor or
  mechanism wording — "PWA" → "the client", "browser" → "platform",
  "blob" → "cached track/copy", "storage quota" → "platform storage
  limits". All SHALL obligations, WHEN/THEN conditions, numbers
  (next-5 prefetch, 250 MB default cap), orderings (selection order,
  eviction priority), and scope boundaries (disable-setting does not
  touch the cache) are verbatim-preserved from the drilled baseline.
- `user-auth` audited: already implementation-neutral (ceremony
  contract, remembered login, session isolation) — no delta.

## 2.1 — Sync + validation (2027-01-01)

Manual sync to the main specs (rename blocks replaced whole; purpose
lines updated — the delta format covers requirements only):

- `offline-playback`: purpose neutralized ("client playback
  experience"); 3 requirements renamed (Client plays / Client
  integrates / Client caches) + 2 same-name requirements neutralized
  (fallback, disable-setting). 15 scenarios intact.
- `audio-delivery`: purpose ("to clients"); transcode requirement
  ("client-playable encoding/form").
- `listen-history-import`: purpose (import medium dropped — the
  action is the user's); requirement renamed ("Users import their own
  ListenBrainz export") + scenario neutralized.
- `personal-sequencing`: scenario example ("the client is closed
  mid-track").

**Results:**
- `openspec validate generalize-client-semantics`: valid (only the
  advisory >500-char warning on the fallback requirement — house-style
  dense text, intentionally preserved).
- `openspec validate --specs`: **8 passed, 0 failed**.
- Post-sync grep over `openspec/specs/`: **zero** flavor terms.
- No code changed (server or PWA) — behavior unchanged by
  construction; no drills required.