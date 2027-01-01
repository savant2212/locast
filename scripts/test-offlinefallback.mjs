// Resilient offline-fallback checks (resilient-offline-fallback, task
// 2.1): bundles `ts/player.ts` with esbuild and drives the probe-
// convergence paths against DOM/network stubs + fake-indexeddb. Each
// case gets a fresh module instance (player state is module-global; the
// data-URL tag makes every import a distinct module) over reset stubs.
// Covers: unhealthy server -> cached-queue fallback, healthy server ->
// normal skip path (false-positive guard), 401 -> auth flow, advance
// failure -> fallback, the per-device toggle (disabled -> classic
// halt, persisted across instances; cache/prefetch unaffected),
// server-side-outage recovery (recovery probe + feedback flush), and
// the deferred re-sync at both track boundaries (end, skip).
// Run: `npm test`.
import "fake-indexeddb/auto";
import assert from "node:assert/strict";
import { build } from "esbuild";

// ---------------------------------------------------------------- stubs

const elements = new Map();
function makeEl(id) {
  const listeners = new Map();
  return {
    id,
    textContent: "",
    value: "0",
    max: "",
    paused: true,
    currentTime: 0,
    duration: NaN,
    ended: false,
    muted: false,
    src: "",
    checked: false,
    classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
    className: "",
    setAttribute() {},
    removeAttribute() {},
    toggleAttribute() {},
    replaceChildren() {},
    appendChild() {},
    load() {},
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    dispatchEvent() {
      return true;
    },
    play: () => Promise.resolve(),
    pause: () => {},
    _fire(type) {
      for (const fn of listeners.get(type) ?? []) fn({});
    },
  };
}
function el(id) {
  if (!elements.has(id)) elements.set(id, makeEl(id));
  return elements.get(id);
}

const bodyEvents = [];
globalThis.document = {
  getElementById: (id) => el(id),
  createElement: (tag) => makeEl(tag),
  addEventListener: () => {},
  body: {
    dispatchEvent: (ev) => {
      bodyEvents.push(ev?.type ?? String(ev));
      return true;
    },
    addEventListener: () => {},
  },
};
globalThis.window = {
  addEventListener: () => {},
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (id) => clearTimeout(id),
};
// The recovery probe's interval must not keep the test process alive.
const realSetInterval = globalThis.setInterval;
globalThis.setInterval = (fn, ms, ...args) => {
  const t = realSetInterval(fn, ms, ...args);
  t.unref?.();
  return t;
};
Object.defineProperty(globalThis, "navigator", {
  value: { onLine: true },
  configurable: true,
  writable: true,
});
const lsMap = new Map();
globalThis.localStorage = {
  getItem: (k) => lsMap.get(k) ?? null,
  setItem: (k, v) => lsMap.set(k, String(v)),
  removeItem: (k) => lsMap.delete(k),
};
let urlCount = 0;
URL.createObjectURL = () => `blob:stub-${++urlCount}`;
URL.revokeObjectURL = () => {};

// ------------------------------------------------------------ network sim
// Mutable scenario per case: status codes per endpoint, or "network"
// for a fetch-level TypeError (connection dead).
const mode = {};
const feedbackPosts = [];
let advancePosts = 0;
let head = "t1";
const NEXT_HEAD = { t1: "t2", t2: "t3", t3: null };
const queueFor = () => ({
  nowPlaying: head ? { trackId: head } : null,
  upcoming: [
    { trackId: "c1", pickReason: ["familiar"], quality: 192 },
    { trackId: "c2", pickReason: [], quality: 192 },
  ],
  queueDepth: 3,
});
const json = (obj, status = 200) => ({
  ok: status >= 200 && status < 300,
  status,
  json: async () => obj,
  blob: async () => {
    throw new Error(`no blob for ${status}`);
  },
  body: null,
});
globalThis.fetch = async (url, init = {}) => {
  const u = String(url);
  const method = init.method ?? "GET";
  if (u === "/api/me/queue" && method === "GET") {
    if (mode.queueStatus === "network") throw new TypeError("Failed to fetch");
    return json(queueFor(), mode.queueStatus);
  }
  if (u === "/api/me/feedback" && method === "POST") {
    const ev = JSON.parse(init.body);
    feedbackPosts.push(ev);
    if (mode.feedbackStatus < 300 && ev.type === "skip") {
      head = NEXT_HEAD[head] ?? head; // mirror the server skip hook
    }
    return json({ ok: true }, mode.feedbackStatus);
  }
  if (u === "/api/me/queue/advance" && method === "POST") {
    advancePosts += 1;
    return json({ nowPlaying: null }, mode.advanceStatus);
  }
  if (u.startsWith("/api/catalog/tracks/")) return json({ error: "no metadata" }, 404);
  if (u.startsWith("/api/stream/")) {
    if (mode.streamStatus === 200) {
      return {
        ok: true,
        status: 200,
        json: async () => ({}),
        blob: async () => new Blob([new Uint8Array(4096)]),
        body: null,
      };
    }
    return json({ error: "source unreachable" }, mode.streamStatus);
  }
  return json({ error: `unexpected ${u} ${method}` }, 404);
};

// ---------------------------------------------------------------- bundles

const buildOpts = { bundle: true, format: "esm", target: "es2022", write: false };
const playerResult = await build({ ...buildOpts, entryPoints: ["ts/player.ts"] });
const playerCode = playerResult.outputFiles[0].text;
const cacheResult = await build({ ...buildOpts, entryPoints: ["ts/cache.ts"] });
const cache = await import(
  `data:text/javascript;base64,${Buffer.from(cacheResult.outputFiles[0].text).toString("base64")}`
);

let caseSeq = 0;
/// Fresh player module instance per case: the tag makes the data URL
/// unique, so the module registry re-instantiates (state reset).
async function freshPlayer() {
  caseSeq += 1;
  const tagged = `${playerCode}\n// case ${caseSeq}\n`;
  return import(
    `data:text/javascript;base64,${Buffer.from(tagged).toString("base64")}`
  );
}

async function waitFor(cond, what, timeoutMs = 5000) {
  const start = Date.now();
  while (!cond()) {
    if (Date.now() - start > timeoutMs) {
      throw new Error(`timeout waiting for ${what}`);
    }
    await new Promise((r) => setTimeout(r, 20));
  }
}
async function waitForAsync(cond, what, timeoutMs = 5000) {
  const start = Date.now();
  while (!(await cond())) {
    if (Date.now() - start > timeoutMs) {
      throw new Error(`timeout waiting for ${what}`);
    }
    await new Promise((r) => setTimeout(r, 20));
  }
}

/// Seed a user's IndexedDB: cached tracks + the queue mirror the
/// offline builder reads (same fake-indexeddb origin as the bundles).
async function seedUser(userId, tracks) {
  await cache.initCache(userId);
  await cache.saveQueueMirror(
    "t1",
    tracks.map((t) => ({ trackId: t, pickReason: [] })),
  );
  for (const t of tracks) {
    await cache.putBlob({
      trackId: t,
      quality: 192,
      blob: new Blob([new Uint8Array(2048)]),
      meta: { title: t, artist: null, album: null },
      pickReason: [],
    });
  }
}
async function listFor(userId) {
  await cache.initCache(userId);
  return cache.listCached();
}
async function listPendingFor(userId) {
  await cache.initCache(userId);
  return cache.listPendingEvents();
}

function resetCase() {
  elements.clear();
  bodyEvents.length = 0;
  feedbackPosts.length = 0;
  advancePosts = 0;
  head = "t1";
  Object.assign(mode, {
    queueStatus: 200,
    feedbackStatus: 200,
    advanceStatus: 200,
    streamStatus: 503, // library outage shape: cold rungs 503
  });
  globalThis.navigator.onLine = true;
}

// ------------------------------------------------------------------- cases

// 1. Unhealthy server (queue probe 5xx + stream 503) with the default
//    setting: the cached-queue fallback takes over instead of halting.
resetCase();
await seedUser("u1", ["c1", "c2"]);
{
  const mod = await freshPlayer();
  await mod.init({ userId: "u1" });
  await waitFor(() => el("audio").src.includes("/api/stream/t1"), "head track loads");
  mode.queueStatus = 503; // the server itself now fails
  el("audio")._fire("error");
  assert.match(
    el("player-status").textContent,
    /skipping/i,
    "the skip announcement stands while the probe runs",
  );
  await waitFor(
    () => el("audio").src.startsWith("blob:"),
    "fallback plays a cached track",
  );
  assert.match(
    el("player-status").textContent,
    /Offline — playing from cache/,
    "status reports cache playback",
  );
  assert.ok(
    bodyEvents.includes("locast:offline"),
    "offline entry is announced",
  );
}

// 2. False-positive guard: a failing track with a healthy server stays
//    on the server skip path — no local fallback.
resetCase();
{
  const mod = await freshPlayer();
  await mod.init({ userId: "u2" });
  await waitFor(() => el("audio").src.includes("/api/stream/t1"), "head track loads");
  el("audio")._fire("error"); // stream 503, queue healthy
  await waitFor(
    () => feedbackPosts.some((e) => e.type === "skip" && e.trackId === "t1"),
    "skip recorded server-side",
  );
  await waitFor(
    () => el("audio").src.includes("/api/stream/t2"),
    "server skip path advances",
  );
  assert.ok(
    !el("audio").src.startsWith("blob:"),
    "no cache fallback with a healthy server",
  );
  assert.ok(
    !bodyEvents.includes("locast:offline"),
    "no offline entry with a healthy server",
  );
  assert.doesNotMatch(el("player-status").textContent, /Offline/);
}

// 3. Auth rejection (probe 401) follows the auth flow, never offline.
resetCase();
{
  const mod = await freshPlayer();
  await mod.init({ userId: "u3" });
  await waitFor(() => el("audio").src.includes("/api/stream/t1"), "head track loads");
  mode.queueStatus = 401;
  el("audio")._fire("error");
  await waitFor(
    () => bodyEvents.includes("locast:unauthenticated"),
    "auth-flow event fires",
  );
  assert.ok(
    !el("audio").src.startsWith("blob:"),
    "no fallback on auth rejection",
  );
  assert.ok(
    !bodyEvents.includes("locast:offline"),
    "auth rejection is not offline",
  );
}

// 4. Advance failure with an unhealthy server: the finished track
//    yields the floor to the cached head.
resetCase();
await seedUser("u4", ["c1"]);
{
  const mod = await freshPlayer();
  await mod.init({ userId: "u4" });
  await waitFor(() => el("audio").src.includes("/api/stream/t1"), "head track loads");
  mode.advanceStatus = 500;
  mode.queueStatus = 503;
  el("audio")._fire("ended");
  await waitFor(
    () => el("audio").src.startsWith("blob:"),
    "finished track yields to the cached head",
  );
  assert.match(
    el("player-status").textContent,
    /Offline — playing from cache/,
    "fallback status after an advance failure",
  );
}

// 5. Toggle disabled + unhealthy server: classic halt with honest
//    statuses — the fallback must not mask the fault. The toggle is
//    persisted through a throwaway instance and loaded by the next one.
resetCase();
{
  const setter = await freshPlayer();
  await setter.setOfflineFallbackEnabled(false);
}
await seedUser("u5", ["c1"]);
{
  const mod = await freshPlayer();
  await mod.init({ userId: "u5" }); // init loads the persisted toggle
  assert.equal(
    await mod.offlineFallbackEnabled(),
    false,
    "init loads the persisted disabled setting",
  );
  await waitFor(() => el("audio").src.includes("/api/stream/t1"), "head track loads");
  mode.streamStatus = 503;
  mode.queueStatus = 503;
  mode.feedbackStatus = 503;
  el("audio")._fire("error");
  await waitFor(
    () => /Skip failed|Queue unavailable/.test(el("player-status").textContent),
    "honest halt status",
  );
  assert.ok(
    feedbackPosts.some((e) => e.type === "skip" && e.trackId === "t1"),
    "the skip is still attempted (and mirrored as pending)",
  );
  assert.ok(
    !el("audio").src.startsWith("blob:"),
    "no cache fallback with the toggle disabled",
  );
  assert.ok(
    !bodyEvents.includes("locast:offline"),
    "no offline entry with the toggle disabled",
  );
  // Scope boundary: the setting gates fallback only — cached records
  // survive untouched.
  assert.equal(
    (await listFor("u5")).length,
    1,
    "cached records are unaffected by the disabled toggle",
  );
}

// 6. Toggle disabled + network loss: honest "Queue unavailable", no
//    offline entry (the classic behavior).
resetCase();
{
  const mod = await freshPlayer();
  await mod.init({ userId: "u6" });
  await waitFor(() => el("audio").src.includes("/api/stream/t1"), "head track loads");
  mode.queueStatus = "network";
  await mod.refresh();
  assert.match(
    el("player-status").textContent,
    /Queue unavailable/,
    "network loss with the toggle disabled halts honestly",
  );
  assert.ok(
    !bodyEvents.includes("locast:offline"),
    "no offline entry with the toggle disabled",
  );
}

// 7. Toggle round-trip + scope boundary: with fallback disabled,
//    prefetch still fills the cache (the setting never disables the
//    cache itself). Restores the default-on setting at the end.
resetCase();
{
  const mod = await freshPlayer();
  await mod.setOfflineFallbackEnabled(false);
  assert.equal(await mod.offlineFallbackEnabled(), false);
  mode.streamStatus = 200; // downloads succeed
  await mod.init({ userId: "u7" });
  await waitForAsync(
    async () => (await listFor("u7")).length >= 2,
    "prefetch stores upcoming tracks with fallback disabled",
  );
  await mod.setOfflineFallbackEnabled(true);
  assert.equal(
    await mod.offlineFallbackEnabled(),
    true,
    "toggle round-trips back to default-on",
  );
}

// 8. Server-side outage recovery: offline entry with the device
//    network up (the `online` event never fires), then the server
//    recovers — recheckServerRecovery exits offline mode via the
//    existing reconnect path and flushes the mirrored feedback.
resetCase();
await seedUser("u8", ["c1"]);
{
  const mod = await freshPlayer();
  await mod.init({ userId: "u8" });
  await waitFor(() => el("audio").src.includes("/api/stream/t1"), "head track loads");
  mode.queueStatus = 503;
  mode.feedbackStatus = 503;
  mode.streamStatus = 503;
  el("audio")._fire("error");
  await waitFor(() => el("audio").src.startsWith("blob:"), "fallback engaged");
  // Feedback while offline: mirrored as pending, sync deferred.
  el("btn-like")._fire("click");
  await waitForAsync(
    async () => (await listPendingFor("u8")).length >= 1,
    "offline like mirrored as pending",
  );
  // The server recovers (the device network never went down).
  mode.queueStatus = 200;
  mode.feedbackStatus = 200;
  await mod.recheckServerRecovery();
  await waitFor(() => bodyEvents.includes("locast:online"), "recovery exits offline mode");
  await waitForAsync(
    async () => (await listPendingFor("u8")).length === 0,
    "pending feedback synced on recovery",
  );
  assert.ok(
    feedbackPosts.some((e) => e.type === "like" && e.trackId === "c1"),
    "the offline like was POSTed during the flush",
  );
}

// 9. Deferred re-sync — track-end boundary (drill round 1 finding):
//    recovery flushes feedback but keeps the current cached track
//    playing; the server queue resumes only when the track ends, and
//    the detour completion is not posted server-side.
resetCase();
await seedUser("u9", ["c1"]);
{
  const mod = await freshPlayer();
  await mod.init({ userId: "u9" });
  await waitFor(() => el("audio").src.includes("/api/stream/t1"), "head track loads");
  mode.queueStatus = 503;
  mode.feedbackStatus = 503;
  el("audio")._fire("error");
  await waitFor(() => el("audio").src.startsWith("blob:"), "fallback engaged");
  el("btn-like")._fire("click");
  await waitForAsync(
    async () => (await listPendingFor("u9")).length >= 1,
    "offline like mirrored as pending",
  );
  // Recovery: flush happens, but the current track is NOT ripped.
  mode.queueStatus = 200;
  mode.feedbackStatus = 200;
  bodyEvents.length = 0; // isolate the recovery's own events
  await mod.recheckServerRecovery();
  await waitFor(() => bodyEvents.includes("locast:online"), "recovery detected");
  assert.ok(
    bodyEvents.includes("refreshQueue"),
    "the queue panel refreshes at recovery (no stale pre-outage list)",
  );
  assert.ok(
    el("audio").src.startsWith("blob:"),
    "the current cached track keeps playing after recovery",
  );
  await waitFor(
    () => /Server recovered/.test(el("player-status").textContent),
    "status announces the deferred re-sync",
  );
  await waitForAsync(
    async () => (await listPendingFor("u9")).length === 0,
    "pending feedback flushed at recovery",
  );
  // Boundary: the track ends — the server queue resumes.
  mode.streamStatus = 200;
  el("audio")._fire("ended");
  await waitFor(
    () => el("audio").src.includes("/api/stream/t1"),
    "server queue resumes at the track boundary",
  );
  assert.equal(
    advancePosts,
    0,
    "the detour completion is not posted server-side",
  );
  assert.ok(
    !feedbackPosts.some((e) => e.type === "skip"),
    "no skip feedback invented at the boundary",
  );
}

// 10. Deferred re-sync — skip boundary: a user skip during the
//     deferral window resumes the server queue without posting a skip
//     for the detour track (it sits outside the server queue).
resetCase();
await seedUser("u10", ["c1"]);
{
  const mod = await freshPlayer();
  await mod.init({ userId: "u10" });
  await waitFor(() => el("audio").src.includes("/api/stream/t1"), "head track loads");
  mode.queueStatus = 503;
  mode.feedbackStatus = 503;
  el("audio")._fire("error");
  await waitFor(() => el("audio").src.startsWith("blob:"), "fallback engaged");
  mode.queueStatus = 200;
  mode.feedbackStatus = 200;
  await mod.recheckServerRecovery();
  await waitFor(() => bodyEvents.includes("locast:online"), "recovery detected");
  assert.ok(
    el("audio").src.startsWith("blob:"),
    "the current cached track keeps playing after recovery",
  );
  // Boundary: the user skips the detour track.
  mode.streamStatus = 200;
  el("btn-skip")._fire("click");
  await waitFor(
    () => el("audio").src.includes("/api/stream/t1"),
    "server queue resumes at the skip boundary",
  );
  assert.ok(
    !feedbackPosts.some((e) => e.type === "skip" && e.trackId === "c1"),
    "no skip feedback posted for the detour track",
  );
  assert.equal(advancePosts, 0, "no advance POST during the deferral window");
}

console.log("resilient offline-fallback checks passed");