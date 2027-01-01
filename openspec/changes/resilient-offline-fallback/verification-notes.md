# Verification Notes — resilient-offline-fallback

## 1.1 / 1.2 — Probe convergence + per-device toggle (implemented)

`ts/player.ts`:

- **Probe** (`probeServerHealth`): fetch `/api/me/queue` — 2xx/4xx(≠401) healthy,
  network error or 5xx unhealthy, 401 fires `locast:unauthenticated` (never
  offline). `tryEnterFallback` gates entry on the per-device setting and
  carries the `advance` option (current track yields the floor — skip/advance
  failures and an ended track never sit on it).
- **Converged failure paths** (one probe per failure, no retry loops):
  - stream `error` handler: probe before skipping — healthy server keeps the
    server skip path (false-positive guard), unhealthy enters fallback;
  - `onSkip` catch (the drill's halt site: 504 on feedback): probe → fallback
    (skip intent honored via `advance`) or honest `Skip failed` + one refresh
    (a late-processed skip lands on the new head). The skip event is built
    inline so the pending mirror is the single record of the skip — a retry
    POST would keep one UUID, never double-skip on flush;
  - `onEnded` catch (advance failure): probe → fallback with `advance` (the
    finished track yields), or honest `Advance failed` + one refresh;
  - `fetchQueue`: 5xx joins the unhealthy-probe set; network loss gated by
    the toggle (disabled → honest `Queue unavailable`).
- **Toggle** (task 1.2): `getOfflineFallback`/`setOfflineFallback` in
  `ts/cache.ts` (settings store, key `offline-fallback`, default on); loaded
  at `init` after the cache binds; UI checkbox beside the cap input
  (`templates/index.html`) with the debugging-purpose hint; wired in
  `ts/main.ts`. Scope: failure-fallback only — cache, prefetch, pin, and
  per-track cache-first playback are untouched by the setting.
- Bundles regenerated (`npm run build`; gitignored artifacts, rebuilt in the
  Docker image per the Dockerfile).

## 2.1 — Client test suite (new: `scripts/test-offlinefallback.mjs`)

Fresh player module instance per case (tagged data-URL imports reset
module-global state) over reset DOM/network stubs + fake-indexeddb; cache
seeded through a second `ts/cache.ts` bundle on the same origin. Seven cases:

1. unhealthy server (queue 503 + stream 503) → fallback plays a cached blob,
   `Offline — playing from cache`, `locast:offline` announced (default on);
2. false-positive guard: healthy server keeps the skip path — skip recorded,
   advance to the server head, no blob, no offline entry;
3. probe 401 → `locast:unauthenticated`, never offline;
4. advance failure (500) + unhealthy probe → finished track yields to the
   cached head;
5. toggle disabled + unhealthy → classic halt (`Skip failed`/`Queue
   unavailable`), skip still attempted + mirrored, no blob, no offline
   entry, cached records intact; persisted toggle loaded by a fresh instance;
6. toggle disabled + network loss → honest `Queue unavailable`, no offline;
7. toggle round-trip; prefetch still fills the cache with fallback disabled
   (scope boundary), restored to default-on.

**Mutation check**: removing the `fallbackEnabled` gate in
`tryEnterFallback` makes the suite fail (cases 5/6); restored → green.
Suite repeated 3× in isolation — no flakiness. Wired into `npm test`.

## 3.1 — Quality gates (2027-01-01)

- `npm test`: quality selection ✓, indexeddb cache ✓, stream-failure
  skip-and-advance ✓ (unchanged — healthy-server path survives convergence),
  resilient offline-fallback ✓.
- `cargo test`: **228 passed, 0 failed, 1 ignored** — baseline unchanged
  (no server-side changes; confirmation run per task 3.1).

## Post-implementation fix — recovery probe (found in pre-drill review)

The exit path was only the browser's `online` event (device-network
recovery). The new probe-based entry can engage while the device network
is up (server-side outage — the drill's own scenario), where `online`
never fires: the PWA would sit on the cached queue after server recovery
until a page reload, and the mirrored feedback would not sync. Fixed per
design decision 4 (revised): a bounded recovery probe — one `/api/me/queue`
fetch per 30 s while offline — exits via the existing `exitOfflineMode`
(flush + refresh) on any non-5xx answer; the `online` listener stays for
faster device-network recovery. `enterOfflineMode` starts the probe,
`exitOfflineMode` stops it.

Test case 8 covers it: offline entry with the device network up → offline
like mirrored as pending → server recovers → `recheckServerRecovery`
exits (`locast:online`), pending flushes (POSTed), queue empty after.
Test stub unrefs the interval so it cannot keep the process alive.

Gates re-run after the fix: `npm test` 4/4 suites (suite now 8 cases),
no Rust changes (cargo baseline unaffected).

## 3.2 — Server drill round 1 (toggle ON) — 2027-01-01, image `dc8df25e`

Timeline (UTC):
- 17:33 redeploy verified (healthz 6 ms, root Unknown→Ok, scan 1357/3).
- 17:35:55 `docker stop locast` (clean stop, ~10 s; direct 8080 refused,
  nginx 502) — outage ~5 min.
- 17:36:18 first like during the outage answered 502 (pre-entry window —
  fallback not yet engaged; the event was mirrored as pending anyway).
- Fallback held through the outage: skips advanced the cached queue;
  likes reported "Queued for sync."; playback never stalled on the dead
  server.
- 17:40:57 `docker start locast` (healthz 2.7 ms; warmset backlog 1154
  @ rung 192, trickle-filling).
- 17:41:22–31 recovery probe fired (<30 s): **all 35 pending events**
  (26 skips + 9 likes, incl. the 502'd first like) flushed in order —
  `feedback_events.received_ts` confirmed for every event, zero left
  pending (`select count(*) ... where received_ts is null` = 0).

Findings:
1. **Recovery ripped the mid-play detour track** for the server head
   ("track unexpectedly changed") — the immediate re-sync (inherited
   task-6.5 semantics). Fixed by the deferred re-sync (task 4.1,
   design decision 4): flush at recovery, resume the server queue at
   the track's natural boundary (end or skip). Test cases 9 (end
   boundary — detour completion NOT posted server-side) and 10 (skip
   boundary — no skip feedback for the detour track) added; mutation
   check: removing the boundary branch fails case 9. `npm test` 4/4,
   suite now 10 cases, 2x isolated repeat clean.
2. A like in the pre-entry window reported "Like failed (502)" although
   the event was queued and later synced — wording/consistency
   follow-up candidate (recorded; not this change's scope).
3. Status empty after recovery, no error states, no restarts, nginx 200.

### Drill round 1b (deferred re-sync, image `0dd24750`) — 2027-01-01

- 17:55:55 `docker stop locast` (nginx 502) — outage ~49 s.
- 17:56:44 `docker start locast` (healthz 2 ms).
- User observation: the **Up next panel kept the pre-outage snapshot**
  through the recovery window — deferred re-sync skips `refresh()`, so
  no `refreshQueue` event fired (during the outage the event fired but
  htmx was blocked by the `isOffline()` guard, by design). After the
  boundary skip, `refresh()` fired `refreshQueue` → panel updated.
- Fix: `exitOfflineMode` dispatches `refreshQueue` at recovery (htmx
  unblocked; panel refreshes, playback untouched). Test case 9 asserts
  the event with earlier events cleared.
- **User-confirmed**: (1) the current track played correctly through
  recovery — no rip; (2) the server queue resumed at the boundary skip.
  Deferred re-sync verified live.

### Drill round 2 (toggle OFF — classic halt) — 2027-01-01, image `f5431b1a`

- Panel-fix live check (same pass): stop 18:06:53, start 18:07:28
  (outage ~35 s) — at recovery the Up next list updated immediately and
  the current track kept playing: user-confirmed ("list changed, track
  playing normally"). Panel fix verified live.
- Toggle flipped OFF, stop 18:08:37 (nginx 502): the PWA did NOT enter
  fallback — user-observed status `Queue unavailable: queue fetch
  failed (502)` — the honest classic halt, exactly as specced: the
  fallback never masks a server fault while disabled.
- Server restarted after the check (18:09:17, healthz 2.9 ms); toggle
  restored ON by the user.

### Remaining

None — all drill clauses verified (round 1: fallback + flush; round 1b:
deferred re-sync + panel; round 2: toggle-off observability).