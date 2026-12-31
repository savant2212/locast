// Stream-failure skip check (degraded-mode-caching, task 2.1/2.2, design
// Decision 7): bundles `ts/player.ts` with esbuild and drives the real
// player module in plain node against DOM/network stubs — the audio
// element fires `error` (what a 503 stream answer looks like to the
// element), and the check asserts the player skip-and-advances instead of
// stalling. Run: `npm test`.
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

globalThis.document = {
  getElementById: (id) => el(id),
  createElement: (tag) => makeEl(tag),
  addEventListener: () => {},
  body: { dispatchEvent: () => true, addEventListener: () => {} },
};
globalThis.window = {
  addEventListener: () => {},
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (id) => clearTimeout(id),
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
globalThis.URL.createObjectURL = () => "blob:stub";
globalThis.URL.revokeObjectURL = () => {};

// Library outage simulation: every stream answer is 503 (retryable,
// design Decision 1 server semantics). The queue advances only via a
// recorded skip — mirroring the server hook (evict + promote + refill).
const feedbackPosts = [];
let head = "t1";
const queueFor = () => ({
  nowPlaying: head ? { trackId: head } : null,
  upcoming:
    head === "t1"
      ? [
          { trackId: "t2", pickReason: ["discovery"], quality: 192 },
          { trackId: "t3", pickReason: [], quality: 192 },
        ]
      : [{ trackId: "t3", pickReason: [], quality: 192 }],
  queueDepth: head === "t1" ? 3 : 2,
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
  if (u === "/api/me/queue" && method === "GET") return json(queueFor());
  if (u === "/api/me/feedback" && method === "POST") {
    const ev = JSON.parse(init.body);
    feedbackPosts.push(ev);
    if (ev.type === "skip" && ev.trackId === head) {
      head = head === "t1" ? "t2" : "t3";
    }
    return json({ ok: true });
  }
  if (u.startsWith("/api/catalog/tracks/")) return json({ error: "no metadata" }, 404);
  if (u.startsWith("/api/stream/")) return json({ error: "source unreachable" }, 503);
  return json({ error: `unexpected ${u} ${method}` }, 404);
};

// ---------------------------------------------------------------- drive

const result = await build({
  entryPoints: ["ts/player.ts"],
  bundle: true,
  format: "esm",
  target: "es2022",
  write: false,
});
const code = result.outputFiles[0].text;
const player = await import(
  `data:text/javascript;base64,${Buffer.from(code).toString("base64")}`
);

async function waitFor(cond, what, timeoutMs = 5000) {
  const start = Date.now();
  while (!cond()) {
    if (Date.now() - start > timeoutMs) {
      throw new Error(`timeout waiting for ${what}`);
    }
    await new Promise((r) => setTimeout(r, 20));
  }
}

await player.init({ userId: "alice" });
const audioEl = el("audio");
// init ends with `void refresh()`: wait for the head track to load.
await waitFor(() => audioEl.src.includes("/api/stream/t1"), "head track loads");
assert.ok(
  audioEl.src.includes("quality="),
  `stream src carries a quality rung: ${audioEl.src}`,
);

// The outage: the stream answer 503s → the media element fires `error`.
audioEl._fire("error");
// The user sees the skip announcement (synchronous, before the async
// advance clears it when the next track starts loading).
assert.match(
  el("player-status").textContent,
  /skipping/i,
  "status tells the user the track is being skipped",
);

// Decision 7: skip-and-advance — a skip feedback for the failed track,
// then the queue refills and the next track loads.
await waitFor(
  () => feedbackPosts.some((e) => e.type === "skip" && e.trackId === "t1"),
  "skip feedback for the failed track",
);
await waitFor(
  () => audioEl.src.includes("/api/stream/t2"),
  "advance to the next track",
);
// No completed-play record for a track that never played: the client
// used the skip primitive, not the advance endpoint.
assert.ok(
  !feedbackPosts.some((e) => e.type === "like" || e.type === "dislike"),
  "no taste feedback invented by the error path",
);

console.log("stream-failure skip-and-advance check passed");