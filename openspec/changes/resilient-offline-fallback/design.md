# Design

## Context

The offline machinery exists and is complete (change `2026-12-28-personal-music-radio`, tasks 6.4/6.5): `offlineMode` with `buildOfflineQueue` (`offlineSelectionOrder`: pinned → prefetched upcoming → liked/not-recently-played, no immediate repeats), `offlineAdvance` (continues even when a track fails), `enterOfflineMode`/`exitOfflineMode` (reconnect → `flushPendingFeedback` → refresh), and `sendFeedback` mirroring every event as pending **before** sending (idempotent replay — the server dedupes by client UUID). Per-track, `loadTrack` is cache-first (cached blob plays with no network).

The gap found in the task-5.2 drills: offline mode is entered **only on network-level failure** (`fetch` TypeError / `!navigator.onLine`). With the server reachable but failing (503 streams, a 504 feedback during the drill window), every failure path halts: `onSkip`'s catch sets "Skip failed" and returns without advancing; `onEnded`'s catch sets "Advance failed"; `fetchQueue`'s HTTP-error path sets "Queue unavailable". The radio dies exactly when the server is too unhealthy to acknowledge the skip. User-observed: "PWA stopped playing at all during server issues" + "Skip failed: feedback skip failed (504)".

Second driver: a silent fallback **masks** server faults during degraded-state debugging — the feature needs a disable switch.

## Goals / Non-Goals

**Goals:**

- One resilient trigger covering every online playback-path failure, reusing the existing offline machinery end-to-end.
- A per-device disable setting with an honest scope boundary (fallback off ≠ cache off).
- Status wording that never misreports the state (no "Offline — playing from cache" when the fallback is disabled or not active).

**Non-Goals:**

- Server-side changes — including the 504 investigation (why a feedback POST exceeded nginx's 60 s at 16:12; recorded thread).
- The empty-queue-vs-cached-tracks product question (server says queue empty while the client holds cached tracks; recorded thread).
- New endpoints; cache/prefetch/eviction policy changes; server-side (per-user) setting storage.

## Decisions

1. **Probe = fetch `/api/me/queue`** (the existing authenticated endpoint). It doubles as data when healthy (the normal path consumes the probed queue immediately). Alternative considered: a dedicated health endpoint — rejected: no new surface, and the queue fetch is already the client's server touchpoint.
2. **Convergence**: the four online failure paths — audio `error` while online, skip-feedback failure (`onSkip` catch), advance failure (`onEnded` catch), queue-fetch HTTP error (`fetchQueue` non-ok) — all route through the probe: 2xx → normal skip/refresh path; network error or 5xx → `enterOfflineMode()`; 401 → the existing auth flow (`locast:unauthenticated`), never offline. One probe per failure, no retry loop — bounded cost, failure paths only.
3. **False-positive guard**: a single failing track with a healthy server stays on the server-skip path. The degraded-*library* case (server up, mount down) is the server's to solve — its degraded replans, warm set, and rung fallback were drilled end-to-end; falling back locally would downgrade playback to the ~40-track client cache instead of the server's taste-aware warm set. The probe is what separates "server unhealthy" from "server healthy, track unavailable".
4. **Exit + recovery probe + deferred re-sync**: the exit path is `exitOfflineMode` (reconnect → flush pending feedback → resume the server queue) — but offline entry can now happen while the device network is up (server-side outage), where the browser's `online` event never fires. A bounded recovery probe (one queue fetch per 30 s while offline) detects server recovery and exits via the same path; the `online` listener stays for faster device-network recovery. A non-5xx probe answer (including 401) counts as recovered — the exit's refresh routes a dead session to the auth flow.
   **Deferred re-sync** (drill round 1 finding, user decision): re-syncing immediately rips the current cached detour track mid-play for the server's head — jarring in listening. On recovery the client flushes feedback immediately (sync is independent of playback) but keeps playing the current track, resuming the server queue at its natural boundary (track end or user skip). The detour track's completion/skip is not posted to the server (it sits outside the server queue), matching offline semantics; offline re-entry clears the deferral. The queue panel refreshes at recovery (a `refreshQueue` event — htmx is unblocked again), so it never keeps the pre-outage snapshot for the whole window (drill round 1b finding) while playback continues on the detour track.
5. **Toggle**: per-device, following the cache-cap persistence pattern (`getCapMb` store), UI beside the cap input in `index.html`; default **on**. It gates entry to offline mode on **both** triggers (network loss and unhealthy probe). When off: classic halt statuses (honest errors — "Queue unavailable", "Skip failed", …), no offline wording. Scope: failure-fallback only — cache, prefetch, pin, and per-track cache-first playback keep working (a cached track playing is normal operation, not fallback). Label/help notes the debugging purpose.
6. **Status wording**: reuse the existing offline statuses when the fallback is active; when the toggle is off, the classic error statuses stand. No new wording family.

## Risks / Trade-offs

- The probe adds one request per failure event — bounded, failure paths only.
- Client-local queue diverges from server queue state during fallback — pre-existing offline semantics already own this (pending feedback sync + refresh on reconnect).
- Toggle-off restores halt behavior — deliberate (observability during drills); the setting's help text says so.
- A flapping server could cycle offline entry/exit — acceptable: exit requires a successful reconnect + refresh; existing behavior.