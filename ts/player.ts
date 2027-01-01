// Audio controller + queue/feedback/stream wiring (design.md Decisions 11
// + 14; task 6.1).
//
// Online MVP playback: the queue JSON (`GET /api/me/queue`) drives a single
// `<audio>` element pointed at `/api/stream/{trackId}` (server default
// quality for now; per-track measured-throughput quality selection lands
// with task 6.3, the IndexedDB blob cache with tasks 6.4/6.5). Media
// Session integration (lock screen / headset / AVRCP) is task 6.2 below.
// The upcoming-queue list itself is a server-rendered htmx
// partial (`/ui/queue`), refreshed via body events.
//
// Feedback uses the pinned Decision 14 payload: client event UUID +
// epoch-ms client timestamp + the queue entry's `pickReason` set. Skip is
// a feedback event (the server hook evicts + promotes + refills); natural
// completion is `POST /api/me/queue/advance` (stale → 409 → refetch);
// abandoning a track mid-listen records a `partial` event (no preference
// signal).
//
// Per-track quality (task 6.3, Decision 5): download throughput is
// measured while each track loads (./quality) and the **next** track's
// stream request picks the ladder rung from that measurement.

import { selectQuality, updateMeasured } from "./quality";
import {
  addPendingEvent,
  DEFAULT_CAP_MB,
  getBlobUrl,
  getCachedMeta,
  getCapMb,
  getFlag,
  getOfflineFallback,
  getRecentPlays,
  initCache,
  listCached,
  listPendingEvents,
  loadQueueMirror,
  needsUpgrade,
  offlineSelectionOrder,
  pin,
  pinnedOverCap,
  putBlob,
  recordPlay,
  removePendingEvent,
  saveQueueMirror,
  setCapMb,
  setFlag,
  setOfflineFallback,
  UPGRADE_MIN_KBPS,
  type PendingEvent,
  type TrackMeta,
} from "./cache";

interface UpcomingItem {
  trackId: string;
  pickReason: string[];
  quality: number;
}

interface QueueResponse {
  nowPlaying: { trackId: string } | null;
  upcoming: UpcomingItem[];
  queueDepth: number;
}

/// Flattened `TrackSummary` from `GET /api/catalog/tracks/{id}`.
interface TrackDetail {
  trackId: string;
  title: string | null;
  artist: string | null;
  album: string | null;
  releaseMbid: string | null;
  /// CAA cover image id from the shared MB metadata cache (task 8.2
  /// populates it); absent until enrichment lands.
  caaId: number | null;
}

const $ = (id: string) => document.getElementById(id) as HTMLElement;

let audio: HTMLAudioElement;
let current: { trackId: string; pickReason: string[] } | null = null;
let liked = false;
let disliked = false;
let initialized = false;
/// Queue head to restore after a `previoustrack` detour (task 6.2).
let detourReturn: string | null = null;
/// Signed-in user id the IndexedDB cache is bound to (Decision 7:
/// personal cache state is per-user).
let cacheUserId: string | null = null;
/// Object URL currently serving `<audio>` from the blob cache (revoked
/// on track change).
let currentObjectUrl: string | null = null;
/// Prefetch generations: a newer queue fetch supersedes an in-flight
/// prefetch/upgrade batch.
let prefetchGen = 0;
/// Offline fallback state (task 6.5): entered when the server/queue is
/// unreachable; the queue is built from IndexedDB cache state and
/// feedback events are mirrored as pending for sync on reconnect.
let offlineMode = false;
let offlineQueue: string[] = [];
/// Deferred re-sync (drill round 1 finding, design decision 4): set
/// when the server recovers while a cached detour track is playing —
/// the track finishes (or the user skips), then the server queue
/// resumes. Cleared on offline re-entry (a re-failure voids the
/// deferral; the next recovery cycle starts fresh).
let resyncPending = false;

// ------------------------------------------------------ quality / throughput
// Task 6.3 (Decision 5): measured bytes/sec from recent track fetches;
// the next track's stream request selects its ladder rung from it.

const THROUGHPUT_KEY = "locast-throughput-bps";
/// Probe size / cap: the head of the upcoming fetch, enough to rate a
/// connection without wasting a metered data plan.
const PROBE_BYTES = 256 * 1024;
const PROBE_TIMEOUT_MS = 4000;

/// Latest measured throughput (bytes/sec), persisted so car/reload
/// sessions keep the last estimate.
let measuredBps: number | null = null;

function loadMeasured(): number | null {
  try {
    const n = Number(localStorage.getItem(THROUGHPUT_KEY));
    return Number.isFinite(n) && n > 0 ? n : null;
  } catch {
    return null;
  }
}

function persistMeasured(): void {
  try {
    if (measuredBps != null) {
      localStorage.setItem(THROUGHPUT_KEY, String(measuredBps));
    }
  } catch {
    /* storage blocked: session-only estimate */
  }
}

/// Measures download throughput (bytes/time) while the track's head
/// downloads (Decision 5). The probe Range-fetches the **same** stream URL
/// and quality the audio element is about to request, so the server's
/// single-flight cache joins both onto one transcode — the probe is
/// effectively the start of the download, not extra transcoding work.
/// A timeout/abort still yields a valid (slow) rate sample when bytes
/// arrived, which is exactly the scarcity signal the ladder needs.
async function probeThroughput(trackId: string, quality: number): Promise<void> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), PROBE_TIMEOUT_MS);
  let received = 0;
  const start = performance.now();
  try {
    const res = await fetch(
      `/api/stream/${encodeURIComponent(trackId)}?quality=${quality}`,
      { headers: { Range: `bytes=0-${PROBE_BYTES - 1}` }, signal: controller.signal },
    );
    if (res.ok && res.body) {
      const reader = res.body.getReader();
      while (received < PROBE_BYTES) {
        const { done, value } = await reader.read();
        if (done) break;
        received += value?.byteLength ?? 0;
      }
      await reader.cancel().catch(() => {});
    }
  } catch {
    /* abort/network: partial bytes still measure the rate */
  } finally {
    clearTimeout(timer);
  }
  const elapsedMs = performance.now() - start;
  if (received > 0 && elapsedMs > 0) {
    measuredBps = updateMeasured(measuredBps, (received / elapsedMs) * 1000);
    persistMeasured();
  }
}

/// `pickReason` continuity: the queue API only carries reason sets on
/// upcoming entries, so remember them per track — feedback for the
/// now-playing track uses the set it had when it was queued (Decision 14).
const knownReasons = new Map<string, string[]>();

function bodyEvent(name: string): void {
  document.body.dispatchEvent(new Event(name));
}

function setStatus(msg: string): void {
  $("player-status").textContent = msg;
}

function fmtTime(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "0:00";
  const total = Math.floor(ms / 1000);
  return `${Math.floor(total / 60)}:${String(total % 60).padStart(2, "0")}`;
}

function errMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

/// POST a mirrored feedback event and ack-clean the mirror on success.
/// Throws on a failed response — the pending mirror stays for the next
/// sync attempt (Decision 14 / task 6.5). `keepalive` lets unload-time
/// events (partial) survive page teardown.
async function postFeedbackEvent(ev: PendingEvent): Promise<void> {
  const res = await fetch("/api/me/feedback", {
    method: "POST",
    headers: { "content-type": "application/json" },
    keepalive: true,
    body: JSON.stringify(ev),
  });
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    throw new Error(data.error || `feedback ${ev.type} failed (${res.status})`);
  }
  try {
    await removePendingEvent(ev.eventId);
  } catch {
    /* best-effort ack cleanup */
  }
}

/// Pinned feedback payload (Decision 14), mirrored into IndexedDB before
/// sending: if the request fails the event survives for later sync
/// (task 6.5); the server dedupes by client UUID, so replays are
/// idempotent.
async function sendFeedback(
  type: string,
  extra: { listenedPositionMs?: number | null; durationMs?: number | null } = {},
): Promise<void> {
  if (!current) return;
  const ev: PendingEvent = {
    eventId: crypto.randomUUID(),
    clientTimestamp: Date.now(),
    trackId: current.trackId,
    type,
    listenedPositionMs: extra.listenedPositionMs ?? null,
    durationMs: extra.durationMs ?? null,
    pickReason: current.pickReason,
  };
  try {
    await addPendingEvent(ev);
  } catch {
    /* cache unavailable: online-only event */
  }
  await postFeedbackEvent(ev);
}

function updateFeedbackButtons(): void {
  const like = $("btn-like");
  const dislike = $("btn-dislike");
  like.setAttribute("aria-pressed", String(liked));
  dislike.setAttribute("aria-pressed", String(disliked));
  const enabled = current !== null;
  for (const id of ["btn-play", "btn-skip", "btn-like", "btn-dislike"]) {
    $(id).toggleAttribute("disabled", !enabled);
  }
}

/// Renders the now-playing metadata from the catalog read endpoint
/// (best-effort: playback works even when metadata is unavailable).
async function renderNowPlaying(): Promise<void> {
  updateFeedbackButtons();
  if (!current) {
    $("np-title").textContent = "nothing playing";
    $("np-artist").textContent = "";
    $("np-album").textContent = "";
    $("np-reason").replaceChildren();
    ($("seek") as HTMLInputElement).value = "0";
    $("np-time").textContent = "";
    updateMediaMetadata(null);
    clearPositionState();
    return;
  }
  let meta: TrackDetail | null = null;
  try {
    const res = await fetch(
      `/api/catalog/tracks/${encodeURIComponent(current.trackId)}`,
    );
    if (res.ok) meta = (await res.json()) as TrackDetail;
  } catch {
    /* metadata is best-effort */
  }
  if (!meta) {
    // Offline/unreachable: the cached record's metadata stands in
    // (Decision 7 mirror: title/artist/album cached with the blob).
    const cached = await getCachedMeta(current.trackId).catch(() => undefined);
    if (cached) {
      meta = {
        trackId: current.trackId,
        title: cached.meta.title,
        artist: cached.meta.artist,
        album: cached.meta.album,
        releaseMbid: null,
        caaId: null,
      };
    }
  }
  $("np-title").textContent = meta?.title || "Unknown title";
  $("np-artist").textContent = meta?.artist || "";
  $("np-album").textContent = meta?.album || "";
  const reasons = $("np-reason");
  reasons.replaceChildren();
  for (const reason of current.pickReason) {
    const span = document.createElement("span");
    span.className = "badge";
    span.textContent = reason;
    reasons.appendChild(span);
  }
  // Media Session metadata (task 6.2): track info + CAA artwork.
  updateMediaMetadata(meta);
  updatePositionState();
}

async function loadTrack(
  trackId: string,
  pickReason: string[],
  opts: { detour?: boolean } = {},
): Promise<void> {
  current = { trackId, pickReason };
  // Queue-driven loads extend the history the previoustrack rule walks;
  // detours (playing a history item) do not.
  if (!opts.detour) pushHistory(trackId);
  // Restore the user's like/dislike flags for this track (IndexedDB
  // mirror, Decision 7).
  const flag = await getFlag(trackId).catch(() => ({ liked: false, disliked: false }));
  liked = flag.liked;
  disliked = flag.disliked;
  await renderNowPlaying();
  // Cache-first (Decision 7): a cached blob plays via object URL with no
  // network; otherwise stream from the server at the quality selected
  // from measured throughput (task 6.3, Decision 5) and probe-measure.
  const cachedUrl = await getBlobUrl(trackId).catch(() => null);
  if (cachedUrl) {
    audio.src = cachedUrl;
    setStatus("");
  } else {
    const quality = selectQuality(measuredBps);
    void probeThroughput(trackId, quality);
    audio.src = `/api/stream/${encodeURIComponent(trackId)}?quality=${quality}`;
  }
  // Revoke the previous object URL only after the new src is committed.
  if (currentObjectUrl && currentObjectUrl !== audio.src) {
    URL.revokeObjectURL(currentObjectUrl);
  }
  currentObjectUrl = cachedUrl;
  audio.load();
  try {
    await audio.play();
    if (!cachedUrl) setStatus("");
  } catch {
    setStatus("Autoplay was blocked — press play to start.");
  }
  bodyEvent("refreshQueue");
}

function stopPlayback(): void {
  current = null;
  detourReturn = null;
  audio.pause();
  audio.removeAttribute("src");
  audio.load();
  if (currentObjectUrl) {
    URL.revokeObjectURL(currentObjectUrl);
    currentObjectUrl = null;
  }
  void renderNowPlaying();
}

// --------------------------------------------------------- Media Session
// design.md Decision 15 (interim): lock-screen / headset / Android Auto
// (AVRCP) presence for the audio controller. Registered handlers replace
// the browser defaults; every API is guarded so unsupported browsers keep
// the plain page controls working.

/// `previoustrack` rule (Decision 15 interim): restart the current track
/// when < 10s in, else go to the previous history item.
const PREV_RESTART_MS = 10_000;
const HISTORY_KEY = "locast-play-history";
const HISTORY_CAP = 20;

/// Tracks that became now-playing, most recent last — the history the
/// `previoustrack` rule walks. The IndexedDB mirror of recent plays lands
/// with task 6.4 and supersedes this stack.
let playHistory: string[] = [];

function loadHistory(): void {
  try {
    const raw = localStorage.getItem(HISTORY_KEY);
    const parsed: unknown = raw ? JSON.parse(raw) : [];
    playHistory = Array.isArray(parsed) ? parsed.filter((t) => typeof t === "string") : [];
  } catch {
    playHistory = [];
  }
}

function pushHistory(trackId: string): void {
  if (playHistory[playHistory.length - 1] === trackId) return;
  playHistory.push(trackId);
  if (playHistory.length > HISTORY_CAP) {
    playHistory = playHistory.slice(-HISTORY_CAP);
  }
  try {
    localStorage.setItem(HISTORY_KEY, JSON.stringify(playHistory));
  } catch {
    /* storage blocked/full: history stays session-only */
  }
}

/// The history item before the current one, or null when there is none.
function previousHistoryItem(): string | null {
  if (playHistory.length < 2) return null;
  const prev = playHistory[playHistory.length - 2];
  return prev && (!current || prev !== current.trackId) ? prev : null;
}

function mediaSession(): MediaSession | null {
  return "mediaSession" in navigator ? navigator.mediaSession : null;
}

/// Cover Art Archive artwork for Media Session metadata (task 6.2): the
/// enriched CAA image id (task 8.2) when present, else the release's
/// front-cover redirect. No MB data → no artwork (track info still shows).
function coverArtwork(meta: TrackDetail | null): MediaImage[] {
  if (!meta?.releaseMbid) return [];
  const release = encodeURIComponent(meta.releaseMbid);
  const src =
    meta.caaId != null
      ? `https://coverartarchive.org/release/${release}/${meta.caaId}-500.jpg`
      : `https://coverartarchive.org/release/${release}/front-500.jpg`;
  return [{ src, sizes: "500x500", type: "image/jpeg" }];
}

function updateMediaMetadata(meta: TrackDetail | null): void {
  const ms = mediaSession();
  if (!ms || typeof MediaMetadata === "undefined") return;
  ms.metadata = meta
    ? new MediaMetadata({
        title: meta.title || "Locast",
        artist: meta.artist || "",
        album: meta.album || "",
        artwork: coverArtwork(meta),
      })
    : null;
}

/// Head-unit progress bars (Decision 15 interim): feed setPositionState
/// continuously from the audio element's timeupdate/metadata events.
function clearPositionState(): void {
  const ms = mediaSession();
  if (!ms) return;
  try {
    // Zero-duration state: head units show no progress for the idle
    // transport (the spec has no portable "clear" call).
    ms.setPositionState({ duration: 0, playbackRate: 1, position: 0 });
  } catch {
    /* unsupported: ignore */
  }
}

function updatePositionState(): void {
  const ms = mediaSession();
  if (!ms) return;
  if (!current || !Number.isFinite(audio.duration) || audio.duration <= 0) {
    clearPositionState();
    return;
  }
  try {
    ms.setPositionState({
      duration: audio.duration,
      playbackRate: audio.playbackRate,
      position: Math.min(audio.currentTime, audio.duration),
    });
  } catch {
    /* position/duration mismatch: skip this frame */
  }
}

function updatePlaybackState(): void {
  const ms = mediaSession();
  if (!ms) return;
  ms.playbackState = !audio.paused && !audio.ended ? "playing" : "paused";
}

/// `previoustrack` (Decision 15 interim rule). The detour plays the
/// previous history item without touching server queue state; when it
/// ends, `onEnded` restores the queue head via a fresh queue fetch.
/// Offline, only cached history items are playable (Decision 7).
async function onPrevious(): Promise<void> {
  if (audio.currentTime * 1000 < PREV_RESTART_MS) {
    audio.currentTime = 0;
    audio.play().catch(() => setStatus("Playback failed."));
    return;
  }
  const prev = previousHistoryItem();
  if (!prev) return; // nothing before this track in history
  if (offlineMode) {
    const cached = await getCachedMeta(prev).catch(() => undefined);
    if (!cached) return;
  }
  detourReturn = current ? current.trackId : null;
  void loadTrack(prev, knownReasons.get(prev) ?? [], { detour: true });
}

function setupMediaSession(): void {
  const ms = mediaSession();
  if (!ms) return;
  // Mandatory handlers (Decision 15 interim): registered handlers replace
  // the defaults.
  ms.setActionHandler("play", () => {
    audio.play().catch(() => setStatus("Playback failed."));
  });
  ms.setActionHandler("pause", () => audio.pause());
  // Hardware "next" is a user interruption → skip semantics (position
  // context recorded; a late skip is a neutral signal — Decision 6).
  ms.setActionHandler("nexttrack", () => void onSkip());
  ms.setActionHandler("previoustrack", () => onPrevious());
  ms.setActionHandler("stop", () => {
    audio.pause();
    audio.currentTime = 0;
    clearPositionState();
  });
  // Focus loss / navigation interruptions (Decision 15 interim): reflect
  // the interrupted transport in playbackState; the `play` handler above
  // resumes playback when the user asks for it.
  window.addEventListener("pagehide", () => {
    const m = mediaSession();
    if (m && !audio.paused) m.playbackState = "paused";
  });
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") updatePlaybackState();
  });
}

/// Fetch the queue JSON; surfaces 401/errors and returns null. A
/// network-level failure (offline/unreachable server) or a server error
/// (5xx) enters offline mode (task 6.5; resilient-offline-fallback task
/// 1.1 — the probe semantics of the queue endpoint itself) instead of
/// just reporting the error, unless the per-device setting disables
/// fallback (then the honest status stands).
async function fetchQueue(): Promise<QueueResponse | null> {
  try {
    const res = await fetch("/api/me/queue");
    if (res.status === 401) {
      bodyEvent("locast:unauthenticated");
      return null;
    }
    if (!res.ok) {
      // 5xx: the server is reachable but failing — an unhealthy probe
      // result (resilient-offline-fallback task 1.1).
      if (res.status >= 500 && (await tryEnterFallback())) return null;
      throw new Error(`queue fetch failed (${res.status})`);
    }
    return (await res.json()) as QueueResponse;
  } catch (err) {
    // fetch() rejects with TypeError on network-level failures; HTTP
    // errors (thrown above as Error) mean the server is reachable.
    if (err instanceof TypeError || !navigator.onLine) {
      if (await tryEnterFallback()) return null;
    }
    setStatus(`Queue unavailable: ${errMessage(err)}`);
    return null;
  }
}

/// Refetch the queue JSON and follow the now-playing head. The htmx
/// fragment re-renders separately via the `refreshQueue` body event.
export async function refresh(): Promise<void> {
  const q = await fetchQueue();
  if (!q) return;
  for (const item of q.upcoming) {
    knownReasons.set(item.trackId, item.pickReason);
  }
  // IndexedDB mirror (Decision 7): queue order + pick reasons for the
  // offline builder (task 6.5), and prefetch scheduling for upcoming.
  void saveQueueMirror(
    q.nowPlaying?.trackId ?? null,
    q.upcoming.map((u) => ({ trackId: u.trackId, pickReason: u.pickReason })),
  ).catch(() => {});
  void schedulePrefetch(q.upcoming);
  const np = q.nowPlaying;
  if (!np) {
    if (current) stopPlayback();
    bodyEvent("refreshQueue");
    setStatus("Queue is empty — the catalog may need more tracks.");
    return;
  }
  if (current && current.trackId === np.trackId) {
    bodyEvent("refreshQueue");
    return;
  }
  await loadTrack(np.trackId, knownReasons.get(np.trackId) ?? []);
}

/// Natural completion: advance records the completed play and promotes the
/// next track; a stale advance (409, e.g. from a second device) refetches.
async function onEnded(): Promise<void> {
  if (!current) return;
  // Offline: continue from the cached queue (task 6.5); completed plays
  // are not recorded server-side while offline — see offlineAdvance.
  if (offlineMode) {
    offlineAdvance();
    return;
  }
  // Deferred re-sync boundary (design decision 4): the detour track
  // finished — resume the server queue. The detour completion is not
  // posted to the server (the track sits outside the server queue),
  // matching offline semantics: no advance POST here.
  if (resyncPending) {
    resyncPending = false;
    detourReturn = null;
    await refresh();
    return;
  }
  // A `previoustrack` detour ended: restore the queue head (server queue
  // state was untouched during the detour).
  if (detourReturn !== null) {
    detourReturn = null;
    const q = await fetchQueue();
    if (!q) return;
    bodyEvent("refreshQueue");
    if (q.nowPlaying) {
      await loadTrack(
        q.nowPlaying.trackId,
        knownReasons.get(q.nowPlaying.trackId) ?? [],
      );
    } else {
      stopPlayback();
      setStatus("Queue is empty — the catalog may need more tracks.");
    }
    return;
  }
  const trackId = current.trackId;
  try {
    const res = await fetch("/api/me/queue/advance", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        eventId: crypto.randomUUID(),
        clientTimestamp: Date.now(),
        trackId,
      }),
    });
    if (res.status === 409) {
      await refresh();
      return;
    }
    if (!res.ok) {
      const data = await res.json().catch(() => ({}));
      throw new Error(data.error || `advance failed (${res.status})`);
    }
    const data = (await res.json()) as {
      nowPlaying: { trackId: string } | null;
    };
    // Recent-play mirror (Decision 7): a completed play counts for
    // offline "not-recently-played" selection.
    void recordPlay(trackId).catch(() => {});
    bodyEvent("refreshQueue");
    if (data.nowPlaying) {
      await loadTrack(data.nowPlaying.trackId, knownReasons.get(data.nowPlaying.trackId) ?? []);
    } else {
      stopPlayback();
      setStatus("Queue is empty — the catalog may need more tracks.");
    }
  } catch (err) {
    // Resilient fallback (resilient-offline-fallback task 1.1): the
    // advance failed while online — probe before halting. The
    // completion is not recorded server-side (matching offline
    // semantics); the finished track must not hold the floor.
    const probe = await probeServerHealth();
    if (probe === "unauthenticated") return;
    if (probe === "offline" && (await tryEnterFallback({ advance: true }))) {
      return; // fallback engaged; the offline head takes over
    }
    // Healthy server (or fallback disabled): the completion may have
    // been processed late (response timeout) — refresh once to follow
    // the head; an unchanged head keeps the honest status.
    setStatus(`Advance failed: ${errMessage(err)}`);
    await refresh();
  }
}

/// Skip: a pinned feedback event with listen context. The server hook
/// evicts the track, promotes the next and refills the tail, so a refetch
/// lands on the new head.
async function onSkip(): Promise<void> {
  if (!current) return;
  // Deferred re-sync boundary (design decision 4): the user skipped
  // the detour track — it sits outside the server queue, so no skip
  // feedback is posted for it; resume the server queue instead.
  if (resyncPending) {
    resyncPending = false;
    detourReturn = null;
    await refresh();
    return;
  }
  const trackId = current.trackId;
  const positionMs = Math.floor(audio.currentTime * 1000);
  const durationMs = Number.isFinite(audio.duration)
    ? Math.floor(audio.duration * 1000)
    : null;
  // Built inline (not via sendFeedback) so the failure path converges
  // without re-mirroring: the pending mirror written here is the single
  // record of this skip (resilient-offline-fallback task 1.1 — a retry
  // POST would keep one UUID, never double-skip on flush).
  const ev: PendingEvent = {
    eventId: crypto.randomUUID(),
    clientTimestamp: Date.now(),
    trackId,
    type: "skip",
    listenedPositionMs: positionMs,
    durationMs,
    pickReason: current.pickReason,
  };
  try {
    await addPendingEvent(ev).catch(() => {
      /* cache unavailable: online-only event */
    });
    await postFeedbackEvent(ev);
  } catch (err) {
    if (offlineMode) {
      // Already offline: the event is mirrored as pending for sync
      // (task 6.5); continue with the cached queue.
    } else {
      // Resilient fallback (resilient-offline-fallback task 1.1): the
      // skip failed while online — probe the server before halting.
      // The event is already mirrored as pending; it syncs on recovery.
      const probe = await probeServerHealth();
      if (probe === "unauthenticated") return;
      if (probe === "offline" && (await tryEnterFallback({ advance: true }))) {
        // Fallback engaged and the skip intent yielded the floor to the
        // offline head; playback continues from cache.
        return;
      }
      // Healthy server (or fallback disabled): the skip is mirrored but
      // unconfirmed — refresh once; a late-processed skip lands on the
      // new head, an unchanged head keeps the honest status.
      setStatus(`Skip failed: ${errMessage(err)}`);
      await refresh();
      return;
    }
  }
  // Recent-play mirror (Decision 7): offline selection avoids tracks
  // just played/skipped.
  void recordPlay(trackId).catch(() => {});
  if (offlineMode) {
    offlineAdvance();
    return;
  }
  await refresh();
}

async function onLike(): Promise<void> {
  if (!current) return;
  const trackId = current.trackId;
  const next = !liked;
  try {
    await sendFeedback(next ? "like" : "like_removed");
  } catch (err) {
    if (!offlineMode) {
      setStatus(`Like failed: ${errMessage(err)}`);
      return;
    }
    // Offline: the event is queued as pending for sync (task 6.5);
    // reflect the intent locally regardless.
  }
  liked = next;
  void setFlag(trackId, { liked: next }).catch(() => {});
  updateFeedbackButtons();
  const base = next ? "Liked." : "Like removed.";
  setStatus(offlineMode ? `${base} Queued for sync.` : base);
}

async function onDislike(): Promise<void> {
  if (!current) return;
  const trackId = current.trackId;
  const next = !disliked;
  try {
    await sendFeedback(next ? "dislike" : "dislike_removed");
  } catch (err) {
    if (!offlineMode) {
      setStatus(`Dislike failed: ${errMessage(err)}`);
      return;
    }
    // Offline: the event is queued as pending for sync (task 6.5).
  }
  disliked = next;
  void setFlag(trackId, { disliked: next }).catch(() => {});
  updateFeedbackButtons();
  // Dislike evicts the track from upcoming (head stays stable); the
  // fragment refresh shows the recomputed tail.
  bodyEvent("refreshQueue");
  const base = next
    ? "Disliked — it will be excluded."
    : "Dislike removed.";
  setStatus(offlineMode ? `${base} Queued for sync.` : base);
}

// ------------------------------------------------------------ cache driver
// Task 6.4 (Decision 7): prefetch, upgrade, pin/cap UI support. All
// network downloads are best-effort — playback never waits for them.

function cacheEvent(clearError = false): void {
  if (clearError) $("cache-error").textContent = "";
  bodyEvent("locast:cache-changed");
}

/// Distinct "device storage critically low" state (Decision 7): repeated
/// quota failures under the app cap — guidance to free space or unpin,
/// never a silent playback failure.
function cacheQuotaError(): void {
  $("cache-error").textContent =
    "Device storage critically low — free space or unpin tracks to continue caching.";
  cacheEvent();
}

async function downloadTrack(trackId: string, quality: number): Promise<Blob> {
  const res = await fetch(
    `/api/stream/${encodeURIComponent(trackId)}?quality=${quality}`,
  );
  if (!res.ok) throw new Error(`download failed (${res.status})`);
  return await res.blob();
}

/// Catalog metadata for a cached record (best-effort; nulls degrade
/// gracefully in the offline queue display).
async function fetchTrackMeta(trackId: string): Promise<TrackMeta> {
  try {
    const res = await fetch(`/api/catalog/tracks/${encodeURIComponent(trackId)}`);
    if (!res.ok) return { title: null, artist: null, album: null };
    const detail = (await res.json()) as TrackDetail;
    return { title: detail.title, artist: detail.artist, album: detail.album };
  } catch {
    return { title: null, artist: null, album: null };
  }
}

/// Auto-prefetch the next 5 upcoming tracks at the client-selected
/// quality (Decision 7), sequentially with a generation guard: a newer
/// queue fetch supersedes an in-flight batch. Already-cached tracks are
/// skipped (the upgrade pass handles the >= 192 kbps floor).
async function schedulePrefetch(upcoming: UpcomingItem[]): Promise<void> {
  const gen = ++prefetchGen;
  const selected = selectQuality(measuredBps);
  for (const item of upcoming.slice(0, 5)) {
    if (gen !== prefetchGen) return;
    try {
      const existing = await getCachedMeta(item.trackId);
      if (existing) continue;
      const blob = await downloadTrack(item.trackId, selected);
      if (gen !== prefetchGen) return;
      const meta = await fetchTrackMeta(item.trackId);
      const res = await putBlob({
        trackId: item.trackId,
        quality: selected,
        blob,
        meta,
        pickReason: item.pickReason,
      });
      if (res === "quota") {
        cacheQuotaError();
        return;
      }
      cacheEvent(true);
    } catch {
      /* best-effort: skip this track, keep prefetching */
    }
  }
  if (gen === prefetchGen) await runUpgradePass(upcoming);
  cacheEvent();
}

/// Background quality upgrade (Decision 7): raise upcoming cached tracks
/// below the floor to >= 192 kbps — only when measured traffic allows,
/// downloading the new blob first and replacing only after success (the
/// atomic `putBlob`), never downgrading, keeping the existing track on
/// failure or quota errors.
async function runUpgradePass(upcoming: UpcomingItem[]): Promise<void> {
  const selected = selectQuality(measuredBps);
  if (selected < UPGRADE_MIN_KBPS) return; // scarce traffic: leave as-is
  const ids = upcoming.map((u) => u.trackId);
  const recs = await listCached().catch(() => []);
  for (const rec of recs) {
    if (!needsUpgrade(rec, ids)) continue;
    try {
      const blob = await downloadTrack(rec.trackId, UPGRADE_MIN_KBPS);
      const res = await putBlob({
        trackId: rec.trackId,
        quality: UPGRADE_MIN_KBPS,
        blob,
        meta: rec.meta,
        pickReason: rec.pickReason,
      });
      if (res === "quota") {
        cacheQuotaError();
        return;
      }
      cacheEvent(true);
    } catch {
      /* failure/quota: keep the existing cached track (Decision 7) */
    }
  }
}

// ------------------------------------------------------- offline fallback
// Task 6.5 (Decision 7): when the server/next track is unreachable,
// htmx network swaps are disabled (main.ts guards `htmx:configRequest`),
// the queue is built from IndexedDB cache state, and feedback events are
// mirrored as pending for sync on reconnect.
//
// Resilient fallback (resilient-offline-fallback task 1.1): entry is no
// longer limited to network-level failure — every online playback-path
// failure (stream error, skip-feedback failure, advance failure,
// queue-fetch HTTP error) converges on the server-health probe, so a
// reachable-but-failing server (503/504 window) also falls back to the
// cached queue instead of halting. The per-device setting (task 1.2)
// gates entry on every trigger: disabled = classic halt with honest
// statuses, keeping degraded debugging observable.

/// Whether failure-fallback may engage (per-device setting, default on;
/// resilient-offline-fallback task 1.2). Loaded at init; the settings UI
/// toggle writes it.
let fallbackEnabled = true;

/// Server-health probe (resilient-offline-fallback task 1.1): failure
/// paths converge here. The queue endpoint answers healthy (reachable
/// and answering), offline (network error or server error — 5xx), or
/// unauthenticated (401 — the auth-flow event already fired; never
/// offline).
type ProbeResult = "healthy" | "offline" | "unauthenticated";
async function probeServerHealth(): Promise<ProbeResult> {
  try {
    const res = await fetch("/api/me/queue");
    if (res.status === 401) {
      bodyEvent("locast:unauthenticated");
      return "unauthenticated";
    }
    return res.status >= 500 ? "offline" : "healthy";
  } catch {
    return "offline";
  }
}

/// Enter the cached-queue fallback when enabled. Returns whether the
/// fallback engaged — false means the setting disables it and the
/// caller surfaces the honest error instead (debugging observability:
/// fallback never masks a server fault while disabled). `advance`: the
/// current track yields the floor — the offline head starts even when
/// the current track is cached (the skip/advance failure paths and an
/// ended track must not sit on it).
async function tryEnterFallback(
  opts: { advance?: boolean } = {},
): Promise<boolean> {
  if (!fallbackEnabled) return false;
  await enterOfflineMode(opts);
  return true;
}

export function isOffline(): boolean {
  return offlineMode || !navigator.onLine;
}

/// Offline selection order (Decision 7 / task 6.5): see
/// [`offlineSelectionOrder`](./cache) for the pinned → prefetched-
/// upcoming → liked/not-recently-played rules; this gathers the mirror
/// inputs (cached records, queue mirror, flags, recent plays).
async function buildOfflineQueue(exclude: string | null): Promise<string[]> {
  const recs = await listCached().catch(() => []);
  if (recs.length === 0) return [];
  const mirror = await loadQueueMirror().catch(() => undefined);
  const upcoming = (mirror?.upcoming ?? []).map((u) => u.trackId);
  const plays = await getRecentPlays().catch(() => new Map<string, number>());
  const flags = new Map(
    await Promise.all(
      recs.map(async (r) => [r.trackId, await getFlag(r.trackId)] as const),
    ),
  );
  return offlineSelectionOrder(recs, upcoming, flags, plays, exclude);
}

/// Enter offline mode: build the cached queue and keep playback going.
/// Idempotent — repeated network failures don't rebuild mid-flow.
/// `advance`: the current track yields the floor (resilient-offline-
/// fallback) — the offline head starts even when the current track is
/// cached, so a skip/advance failure or an ended track never sits on it.
async function enterOfflineMode(opts: { advance?: boolean } = {}): Promise<void> {
  if (offlineMode) return;
  const advance = opts.advance === true;
  resyncPending = false; // a re-failure voids the deferred re-sync
  offlineMode = true;
  document.body.dispatchEvent(new Event("locast:offline"));
  offlineQueue = await buildOfflineQueue(current?.trackId ?? null);
  // A currently-playing cached track continues untouched; otherwise
  // start from the offline head. With `advance`, the current track
  // yields regardless (it failed, was skipped, or ended).
  const currentCached =
    !advance &&
    current != null &&
    (await getCachedMeta(current.trackId).catch(() => undefined)) != null;
  let resumed = currentCached;
  if (!currentCached && offlineQueue.length > 0) {
    const next = offlineQueue.shift() ?? null;
    if (next != null) {
      await loadTrack(next, knownReasons.get(next) ?? [], { detour: true });
      resumed = true;
    }
  }
  setStatus(
    (advance ? resumed : current != null) || offlineQueue.length > 0
      ? "Offline — playing from cache."
      : "Offline — no cached tracks available.",
  );
  bodyEvent("locast:cache-changed");
  startRecoveryProbe();
}

/// Leave offline mode (reconnect): sync pending feedback, then resume
/// the server queue. htmx swaps re-enable via the `isOffline()` guard.
async function exitOfflineMode(): Promise<void> {
  if (!offlineMode) return;
  stopRecoveryProbe();
  offlineMode = false;
  offlineQueue = [];
  document.body.dispatchEvent(new Event("locast:online"));
  await flushPendingFeedback();
  // Deferred re-sync (drill round 1 finding, design decision 4):
  // re-syncing immediately rips the current detour track mid-play.
  // Keep playing it to its natural boundary (end or skip), then
  // resume the server queue.
  if (current == null) {
    await refresh();
    return;
  }
  resyncPending = true;
  setStatus("Server recovered — resuming the server queue after this track.");
  // Refresh the queue panel now (htmx is allowed again): the server
  // queue is live even though playback continues on the detour track
  // until its boundary. Without this the panel would keep the
  // pre-outage snapshot (htmx-blocked during the outage) for the whole
  // deferral window.
  bodyEvent("refreshQueue");
}

/// Recovery probe (resilient-offline-fallback): offline entry can now
/// happen while the device network is up (server-side outage), where
/// the browser's `online` event never fires. A bounded poll (one queue
/// fetch per interval while offline) detects server recovery and exits
/// via the same reconnect path; the `online` listener stays for the
/// faster device-network recovery. A non-5xx answer — including 401 —
/// counts as recovered: exitOfflineMode's refresh routes a dead
/// session to the auth flow.
const RECOVERY_PROBE_INTERVAL_MS = 30_000;
let recoveryTimer: ReturnType<typeof setInterval> | undefined;

export async function recheckServerRecovery(): Promise<void> {
  if (!offlineMode) return;
  try {
    const res = await fetch("/api/me/queue");
    if (res.status < 500) await exitOfflineMode();
  } catch {
    /* still down: stay offline */
  }
}

function startRecoveryProbe(): void {
  if (recoveryTimer !== undefined) return;
  recoveryTimer = setInterval(() => void recheckServerRecovery(), RECOVERY_PROBE_INTERVAL_MS);
}

function stopRecoveryProbe(): void {
  if (recoveryTimer !== undefined) {
    clearInterval(recoveryTimer);
    recoveryTimer = undefined;
  }
}

/// Continue offline playback: the head is the next cached pick (the
/// finished track was excluded when the queue was built). Completed
/// plays are not recorded server-side while offline — the pinned
/// Decision 14 payload has no completion event; skip/like/dislike/
/// partial events are mirrored as pending and sync on reconnect.
function offlineAdvance(): void {
  detourReturn = null;
  const next = offlineQueue.shift() ?? null;
  if (next != null) {
    void loadTrack(next, knownReasons.get(next) ?? [], { detour: true });
  } else {
    stopPlayback();
    setStatus("Offline — no more cached tracks.");
  }
}

/// Sync pending feedback events after reconnect (Decision 7 / task
/// 6.5): the server dedupes by client UUID, so replays are idempotent.
/// Events are removed on a successful response; a dead session (401)
/// or a dropped network keeps them for later.
async function flushPendingFeedback(): Promise<void> {
  let pending: PendingEvent[];
  try {
    pending = await listPendingEvents();
  } catch {
    return;
  }
  for (const ev of pending) {
    try {
      const res = await fetch("/api/me/feedback", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(ev),
      });
      if (res.ok) {
        await removePendingEvent(ev.eventId);
      } else if (res.status === 400) {
        // Permanently invalid (unknown track/type): drop it.
        await removePendingEvent(ev.eventId);
      } else if (res.status === 401) {
        return; // session gone: keep pending for the next login
      } else {
        break; // rate limit / server error: retry later, keep order
      }
    } catch {
      return; // network dropped again
    }
  }
}

const PERSIST_KEY = "locast-persist-requested";

/// Decision 7: request persistent storage after an engagement signal
/// (first pin / installed-PWA launch); log the result and surface an
/// advisory when the browser declines (denials are not remembered — a
/// later pin can re-request).
function requestPersistenceOnce(): void {
  try {
    if (localStorage.getItem(PERSIST_KEY)) return;
    localStorage.setItem(PERSIST_KEY, "1");
  } catch {
    /* storage blocked: request anyway */
  }
  if (!navigator.storage?.persist) return;
  navigator.storage
    .persist()
    .then((granted) => {
      console.debug("[locast] storage persist:", granted);
      if (!granted) bodyEvent("locast:persist-declined");
    })
    .catch(() => {});
}

/// Pin/unpin the now-playing track. Pinning an uncached track downloads
/// it first at the selected quality, then pins (Decision 7: pin-protected
/// eviction).
export async function togglePinCurrent(): Promise<void> {
  if (!current) return;
  const trackId = current.trackId;
  try {
    const meta = await getCachedMeta(trackId);
    if (meta) {
      await pin(trackId, !meta.pinned);
      setStatus(meta.pinned ? "Unpinned." : "Pinned — protected from cache eviction.");
      if (!meta.pinned) requestPersistenceOnce();
      cacheEvent(true);
      return;
    }
    setStatus("Pinning — downloading the track…");
    const quality = selectQuality(measuredBps);
    const blob = await downloadTrack(trackId, quality);
    const detail = await fetchTrackMeta(trackId);
    const res = await putBlob({
      trackId,
      quality,
      blob,
      meta: detail,
      pickReason: current.pickReason,
    });
    if (res === "quota") {
      cacheQuotaError();
      setStatus("");
      return;
    }
    await pin(trackId, true);
    setStatus("Pinned — protected from cache eviction.");
    requestPersistenceOnce();
    cacheEvent(true);
  } catch (err) {
    setStatus(`Pin failed: ${errMessage(err)}`);
  }
}

/// Whether the now-playing track is cached and pinned (pin button label).
export async function currentPinned(): Promise<boolean> {
  if (!current) return false;
  const meta = await getCachedMeta(current.trackId).catch(() => undefined);
  return meta?.pinned ?? false;
}

export function hasCurrent(): boolean {
  return current !== null;
}

export async function cacheCapMb(): Promise<number> {
  return getCapMb().catch(() => DEFAULT_CAP_MB);
}

/// Whether failure-fallback is enabled (per-device setting;
/// resilient-offline-fallback task 1.2).
export async function offlineFallbackEnabled(): Promise<boolean> {
  return getOfflineFallback();
}

/// User-settable failure-fallback toggle (per-device, default on):
/// gates entry to offline mode on every trigger — the cache itself
/// (prefetch, pin, per-track cache-first playback) is unaffected.
export async function setOfflineFallbackEnabled(enabled: boolean): Promise<void> {
  await setOfflineFallback(enabled);
  fallbackEnabled = enabled;
}

/// User-settable cap (Decision 7): clamp + persist + enforce; warn when
/// pinned total exceeds the new cap (unpins required — never auto-evict
/// pinned content).
export async function applyCapMb(mb: number): Promise<number> {
  const applied = await setCapMb(mb);
  if (await pinnedOverCap().catch(() => false)) {
    $("cache-error").textContent =
      "Cap is below your pinned total — unpin tracks to fit the cap.";
  } else {
    $("cache-error").textContent = "";
  }
  cacheEvent();
  return applied;
}

export interface CacheSummary {
  cached: number;
  bytes: number;
  pinned: number;
  capMb: number;
}

export async function cacheSummary(): Promise<CacheSummary> {
  const [recs, capMb] = await Promise.all([
    listCached().catch(() => []),
    getCapMb().catch(() => DEFAULT_CAP_MB),
  ]);
  return {
    cached: recs.length,
    bytes: recs.reduce((sum, r) => sum + r.size, 0),
    pinned: recs.filter((r) => r.pinned).length,
    capMb,
  };
}

export async function init(user: { userId: string }): Promise<void> {
  if (initialized) {
    // Re-login as a different user rebinds the per-user cache (Decision
    // 7: personal state never crosses identities).
    if (cacheUserId !== user.userId) {
      cacheUserId = user.userId;
      try {
        await initCache(user.userId);
      } catch {
        /* keep online-only playback */
      }
    }
    void refresh();
    return;
  }
  initialized = true;
  audio = $("audio") as HTMLAudioElement;
  cacheUserId = user.userId;
  loadHistory();
  measuredBps = loadMeasured();
  setupMediaSession();

  $("btn-play").addEventListener("click", () => {
    if (audio.paused) {
      audio.play().catch(() => setStatus("Playback failed."));
    } else {
      audio.pause();
    }
  });
  $("btn-skip").addEventListener("click", () => void onSkip());
  $("btn-like").addEventListener("click", () => void onLike());
  $("btn-dislike").addEventListener("click", () => void onDislike());

  audio.addEventListener("play", () => {
    $("btn-play").textContent = "Pause";
    updatePlaybackState();
  });
  audio.addEventListener("pause", () => {
    $("btn-play").textContent = "Play";
    updatePlaybackState();
  });
  audio.addEventListener("ended", () => void onEnded());
  audio.addEventListener("error", () => {
    if (!audio.src) return;
    if (offlineMode) {
      // An offline track failed: continue with the cached queue.
      offlineAdvance();
      return;
    }
    // Resilient fallback (resilient-offline-fallback task 1.1): every
    // online playback failure converges on the server-health probe.
    // During a library outage a cold rung answers 503 (degraded-mode-
    // caching, design Decision 7) — a healthy server keeps the server
    // skip path (its degraded replans + warm set are what solve the
    // outage); an unreachable/failing server can neither skip nor
    // advance, so the cached-queue fallback takes over (gated by the
    // per-device setting; off = classic halt with honest statuses).
    setStatus("Stream unavailable — skipping to the next track.");
    void (async () => {
      const probe = await probeServerHealth();
      if (probe === "unauthenticated") return;
      if (probe === "offline" && (await tryEnterFallback({ advance: true }))) {
        return; // fallback engaged; it continues playback from cache
      }
      // Healthy server (or fallback disabled): skip is the existing
      // advance primitive — the server hook evicts, promotes and
      // refills, and that refill is what lets degraded-mode planning
      // replace the unplayable entry.
      void onSkip();
    })();
  });
  // Continuous setPositionState feed for head-unit progress bars
  // (Decision 15 interim): timeupdate plus the metadata events.
  audio.addEventListener("loadedmetadata", () => updatePositionState());
  audio.addEventListener("durationchange", () => updatePositionState());
  audio.addEventListener("timeupdate", () => {
    updatePositionState();
    const duration = Number.isFinite(audio.duration) ? audio.duration : 0;
    if (duration <= 0) return;
    const seek = $("seek") as HTMLInputElement;
    seek.max = String(Math.floor(duration));
    // While scrubbing, the user's finger owns the slider position.
    if (!scrubbing) {
      seek.value = String(Math.floor(audio.currentTime));
    }
    $("np-time").textContent = `${fmtTime(audio.currentTime * 1000)} / ${fmtTime(duration * 1000)}`;
  });
  // Scrubbing: dragging fires `input` on every movement; seeking the
  // decoder per movement produces garbled audio (real-listening report).
  // Mute while scrubbing, throttle live seeks, and commit the final
  // position on release. `timeupdate` must not fight the drag either.
  let scrubbing = false;
  let scrubTimer: number | undefined;
  let lastScrubSeek = 0;
  const seekEl = $("seek") as HTMLInputElement;
  seekEl.addEventListener("input", () => {
    if (!Number.isFinite(audio.duration)) return;
    scrubbing = true;
    if (!audio.paused) audio.muted = true;
    const apply = () => {
      lastScrubSeek = performance.now();
      audio.currentTime = Number(seekEl.value);
    };
    if (performance.now() - lastScrubSeek > 150) {
      apply();
    } else {
      window.clearTimeout(scrubTimer);
      scrubTimer = window.setTimeout(apply, 150);
    }
  });
  const endScrub = () => {
    if (!scrubbing) return;
    scrubbing = false;
    window.clearTimeout(scrubTimer);
    if (Number.isFinite(audio.duration)) {
      audio.currentTime = Number(seekEl.value);
    }
    audio.muted = false;
  };
  seekEl.addEventListener("change", endScrub);
  seekEl.addEventListener("pointerup", endScrub);
  seekEl.addEventListener("pointercancel", endScrub);

  // Abandoned mid-track listen → `partial` event (recorded in play_history
  // with the position; contributes no preference signal — Decision 14).
  // Mirrored into IndexedDB first (Decision 7): if the keepalive delivery
  // fails during offline teardown the event survives for later sync
  // (task 6.5); server-side UUID dedupe makes replays idempotent.
  window.addEventListener("pagehide", () => {
    if (!current || audio.ended || audio.currentTime <= 0) return;
    const durationMs = Number.isFinite(audio.duration)
      ? Math.floor(audio.duration * 1000)
      : null;
    const ev: PendingEvent = {
      eventId: crypto.randomUUID(),
      clientTimestamp: Date.now(),
      trackId: current.trackId,
      type: "partial",
      listenedPositionMs: Math.floor(audio.currentTime * 1000),
      durationMs,
      pickReason: current.pickReason,
    };
    void addPendingEvent(ev).catch(() => {});
    void fetch("/api/me/feedback", {
      method: "POST",
      headers: { "content-type": "application/json" },
      keepalive: true,
      body: JSON.stringify(ev),
    });
  });

  // Bind the IndexedDB cache (task 6.4); playback keeps working without
  // it (online-only).
  try {
    await initCache(user.userId);
  } catch {
    /* cache unavailable: online-only playback */
  }

  // Per-device fallback setting (resilient-offline-fallback task 1.2):
  // default on; load failure (cache unavailable) keeps the default.
  fallbackEnabled = await getOfflineFallback().catch(() => true);

  // Offline fallback (task 6.5): reconnect syncs pending feedback and
  // resumes the server queue; events queued by a previous session sync
  // once, too. The OS "offline" event flips the player into cached-queue
  // mode immediately (device tests: cutting WiFi mid-playback must not
  // leave feedback reporting "failed" while it is actually queued).
  window.addEventListener("offline", () => void enterOfflineMode());
  window.addEventListener("online", () => void exitOfflineMode());
  void flushPendingFeedback();
  void refresh();
}