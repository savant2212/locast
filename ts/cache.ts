// IndexedDB blob audio cache (design.md Decision 7; task 6.4).
//
// Whole-file audio Blobs live in IndexedDB — never in the Service Worker
// cache (the SW precaches only the static, user-agnostic app shell;
// authenticated audio is `no-store` and must not leak into shared
// caches). One blob per `(userId, logicalTrackId)` with its quality
// stored as metadata; a quality upgrade downloads the new blob first and
// only replaces the record after success (a single atomic `put`), so a
// failure never deletes the existing cached track.
//
// Enforcement is through the write path: on `QuotaExceededError` evict
// unpinned tracks (stale prefetched first, then least-likely-to-play-
// next) and retry once; repeated failures surface a distinct
// "device storage critically low" error state to the caller — never a
// silent playback failure. `navigator.storage.estimate()` is advisory
// only (Decision 7: Chrome's reported quota is artificial); the user
// cap (100 MB–2 GB, default 250 MB, per-device) is what we enforce.
//
// The IndexedDB mirror also holds the minimum personal state offline
// playback needs (Decision 7): queue order + pick reasons, cached
// metadata, like/dislike flags, recent plays, and pending feedback
// events. Offline queue *building* and feedback *sync* land with task
// 6.5 on top of these mirrors.

// ------------------------------------------------------------ policy (pure)

export const DB_NAME = "locast-cache";
const DB_VERSION = 1;

/// User-settable cache cap (per device), Decision 7 bounds.
export const DEFAULT_CAP_MB = 250;
export const MIN_CAP_MB = 100;
export const MAX_CAP_MB = 2000;

/// Background upgrade floor: upcoming cached tracks are raised to at
/// least this rung (never downgraded), and only after measured traffic
/// allows it (Decision 7).
export const UPGRADE_MIN_KBPS = 192;

export interface TrackMeta {
  title: string | null;
  artist: string | null;
  album: string | null;
}

export function clampCapMb(mb: number): number {
  if (!Number.isFinite(mb)) return DEFAULT_CAP_MB;
  return Math.min(MAX_CAP_MB, Math.max(MIN_CAP_MB, Math.round(mb)));
}

export interface EvictCandidate {
  trackId: string;
  pinned: boolean;
  lastUsed: number;
  size: number;
  /// Position in the current upcoming order; `null` = stale prefetch
  /// (no longer queued) — the least-likely-to-play-next extreme.
  upcomingIndex: number | null;
}

/// Drop order when over cap (Decision 7): pinned tracks are never
/// candidates. Stale prefetched tracks go first (oldest `lastUsed`),
/// then upcoming tracks from the tail ("least likely to play next"),
/// oldest-used as the tie-break.
export function evictionOrder(candidates: EvictCandidate[]): EvictCandidate[] {
  const stale = candidates.filter((c) => !c.pinned && c.upcomingIndex == null);
  const queued = candidates.filter((c) => !c.pinned && c.upcomingIndex != null);
  stale.sort((a, b) => a.lastUsed - b.lastUsed);
  queued.sort(
    (a, b) =>
      (b.upcomingIndex as number) - (a.upcomingIndex as number) ||
      a.lastUsed - b.lastUsed,
  );
  return [...stale, ...queued];
}

/// The eviction plan to get under `capBytes`: a prefix of the drop
/// order. Empty when already under cap; may under-deliver when only
/// pinned tracks remain (the caller then surfaces the pinned-over-cap
/// warning instead of evicting pinned content).
export function planEviction(
  candidates: EvictCandidate[],
  totalBytes: number,
  capBytes: number,
): EvictCandidate[] {
  const plan: EvictCandidate[] = [];
  let remaining = totalBytes;
  for (const c of evictionOrder(candidates)) {
    if (remaining <= capBytes) break;
    plan.push(c);
    remaining -= c.size;
  }
  return plan;
}

/// Background-upgrade eligibility (Decision 7): only tracks in the
/// current upcoming order cached below the floor; never a downgrade.
export function needsUpgrade(
  rec: { trackId: string; quality: number },
  upcoming: string[],
  minKbps: number = UPGRADE_MIN_KBPS,
): boolean {
  return upcoming.includes(rec.trackId) && rec.quality < minKbps;
}

export interface OfflineRecord {
  trackId: string;
  pinned: boolean;
  lastUsed: number;
}

/// Offline selection order (Decision 7 / task 6.5): pinned first (least
/// recently used first), then prefetched upcoming tracks in queue-mirror
/// order, then other cached tracks favoring liked / not-recently-played;
/// no immediate repeats — `exclude` (the track being replaced) is
/// dropped when others remain, and kept alone when it is all there is.
export function offlineSelectionOrder(
  recs: OfflineRecord[],
  upcoming: string[],
  flags: Map<string, { liked: boolean; disliked: boolean }>,
  plays: Map<string, number>,
  exclude: string | null,
): string[] {
  const byQueue = (a: { trackId: string }, b: { trackId: string }): number =>
    upcoming.indexOf(a.trackId) - upcoming.indexOf(b.trackId);
  // Pinned: least-recently-used first (revisit what hasn't been heard).
  const pinned = recs
    .filter((r) => r.pinned)
    .sort((a, b) => a.lastUsed - b.lastUsed);
  // Prefetched upcoming: queue-mirror order keeps the radio continuity.
  const prefetched = recs
    .filter((r) => !r.pinned && upcoming.includes(r.trackId))
    .sort(byQueue);
  // Others: liked first, then not-recently-played.
  const others = recs
    .filter((r) => !r.pinned && !upcoming.includes(r.trackId))
    .sort((a, b) => {
      const fa = flags.get(a.trackId);
      const fb = flags.get(b.trackId);
      const likedDiff = (fb?.liked ? 1 : 0) - (fa?.liked ? 1 : 0);
      if (likedDiff !== 0) return likedDiff;
      const pa = plays.get(a.trackId) ?? 0;
      const pb = plays.get(b.trackId) ?? 0;
      if (pa !== pb) return pa - pb;
      return a.lastUsed - b.lastUsed;
    });
  let order = [...pinned, ...prefetched, ...others].map((r) => r.trackId);
  if (exclude != null) {
    const rest = order.filter((t) => t !== exclude);
    if (rest.length > 0) order = rest;
  }
  return order;
}

// ------------------------------------------------------------------- records

export interface CacheRecord {
  key: string; // `${userId}|${trackId}` — one blob per (user, track)
  userId: string;
  trackId: string;
  quality: number; // kbps rung the blob was transcoded at
  size: number; // blob bytes (cap accounting)
  pinned: boolean;
  addedAt: number; // epoch ms, first cached
  lastUsed: number; // epoch ms, last playback from cache
  meta: TrackMeta;
  pickReason: string[];
  blob: Blob;
}

/// Cached-track metadata without the blob (UI + policy inputs).
export type CachedMeta = Omit<CacheRecord, "blob" | "key" | "userId">;

export interface QueueMirror {
  key: "queue";
  userId: string;
  nowPlaying: string | null;
  upcoming: { trackId: string; pickReason: string[] }[];
  updatedAt: number;
}

/// A feedback event awaiting sync (client UUID + client timestamp,
/// Decision 14 payload); mirrored before sending, removed on ack.
export interface PendingEvent {
  eventId: string;
  clientTimestamp: number;
  trackId: string;
  type: string;
  listenedPositionMs: number | null;
  durationMs: number | null;
  pickReason: string[];
}

/// Stored records carry the bound user id so personal mirror state
/// (pending events, flags, plays) never crosses identities.
type StoredPending = PendingEvent & { userId: string };
interface StoredFlag {
  userId: string;
  trackId: string;
  liked: boolean;
  disliked: boolean;
}
interface StoredPlay {
  userId: string;
  trackId: string;
  lastPlayed: number;
}

// ------------------------------------------------------------- IDB plumbing

let db: IDBDatabase | null = null;
let userId: string | null = null;

function openDb(): Promise<IDBDatabase> {
  if (db) return Promise.resolve(db);
  return new Promise((resolve, reject) => {
    const req = indexedDB.open(DB_NAME, DB_VERSION);
    req.onupgradeneeded = () => {
      const d = req.result;
      // Out-of-line keys everywhere; `pending` keys by event UUID.
      if (!d.objectStoreNames.contains("blobs")) d.createObjectStore("blobs");
      if (!d.objectStoreNames.contains("queue")) d.createObjectStore("queue");
      if (!d.objectStoreNames.contains("pending"))
        d.createObjectStore("pending", { keyPath: "eventId" });
      if (!d.objectStoreNames.contains("flags")) d.createObjectStore("flags");
      if (!d.objectStoreNames.contains("plays")) d.createObjectStore("plays");
      if (!d.objectStoreNames.contains("settings"))
        d.createObjectStore("settings");
    };
    req.onsuccess = () => {
      db = req.result;
      resolve(db);
    };
    req.onerror = () => reject(req.error);
  });
}

function idbPut(store: string, value: unknown, key?: string): Promise<void> {
  return openDb().then(
    (d) =>
      new Promise((resolve, reject) => {
        const tx = d.transaction(store, "readwrite");
        tx.objectStore(store).put(value, key);
        tx.oncomplete = () => resolve();
        tx.onerror = () => reject(tx.error);
        tx.onabort = () => reject(tx.error);
      }),
  );
}

function idbGet<T>(store: string, key: string): Promise<T | undefined> {
  return openDb().then(
    (d) =>
      new Promise((resolve, reject) => {
        const tx = d.transaction(store, "readonly");
        const req = tx.objectStore(store).get(key);
        req.onsuccess = () => resolve(req.result as T | undefined);
        req.onerror = () => reject(req.error);
      }),
  );
}

function idbGetAll<T>(store: string): Promise<T[]> {
  return openDb().then(
    (d) =>
      new Promise((resolve, reject) => {
        const tx = d.transaction(store, "readonly");
        const req = tx.objectStore(store).getAll();
        req.onsuccess = () => resolve(req.result as T[]);
        req.onerror = () => reject(req.error);
      }),
  );
}

function idbDelete(store: string, key: string): Promise<void> {
  return openDb().then(
    (d) =>
      new Promise((resolve, reject) => {
        const tx = d.transaction(store, "readwrite");
        tx.objectStore(store).delete(key);
        tx.oncomplete = () => resolve();
        tx.onerror = () => reject(tx.error);
      }),
  );
}

function isQuotaError(err: unknown): boolean {
  if (!(err instanceof DOMException)) return false;
  if (err.name === "QuotaExceededError" || err.name === "NotSupportedError") {
    return true;
  }
  // Device-test finding (Android 17 / Chrome 159): a full *filesystem*
  // surfaces as DataError("Failed to write blobs (InvalidBlob)"), not
  // QuotaExceededError — Chrome's origin quota is decoupled from live
  // disk availability. Map the blob-write failure to the quota path so
  // the distinct "device storage critically low" guidance still fires.
  return (
    err.name === "DataError" &&
    /failed to write blobs|invalidblob|quota/i.test(err.message)
  );
}

// ------------------------------------------------------------------ lifecycle

/// Binds the cache to the signed-in user (Decision 7: personal state is
/// per-user; offline selection honors identity).
export async function initCache(uid: string): Promise<void> {
  userId = uid;
  await openDb();
}

export function cacheKey(trackId: string): string {
  if (userId == null) throw new Error("cache not initialized");
  return `${userId}|${trackId}`;
}

// -------------------------------------------------------------------- blobs

async function getRecord(trackId: string): Promise<CacheRecord | undefined> {
  if (userId == null) return undefined;
  return idbGet<CacheRecord>("blobs", cacheKey(trackId));
}

/// All cached records for the bound user (blobs included).
async function listRecords(): Promise<CacheRecord[]> {
  if (userId == null) return [];
  const uid = userId;
  const all = await idbGetAll<CacheRecord>("blobs");
  return all.filter((r) => r.userId === uid);
}

/// Cached-track metadata for the bound user (no blob payloads).
export async function listCached(): Promise<CachedMeta[]> {
  const recs = await listRecords();
  return recs
    .map(({ blob: _blob, key: _key, userId: _uid, ...meta }) => meta)
    .sort((a, b) => a.trackId.localeCompare(b.trackId));
}

export async function getCachedMeta(
  trackId: string,
): Promise<CachedMeta | undefined> {
  const rec = await getRecord(trackId);
  if (!rec) return undefined;
  const { blob: _blob, key: _key, userId: _uid, ...meta } = rec;
  return meta;
}

/// Store a whole-file blob. Replacement semantics (upgrade path): an
/// existing record's `pinned`/`addedAt`/`lastUsed` survive, and the
/// single `put` is atomic — a failed write never removes the old blob.
/// Write-path enforcement (Decision 7): `QuotaExceededError` → evict
/// unpinned → retry once → `"quota"` on repeated failure; after a
/// successful write the cap is enforced proactively.
export async function putBlob(input: {
  trackId: string;
  quality: number;
  blob: Blob;
  meta: TrackMeta;
  pickReason: string[];
}): Promise<"ok" | "quota"> {
  if (userId == null) throw new Error("cache not initialized");
  const existing = await getRecord(input.trackId);
  const rec: CacheRecord = {
    key: cacheKey(input.trackId),
    userId,
    trackId: input.trackId,
    quality: input.quality,
    size: input.blob.size,
    pinned: existing?.pinned ?? false,
    addedAt: existing?.addedAt ?? Date.now(),
    lastUsed: existing?.lastUsed ?? 0,
    meta: input.meta,
    pickReason: input.pickReason,
    blob: input.blob,
  };
  try {
    await idbPut("blobs", rec, rec.key);
  } catch (err) {
    if (!isQuotaError(err)) throw err;
    await evictToCap();
    try {
      await idbPut("blobs", rec, rec.key);
    } catch (err2) {
      if (isQuotaError(err2)) return "quota";
      throw err2;
    }
  }
  await evictToCap();
  return "ok";
}

/// Serve a cached track to `<audio>` as an object URL (Range/seek works
/// on blobs natively — Decision 7) and stamp `lastUsed`.
export async function getBlobUrl(trackId: string): Promise<string | null> {
  const rec = await getRecord(trackId);
  if (!rec) return null;
  await idbPut("blobs", { ...rec, lastUsed: Date.now() }, rec.key);
  return URL.createObjectURL(rec.blob);
}

/// Pin/unpin (Decision 7): pinned tracks are protected from eviction.
export async function pin(trackId: string, pinned: boolean): Promise<void> {
  const rec = await getRecord(trackId);
  if (!rec) return; // nothing cached to pin (the driver downloads first)
  await idbPut("blobs", { ...rec, pinned }, rec.key);
}

// ------------------------------------------------------------- cap / eviction

export async function getCapMb(): Promise<number> {
  const setting = await idbGet<{ mb: number }>("settings", "cap");
  return setting && Number.isFinite(setting.mb)
    ? clampCapMb(setting.mb)
    : DEFAULT_CAP_MB;
}

/// User-settable cap (per device, Decision 7): clamped to the bounds,
/// persisted, and enforced immediately (a lowered cap may require
/// unpins — the caller surfaces the pinned-over-cap warning).
export async function setCapMb(mb: number): Promise<number> {
  const clamped = clampCapMb(mb);
  await idbPut("settings", { mb: clamped }, "cap");
  await evictToCap();
  return clamped;
}

/// Evict unpinned tracks until the user cache fits the cap.
export async function evictToCap(capBytesOverride?: number): Promise<void> {
  const capMb = await getCapMb();
  const capBytes = capBytesOverride ?? capMb * 1024 * 1024;
  const recs = await listRecords();
  const total = recs.reduce((sum, r) => sum + r.size, 0);
  if (total <= capBytes) return;
  const mirror = await loadQueueMirror();
  const upcoming = mirror?.upcoming.map((u) => u.trackId) ?? [];
  const candidates: EvictCandidate[] = recs.map((r) => {
    const idx = upcoming.indexOf(r.trackId);
    return {
      trackId: r.trackId,
      pinned: r.pinned,
      lastUsed: r.lastUsed,
      size: r.size,
      upcomingIndex: idx >= 0 ? idx : null,
    };
  });
  for (const victim of planEviction(candidates, total, capBytes)) {
    await idbDelete("blobs", cacheKey(victim.trackId));
  }
}

/// True when pinned tracks alone exceed the cap (Decision 7: warn and
/// require unpins — never evict pinned content).
export async function pinnedOverCap(): Promise<boolean> {
  const capMb = await getCapMb();
  const recs = await listRecords();
  const pinned = recs.filter((r) => r.pinned).reduce((s, r) => s + r.size, 0);
  return pinned > capMb * 1024 * 1024;
}

// ------------------------------------------------------ fallback setting

/// Per-device "offline fallback" setting (resilient-offline-fallback,
/// task 1.2): whether the PWA may fall back to the local cache when the
/// server is unavailable or unhealthy. Default on; disabling it keeps
/// full observability of server faults (the fallback would mask them
/// during degraded-state debugging). The setting gates failure-fallback
/// only: cache, prefetch, pin, and per-track cache-first playback are
/// unaffected.
export async function getOfflineFallback(): Promise<boolean> {
  const setting = await idbGet<{ enabled: boolean }>(
    "settings",
    "offline-fallback",
  );
  return setting?.enabled ?? true;
}

export async function setOfflineFallback(enabled: boolean): Promise<void> {
  await idbPut("settings", { enabled }, "offline-fallback");
}

// ------------------------------------------------------------- queue mirror

export async function saveQueueMirror(
  nowPlaying: string | null,
  upcoming: { trackId: string; pickReason: string[] }[],
): Promise<void> {
  if (userId == null) return;
  const mirror: QueueMirror = {
    key: "queue",
    userId,
    nowPlaying,
    upcoming,
    updatedAt: Date.now(),
  };
  await idbPut("queue", mirror, "queue");
}

export async function loadQueueMirror(): Promise<QueueMirror | undefined> {
  const mirror = await idbGet<QueueMirror>("queue", "queue");
  return mirror && mirror.userId === userId ? mirror : undefined;
}

// ---------------------------------------------------------- pending feedback

export async function addPendingEvent(ev: PendingEvent): Promise<void> {
  if (userId == null) return;
  const stored: StoredPending = { ...ev, userId };
  // The store is keyed by `eventId` (keyPath): no explicit key here.
  await idbPut("pending", stored);
}

export async function listPendingEvents(): Promise<PendingEvent[]> {
  if (userId == null) return [];
  const uid = userId;
  const events = await idbGetAll<StoredPending>("pending");
  return events
    .filter((e) => e.userId === uid)
    .map(({ userId: _uid, ...ev }) => ev)
    .sort((a, b) => a.clientTimestamp - b.clientTimestamp);
}

export async function removePendingEvent(eventId: string): Promise<void> {
  await idbDelete("pending", eventId);
}

// ----------------------------------------------------- flags / recent plays

export async function setFlag(
  trackId: string,
  flags: { liked?: boolean; disliked?: boolean },
): Promise<void> {
  if (userId == null) return;
  const key = `${userId}|${trackId}`;
  const existing =
    (await idbGet<StoredFlag>("flags", key)) ??
    ({ userId, trackId, liked: false, disliked: false } as StoredFlag);
  await idbPut("flags", { ...existing, ...flags, userId, trackId }, key);
}

export async function getFlag(
  trackId: string,
): Promise<{ liked: boolean; disliked: boolean }> {
  if (userId == null) return { liked: false, disliked: false };
  const flag = await idbGet<StoredFlag>("flags", `${userId}|${trackId}`);
  return {
    liked: flag?.liked ?? false,
    disliked: flag?.disliked ?? false,
  };
}

/// Recent-play timestamps (offline selection: "not-recently-played",
/// no immediate repeats — Decision 7).
export async function recordPlay(trackId: string): Promise<void> {
  if (userId == null) return;
  const stored: StoredPlay = { userId, trackId, lastPlayed: Date.now() };
  await idbPut("plays", stored, `${userId}|${trackId}`);
}

export async function getRecentPlays(): Promise<Map<string, number>> {
  if (userId == null) return new Map();
  const uid = userId;
  const plays = await idbGetAll<StoredPlay>("plays");
  return new Map(
    plays.filter((p) => p.userId === uid).map((p) => [p.trackId, p.lastPlayed]),
  );
}