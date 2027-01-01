# Tasks

## 1. Probe-based fallback trigger

- [x] 1.1 Converge the online failure paths in `ts/player.ts` on the server-health probe (fetch `/api/me/queue`): audio `error` while online, skip-feedback failure (`onSkip` catch — currently halts without advancing), advance failure (`onEnded` catch), queue-fetch HTTP error (`fetchQueue` non-ok path). Probe results: 2xx → normal skip/refresh path (consume the probed queue); network error/5xx → `enterOfflineMode()`; 401 → the existing auth flow, never offline. Keep the false-positive guard: a single failing track with a healthy server stays on the server-skip path.
- [x] 1.2 Per-device "offline fallback" setting: default on, UI beside the cap input in `templates/index.html`, persistence following the `getCapMb` pattern; gates entry to offline mode on both triggers (network loss and unhealthy probe). When disabled: classic halt statuses (honest errors, no offline wording). Label/help notes the debugging purpose (fallback masking server faults). Scope: fallback only — cache, prefetch, pin, and per-track cache-first playback unaffected.

## 2. Tests

- [x] 2.1 Extend the client test scripts (`scripts/test-*.mjs` pattern — `test-streamskip.mjs` as the model for player-logic tests): probe-trigger cases (healthy server → skip path, unhealthy → offline entry, 401 → auth flow), toggle gating (disabled → classic halt, enabled → fallback), cache/prefetch unaffected by the toggle. `npm test` green.

## 3. Verification

- [x] 3.1 Quality gates: `npm test` green; `cargo test` unchanged baseline (no server-side changes — run to confirm). Record suite output in the change's verification notes.
- [x] 3.2 Server drill: stop the locast container → toggle on: the PWA continues from the cached queue and pending feedback syncs after recovery; toggle off: classic halt with error statuses. Record evidence (commands + observed behavior) in verification-notes.md. (Rounds 1/1b/2 on 2027-01-01: all clauses verified — see notes.)
- [x] 4.1 Deferred re-sync (drill round 1 finding, design decision 4): recovery no longer rips the current cached track mid-play — flush pending feedback at recovery, keep playing the current track, and resume the server queue at its natural boundary (track end or user skip); the detour track's completion/skip is not posted to the server; offline re-entry clears the deferral. Test cases: end boundary, skip boundary.
- [x] 4.2 Drill re-verification of the deferred re-sync: recovery during playback keeps the current track; the boundary swap goes to the server queue. Round 2 (toggle off → classic halt) remains pending under 3.2. (2027-01-01 round 1b: user-confirmed — track played correctly through recovery, server queue resumed at the boundary skip.)