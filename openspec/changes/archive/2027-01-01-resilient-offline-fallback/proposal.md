# Proposal

## Why

The task-5.2 outage drills exposed that the PWA stops playing entirely whenever the server has issues: with the server reachable but failing (503 on streams, a 504 on feedback), every client failure path halts — skip-feedback failure returns without advancing ("Skip failed"), advance failure freezes ("Advance failed"), queue-fetch errors freeze ("Queue unavailable") — while the complete offline fallback machinery (IndexedDB offline queue builder, pending-feedback sync, recovery on reconnect) is gated behind network-level failures only. The `offline-playback` spec's own wording — playback stays available when the server *"or the next track cannot be fetched"* — is broader than the implementation. A second hazard shapes the design: a silent fallback **masks** server faults during degraded-state debugging, so the feature ships with a per-device disable switch.

## What Changes

- **Probe-based fallback trigger** (`ts/player.ts`): every online playback-path failure — stream error, skip-feedback failure, advance failure, queue-fetch HTTP error — converges on a server-health probe (fetch the existing `/api/me/queue`): 2xx → server healthy → the normal skip/refresh path (a degraded *library* is the server's problem to solve — its replans + warm set beat the client cache); network error/5xx → enter the existing offline mode (cached queue, pending-feedback sync, exit on reconnect); 401 → the existing auth flow, not offline.
- **Halt-path coverage**: `advance` failures and queue-fetch HTTP errors get the same probe treatment instead of freezing the player.
- **Per-device "offline fallback" setting** (default on), beside the cache cap: when off, the PWA never enters fallback — playback halts with honest error statuses, preserving full observability of server faults during drills and debugging. The toggle controls failure-fallback only: cache, prefetch, pin, and per-track cache-first playback keep working.
- Out of scope (recorded threads): the 504 investigation (why a feedback POST exceeded nginx's 60 s), the empty-queue-vs-cached-tracks product question, any server-side change.

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

- `offline-playback`: the "Playback falls back to local cache when unavailable" requirement gains the server-health probe (failure paths converge; a healthy server keeps the normal skip path; 401 is not offline); a new requirement adds the per-device disable setting with its scope boundary (fallback off ≠ cache off).

## Impact

- Code: `ts/player.ts` (failure-path convergence, probe, toggle gating, status wording), `templates/index.html` + settings persistence (toggle beside the cap input, following the `getCapMb` pattern), client test scripts (`scripts/test-*.mjs` pattern — `test-streamskip.mjs` as the model for player-logic tests).
- Verification: a server drill — container stopped → fallback keeps playing from cache (toggle on) and feedback syncs on recovery; toggle off → classic halt behavior.
- No server-side changes, no new endpoints, no Rust changes.