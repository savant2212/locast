// IndexedDB cache checks (task 6.4): bundles the pure `ts/cache.ts`
// module with esbuild and drives it against fake-indexeddb in plain
// node — Decision 7 storage semantics without a browser. Run: `npm test`.
import "fake-indexeddb/auto";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { build } from "esbuild";

const result = await build({
  entryPoints: ["ts/cache.ts"],
  bundle: true,
  format: "esm",
  write: false,
});
const code = result.outputFiles[0].text;
const cache = await import(
  `data:text/javascript;base64,${Buffer.from(code).toString("base64")}`
);

// Node has Blob but no object-URL factory: stub the URL binding.
let urlCount = 0;
URL.createObjectURL = () => `blob:stub-${++urlCount}`;
URL.revokeObjectURL = () => {};

const blobOf = (n) => new Blob([new Uint8Array(n)]);
const meta = { title: null, artist: null, album: null };

// ---------------------------------------------------------------- storage

await cache.initCache("alice");

await cache.putBlob({
  trackId: "t1",
  quality: 192,
  blob: blobOf(1000),
  meta: { title: "One", artist: "A1", album: "Al" },
  pickReason: ["familiar"],
});
let listed = await cache.listCached();
assert.equal(listed.length, 1, "prefetch stored the track");
assert.equal(listed[0].trackId, "t1");
assert.equal(listed[0].quality, 192);
assert.equal(listed[0].size, 1000);
assert.equal(listed[0].pinned, false);
assert.deepEqual(listed[0].meta, { title: "One", artist: "A1", album: "Al" });
assert.deepEqual(listed[0].pickReason, ["familiar"]);

// Cached playback serves an object URL and stamps lastUsed.
const url = await cache.getBlobUrl("t1");
assert.equal(typeof url, "string");
assert.match(url, /^blob:stub-/);
const afterUse = await cache.getCachedMeta("t1");
assert.ok(afterUse.lastUsed > 0, "lastUsed stamped on cache playback");
assert.equal(await cache.getBlobUrl("missing"), null);

// Per-user isolation (Decision 7: personal state never crosses users).
await cache.initCache("bob");
assert.equal((await cache.listCached()).length, 0, "cache is per-user");
await cache.initCache("alice");

// Replacement (upgrade path) keeps pin/addedAt; a single atomic put is
// the only write, so a failed download never removes the old blob.
await cache.pin("t1", true);
const addedAt = (await cache.getCachedMeta("t1")).addedAt;
await cache.putBlob({
  trackId: "t1",
  quality: 256,
  blob: blobOf(2000),
  meta,
  pickReason: ["familiar"],
});
const replaced = await cache.getCachedMeta("t1");
assert.equal(replaced.quality, 256, "upgrade replaced the quality");
assert.equal(replaced.size, 2000);
assert.equal(replaced.pinned, true, "pin survives replacement");
assert.equal(replaced.addedAt, addedAt, "addedAt survives replacement");

// ------------------------------------------------------------- cap / clamp

assert.equal(cache.clampCapMb(50), 100, "below min clamps to 100 MB");
assert.equal(cache.clampCapMb(5000), 2000, "above max clamps to 2 GB");
assert.equal(cache.clampCapMb(250), 250);
assert.equal(cache.clampCapMb(NaN), cache.DEFAULT_CAP_MB);
assert.equal(cache.DEFAULT_CAP_MB, 250);
assert.equal(await cache.setCapMb(300), 300);
assert.equal(await cache.getCapMb(), 300, "cap is per-device persisted");
await cache.setCapMb(250);

// ------------------------------------------------------- eviction policy

const cand = [
  { trackId: "pinned1", pinned: true, lastUsed: 1, size: 500, upcomingIndex: 0 },
  { trackId: "stale-old", pinned: false, lastUsed: 10, size: 400, upcomingIndex: null },
  { trackId: "stale-new", pinned: false, lastUsed: 20, size: 400, upcomingIndex: null },
  { trackId: "q-head", pinned: false, lastUsed: 30, size: 300, upcomingIndex: 0 },
  { trackId: "q-tail", pinned: false, lastUsed: 40, size: 300, upcomingIndex: 4 },
];
assert.deepEqual(
  cache.evictionOrder(cand).map((c) => c.trackId),
  ["stale-old", "stale-new", "q-tail", "q-head"],
  "stale prefetched (oldest) first, then queue tail-first; pinned never",
);
assert.deepEqual(
  cache.planEviction(cand, 1900, 1000).map((c) => c.trackId),
  ["stale-old", "stale-new", "q-tail"],
  "evict until under cap (1900→800 ≤ 1000 needs all three)",
);
assert.deepEqual(cache.planEviction(cand, 500, 1000), [], "under cap: none");
const allPinned = cand.map((c) => ({ ...c, pinned: true }));
assert.deepEqual(
  cache.planEviction(allPinned, 1900, 100),
  [],
  "pinned tracks are protected even over cap",
);

// evictToCap end-to-end: t1 (pinned, 2000 B, stale) + u1/u2 (600 B,
// upcoming). Cap 2600 B → only the least-likely-next unpinned (u2) goes.
await cache.putBlob({ trackId: "u1", quality: 128, blob: blobOf(600), meta, pickReason: [] });
await cache.putBlob({ trackId: "u2", quality: 128, blob: blobOf(600), meta, pickReason: [] });
await cache.saveQueueMirror(null, [
  { trackId: "u1", pickReason: [] },
  { trackId: "u2", pickReason: [] },
]);
await cache.evictToCap(2600);
assert.deepEqual(
  (await cache.listCached()).map((r) => r.trackId).sort(),
  ["t1", "u1"],
  "eviction dropped the tail prefetch; pinned + likely-next survived",
);

// --------------------------------------------------------- upgrade rules

assert.equal(cache.UPGRADE_MIN_KBPS, 192);
assert.equal(cache.needsUpgrade({ trackId: "u1", quality: 128 }, ["u1"]), true);
assert.equal(cache.needsUpgrade({ trackId: "u1", quality: 192 }, ["u1"]), false);
assert.equal(
  cache.needsUpgrade({ trackId: "u1", quality: 256 }, ["u1"]),
  false,
  "never downgrade",
);
assert.equal(
  cache.needsUpgrade({ trackId: "u9", quality: 64 }, ["u1"]),
  false,
  "only upcoming tracks upgrade",
);

// ------------------------------------------------------------ queue mirror

await cache.saveQueueMirror("t1", [
  { trackId: "u1", pickReason: ["discovery"] },
]);
const mirror = await cache.loadQueueMirror();
assert.equal(mirror.nowPlaying, "t1");
assert.equal(mirror.upcoming[0].trackId, "u1");
assert.deepEqual(mirror.upcoming[0].pickReason, ["discovery"]);
await cache.initCache("bob");
assert.equal(await cache.loadQueueMirror(), undefined, "mirror is per-user");
await cache.initCache("alice");

// ------------------------------------------------------- pending feedback

const ev2 = {
  eventId: "e2",
  clientTimestamp: 200,
  trackId: "t1",
  type: "skip",
  listenedPositionMs: 5000,
  durationMs: 60000,
  pickReason: [],
};
await cache.addPendingEvent({
  eventId: "e1",
  clientTimestamp: 100,
  trackId: "t1",
  type: "like",
  listenedPositionMs: null,
  durationMs: null,
  pickReason: ["familiar"],
});
await cache.addPendingEvent(ev2);
assert.deepEqual(
  (await cache.listPendingEvents()).map((e) => e.eventId),
  ["e1", "e2"],
  "pending events ordered by client timestamp",
);
await cache.addPendingEvent(ev2); // UUID dedupe: replay is a no-op
assert.equal((await cache.listPendingEvents()).length, 2);
await cache.removePendingEvent("e1");
assert.deepEqual(
  (await cache.listPendingEvents()).map((e) => e.eventId),
  ["e2"],
  "ack removes the pending event",
);

// ------------------------------------------------------- flags / plays

await cache.setFlag("t1", { liked: true });
assert.deepEqual(await cache.getFlag("t1"), { liked: true, disliked: false });
await cache.setFlag("t1", { disliked: true });
assert.deepEqual(
  await cache.getFlag("t1"),
  { liked: true, disliked: true },
  "flag updates merge, not replace",
);
assert.deepEqual(await cache.getFlag("unknown"), { liked: false, disliked: false });
await cache.recordPlay("u1");
const plays = await cache.getRecentPlays();
assert.ok((plays.get("u1") ?? 0) > 0, "recent plays recorded");

// ---------------------------------------------------- offline selection

// Decision 7 offline order: pinned first (least-recently-used), then
// prefetched upcoming in queue-mirror order, then liked /
// not-recently-played; no immediate repeats.
const oRecs = [
  { trackId: "p1", pinned: true, lastUsed: 50 },
  { trackId: "p2", pinned: true, lastUsed: 10 },
  { trackId: "u1", pinned: false, lastUsed: 20 }, // upcoming index 1
  { trackId: "u2", pinned: false, lastUsed: 30 }, // upcoming index 0
  { trackId: "o1", pinned: false, lastUsed: 40 }, // liked, never played
  { trackId: "o2", pinned: false, lastUsed: 50 }, // not liked, played
  { trackId: "o3", pinned: false, lastUsed: 60 }, // not liked, never played
];
const oUpcoming = ["u2", "u1"];
const oFlags = new Map([
  ["o1", { liked: true, disliked: false }],
  ["o2", { liked: false, disliked: false }],
  ["o3", { liked: false, disliked: false }],
]);
const oPlays = new Map([["o2", 999]]);
assert.deepEqual(
  cache.offlineSelectionOrder(oRecs, oUpcoming, oFlags, oPlays, null),
  ["p2", "p1", "u2", "u1", "o1", "o3", "o2"],
  "pinned (LRU) → upcoming (queue order) → liked → not-recently-played",
);
const excluded = cache.offlineSelectionOrder(
  oRecs, oUpcoming, oFlags, oPlays, "p2",
);
assert.ok(!excluded.includes("p2"), "no immediate repeat: current dropped");
assert.equal(excluded[0], "p1");
assert.deepEqual(
  cache.offlineSelectionOrder(
    [{ trackId: "x", pinned: false, lastUsed: 1 }],
    [],
    new Map(),
    new Map(),
    "x",
  ),
  ["x"],
  "the only candidate stays even when excluded",
);

// ------------------------------------- SW shell purity (static assertions)

const sw = readFileSync("static/sw.js", "utf8");
// Strip comments so prose about auth/audio can't trip the path check.
const swCode = sw
  .replace(/\/\/[^\n]*/g, "")
  .replace(/\/\*[\s\S]*?\*\//g, "");
assert.ok(
  !/(\/api|\/ui|\/enroll|auth)/.test(swCode),
  "no personal/authenticated path enters the static cache control",
);
assert.ok(sw.includes('"/"') && sw.includes("/static/app.js"), "shell entries present");
assert.ok(sw.includes('req.method !== "GET"'), "SW never caches non-GET");
assert.ok(
  sw.includes("SHELL.includes(url.pathname)") && sw.includes('"/static/"') ,
  "cache control limited to the shell + static assets",
);

// ------------------------------------------------------- quota error mapping
// Device-test finding (Android 17 / Chrome 159): a full filesystem can
// surface as DataError("Failed to write blobs (InvalidBlob)") instead of
// QuotaExceededError. Both must route putBlob to its "quota" outcome
// (evict → retry → guidance), never a silent loss.
{
  await cache.initCache("quotatest");
  await cache.putBlob({ trackId: "q-seed", quality: 192, blob: blobOf(500), meta, pickReason: [] });
  await cache.pin("q-seed", true); // eviction has nothing to free
  const realPut = IDBObjectStore.prototype.put;
  for (const [name, message] of [
    ["QuotaExceededError", "quota exceeded"],
    ["DataError", "Failed to write blobs (InvalidBlob)"],
  ]) {
    IDBObjectStore.prototype.put = function () {
      throw new DOMException(message, name);
    };
    const outcome = await cache.putBlob({
      trackId: "q-fail",
      quality: 192,
      blob: blobOf(500),
      meta,
      pickReason: [],
    });
    IDBObjectStore.prototype.put = realPut;
    assert.equal(outcome, "quota", `${name} must map to the quota path`);
  }
  // The pinned seed survived the failed writes (no silent cache loss).
  const survivors = await cache.listCached();
  assert.ok(survivors.some((r) => r.trackId === "q-seed" && r.pinned), "pinned record survives quota failure");
}

console.log("indexeddb cache checks passed");