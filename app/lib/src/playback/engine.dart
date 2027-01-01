// Queue/playback engine (android-app tasks 3.1/4.1/5.1; mirrors
// ts/player.ts — design Decisions 4/5/7/14/15). The engine owns queue
// head-following, natural completion (advance), skip (feedback event
// with listen context), like/dislike toggles, the previoustrack detour
// rule, the measured-throughput quality ladder, the cache-first
// playback path and the resilient offline fallback (probe convergence
// over the four playback-path failures, cached-queue entry with the
// selection order, deferred re-sync at the natural boundary, pending-
// feedback flush on recovery, per-device disable toggle).
//
// Everything platform-facing sits behind interfaces ([QueueApi],
// [AudioBackend], [ThroughputProber]) so the advance/feedback/pending
// and fallback logic the tasks gate on runs as plain dart tests.

import 'dart:async';

import 'package:flutter/foundation.dart';

import '../net/locast_client.dart';
import 'audio_cache.dart';
import 'feedback.dart';
import 'history.dart';
import 'prefetch.dart';
import 'quality.dart';

/// One upcoming queue entry (ts/player.ts `UpcomingItem`).
class UpcomingItem {
  final String trackId;
  final List<String> pickReason;

  UpcomingItem(this.trackId, this.pickReason);

  factory UpcomingItem.fromJson(Map<String, dynamic> json) => UpcomingItem(
        json['trackId'] as String? ?? '',
        (json['pickReason'] as List<dynamic>? ?? const [])
            .map((e) => e.toString())
            .toList(),
      );
}

/// `GET /api/me/queue` (ts/player.ts `QueueResponse`).
class QueueResponse {
  final String? nowPlaying;
  final List<UpcomingItem> upcoming;
  final int queueDepth;

  QueueResponse({this.nowPlaying, this.upcoming = const [], this.queueDepth = 0});

  factory QueueResponse.fromJson(Map<String, dynamic> json) {
    final np = json['nowPlaying'];
    return QueueResponse(
      nowPlaying: np is Map<String, dynamic> ? np['trackId'] as String? : null,
      upcoming: (json['upcoming'] as List<dynamic>? ?? const [])
          .whereType<Map<String, dynamic>>()
          .map(UpcomingItem.fromJson)
          .toList(),
      queueDepth: (json['queueDepth'] as num?)?.toInt() ?? 0,
    );
  }
}

/// Flattened `TrackSummary` from `GET /api/catalog/tracks/{id}` (best
/// effort: playback works without metadata).
class TrackDetail {
  final String trackId;
  final String? title;
  final String? artist;
  final String? album;
  final String? releaseMbid;
  final int? caaId;

  TrackDetail({
    required this.trackId,
    this.title,
    this.artist,
    this.album,
    this.releaseMbid,
    this.caaId,
  });

  factory TrackDetail.fromJson(Map<String, dynamic> json) => TrackDetail(
        trackId: json['trackId'] as String? ?? '',
        title: json['title'] as String?,
        artist: json['artist'] as String?,
        album: json['album'] as String?,
        releaseMbid: json['releaseMbid'] as String?,
        caaId: (json['caaId'] as num?)?.toInt(),
      );
}

/// Result of `POST /api/me/queue/advance`: `stale` when the server
/// rejected the completion (409 — e.g. a second device moved the head),
/// otherwise the new head (null when the queue emptied).
class AdvanceResult {
  final bool stale;
  final String? nowPlaying;

  AdvanceResult({this.stale = false, this.nowPlaying});
}

/// The server-facing playback contract.
abstract interface class QueueApi {
  Future<QueueResponse> fetchQueue();

  /// Natural completion of the now-playing track. Throws
  /// [LocastException] (status 409 carried on the exception) on a stale
  /// advance; [AdvanceResult.stale] marks the refetch case.
  Future<AdvanceResult> advance(String trackId, String eventId, int clientTimestamp);

  Future<void> postFeedback(FeedbackEvent event);

  Future<TrackDetail?> trackMeta(String trackId);

  String streamUrl(String trackId, int qualityKbps);
}

/// The audio surface. Implementations wrap the platform player (3.2
/// moves this behind `audio_service`); tests drive it directly.
abstract interface class AudioBackend {
  Future<void> playUrl(String url);

  /// Play a cached file (task 4.1 cache-first path; the stream surface
  /// is not involved).
  Future<void> playFile(String path);

  Future<void> pause();
  Future<void> resume();
  Future<void> seekTo(int positionMs);
  Future<void> stop();

  int get positionMs;
  int? get durationMs;
  bool get playing;

  set onEnded(void Function() handler);
  set onStateChanged(void Function() handler);
}

/// Throughput measurement for the quality ladder (ts/player.ts
/// `probeThroughput`): Range-fetches the stream head the player is about
/// to request so the server's single-flight cache joins both onto one
/// transcode. Fire-and-forget; a timeout/abort still yields a valid
/// (slow) rate sample.
abstract interface class ThroughputProber {
  double? get measuredBps;

  void probe(String trackId, int qualityKbps);

  set onMeasured(void Function(double bps) handler);
}

/// The queue head this engine is playing.
class CurrentTrack {
  final String trackId;
  final List<String> pickReason;

  CurrentTrack(this.trackId, this.pickReason);
}

/// `previoustrack` rule (design D4): restart the current track when
/// < 10s in, else detour to the previous history item.
const int prevRestartMs = 10000;

/// The server-health probe result (resilient-offline-fallback): the
/// queue endpoint answers healthy (reachable and answering), offline
/// (network error or server error — 5xx), or unauthenticated (401 —
/// the auth flow owns it, never offline).
enum ProbeResult { healthy, offline, unauthenticated }

class PlayerEngine extends ChangeNotifier {
  final QueueApi api;
  final AudioBackend audio;
  final PendingFeedbackStore pending;
  final PlayHistory history;
  final ThroughputProber? prober;

  /// Task 4.1 cache: cache-first playback, the durable flag/plays
  /// mirror, the queue mirror and prefetch scheduling. Null keeps the
  /// engine online-only (3.1 tests).
  final AudioCache? cache;
  final PrefetchDriver? prefetcher;

  CurrentTrack? current;
  TrackDetail? meta;
  String status = '';
  bool liked = false;
  bool disliked = false;
  int queueDepth = 0;

  /// Per-track feedback flags for the session; the durable mirror
  /// (task 4.1 cache) wins on load, this map is the no-cache fallback.
  final Map<String, ({bool liked, bool disliked})> _flags = {};

  /// `pickReason` continuity: the queue API only carries reason sets on
  /// upcoming entries, so they are remembered per track (Decision 14).
  final Map<String, List<String>> knownReasons = {};

  double? _measuredBps;
  double? get measuredBps => prober?.measuredBps ?? _measuredBps;

  /// Queue head to restore after a `previoustrack` detour (D4).
  String? detourReturn;

  /// Task 5.1: per-device "offline fallback" setting (default on).
  /// Gates entry on every failure trigger; the cache itself
  /// (prefetch, pin, cache-first playback) is unaffected. Off =
  /// classic halt with honest statuses (degraded debugging stays
  /// observable). Persisted by the app shell.
  bool fallbackEnabled = true;

  /// Task 5.1: offline mode — the queue is built from cache state and
  /// feedback events mirror as pending for sync on reconnect.
  bool _offlineMode = false;
  bool get offlineMode => _offlineMode;

  /// Deferred re-sync (drill round 1 finding / design decision 4): set
  /// when the server recovers while a cached detour track is playing —
  /// the track finishes (or the user skips), then the server queue
  /// resumes. Cleared on offline re-entry (a re-failure voids the
  /// deferral; the next recovery cycle starts fresh).
  bool _resyncPending = false;
  bool get resyncPending => _resyncPending;

  /// The cached-queue head order (task 5.1): built on offline entry,
  /// shifted by [offlineAdvance].
  final List<String> _offlineQueue = [];

  /// Recovery probe (task 5.1): bounded poll while offline — offline
  /// entry can happen while the device network is up (server-side
  /// outage), where a connectivity event never fires.
  static const recoveryProbeInterval = Duration(seconds: 30);
  Timer? _recoveryTimer;

  PlayerEngine({
    required this.api,
    required this.audio,
    required this.pending,
    required this.history,
    this.prober,
    this.cache,
    this.prefetcher,
  }) {
    audio.onEnded = onEnded;
    audio.onStateChanged = () => notifyListeners();
    // The prober owns the EWMA + persistence (ts: updateMeasured inside
    // probeThroughput); the engine just follows the latest estimate.
    prober?.onMeasured = (bps) {
      _measuredBps = bps;
      notifyListeners();
    };
  }

  int get positionMs => audio.positionMs;
  int? get durationMs => audio.durationMs;
  bool get playing => audio.playing;

  /// Refetch the queue and follow the now-playing head.
  Future<void> refresh() async {
    final QueueResponse? q = await _fetchQueueOrFallback();
    if (q == null) return;
    for (final item in q.upcoming) {
      knownReasons[item.trackId] = item.pickReason;
    }
    queueDepth = q.queueDepth;
    _mirrorAndPrefetch(q);
    final np = q.nowPlaying;
    if (np == null) {
      if (current != null) stopPlayback();
      status = 'Queue is empty — the catalog may need more tracks.';
      notifyListeners();
      return;
    }
    if (current != null && current!.trackId == np) {
      notifyListeners();
      return;
    }
    await loadTrack(np, knownReasons[np] ?? const []);
  }

  /// Fetch the queue JSON; network-level failures and 5xx answers
  /// converge on the cached-queue fallback (unless the per-device
  /// setting disables it — the honest status stands), 401 surfaces to
  /// the auth flow (rethrow — "session expiry is not offline"), other
  /// HTTP errors keep the honest status. Returns null when the queue
  /// is unavailable (resilient-offline-fallback: the queue endpoint
  /// failure paths converge on the probe semantics).
  Future<QueueResponse?> _fetchQueueOrFallback() async {
    try {
      return await api.fetchQueue();
    } on LocastException catch (err) {
      if (err.kind == LocastErrorKind.auth) rethrow;
      final unhealthy = err.kind == LocastErrorKind.connection ||
          (err.kind == LocastErrorKind.server &&
              (err.status == null || err.status! >= 500));
      if (unhealthy && await tryEnterFallback()) return null;
      status = 'Queue unavailable: ${err.message}';
      notifyListeners();
      return null;
    }
  }

  /// Server-health probe (resilient-offline-fallback): failure paths
  /// converge here. The queue endpoint answers healthy (reachable and
  /// answering), offline (network error or server error — 5xx), or
  /// unauthenticated (401 — never offline).
  Future<ProbeResult> probeServerHealth() async {
    try {
      await api.fetchQueue();
      return ProbeResult.healthy;
    } on LocastException catch (err) {
      switch (err.kind) {
        case LocastErrorKind.auth:
          return ProbeResult.unauthenticated;
        case LocastErrorKind.connection:
          return ProbeResult.offline;
        case LocastErrorKind.server:
          // A non-5xx HTTP answer means the server is reachable and
          // answering (its errors are its own business).
          final status = err.status;
          return status != null && status >= 500
              ? ProbeResult.offline
              : ProbeResult.healthy;
      }
    } catch (_) {
      return ProbeResult.offline;
    }
  }

  /// Enter the cached-queue fallback when enabled. Returns whether the
  /// fallback engaged — false means the setting disables it and the
  /// caller surfaces the honest error instead (debugging
  /// observability: the fallback never masks a server fault while
  /// disabled). `advance`: the current track yields the floor — the
  /// offline head starts even when the current track is cached (the
  /// skip/advance/stream failure paths and an ended track must not sit
  /// on it).
  Future<bool> tryEnterFallback({bool advance = false}) async {
    if (!fallbackEnabled) return false;
    await _enterOfflineMode(advance: advance);
    return true;
  }

  /// Enter offline mode: build the cached queue (selection order over
  /// the mirror inputs) and keep playback going. Idempotent —
  /// repeated failures don't rebuild mid-flow.
  Future<void> _enterOfflineMode({bool advance = false}) async {
    if (_offlineMode) return;
    _resyncPending = false; // a re-failure voids the deferred re-sync
    _offlineMode = true;
    final c = cache;
    final cur = current;
    _offlineQueue.clear();
    try {
      if (c != null) {
        _offlineQueue.addAll(await c.offlineOrder(exclude: cur?.trackId));
      }
    } catch (err) {
      debugPrint('fallback: offline queue build failed: $err');
    }
    // A currently-playing cached track continues untouched; otherwise
    // start from the offline head. With `advance`, the current track
    // yields regardless (it failed, was skipped, or ended).
    var currentCached = false;
    if (!advance && cur != null && c != null) {
      try {
        currentCached = await c.meta(cur.trackId) != null;
      } catch (_) {
        currentCached = false;
      }
    }
    var resumed = currentCached;
    if (!currentCached && _offlineQueue.isNotEmpty) {
      final next = _offlineQueue.removeAt(0);
      await loadTrack(next, knownReasons[next] ?? const [], detour: true);
      resumed = true;
    }
    status = ((advance ? resumed : cur != null) || _offlineQueue.isNotEmpty)
        ? 'Offline — playing from cache.'
        : 'Offline — no cached tracks available.';
    notifyListeners();
    _startRecoveryProbe();
  }

  /// Leave offline mode (reconnect): sync pending feedback, then defer
  /// the queue resume to the natural boundary — re-syncing immediately
  /// would rip the current detour track mid-play.
  Future<void> _exitOfflineMode() async {
    if (!_offlineMode) return;
    _stopRecoveryProbe();
    _offlineMode = false;
    _offlineQueue.clear();
    await _flushPendingFeedback();
    if (current == null) {
      await refresh();
      return;
    }
    _resyncPending = true;
    status = 'Server recovered — resuming the server queue after this track.';
    // Refresh the queue panel now: the server queue is live even
    // though playback continues on the detour track until its
    // boundary (the pre-outage snapshot must not linger).
    unawaited(_refreshPanelOnly());
  }

  /// Panel-only queue refresh (deferred re-sync window): update the
  /// known reasons, depth, mirror and prefetch inputs — never follow
  /// the head (that is what the deferral avoids).
  Future<void> _refreshPanelOnly() async {
    try {
      final q = await api.fetchQueue();
      for (final item in q.upcoming) {
        knownReasons[item.trackId] = item.pickReason;
      }
      queueDepth = q.queueDepth;
      _mirrorAndPrefetch(q);
      notifyListeners();
    } catch (_) {
      /* the boundary refresh retries; the panel keeps its snapshot */
    }
  }

  /// Recovery probe (resilient-offline-fallback): one queue fetch per
  /// interval while offline detects server recovery and exits via the
  /// reconnect path. A non-5xx answer — including 401 — counts as
  /// recovered: [_exitOfflineMode]'s refresh routes a dead session to
  /// the auth flow. A network failure keeps the outage going.
  Future<void> recheckServerRecovery() async {
    if (!_offlineMode) return;
    try {
      await api.fetchQueue();
      await _exitOfflineMode();
    } on LocastException catch (err) {
      final stillDown = err.kind == LocastErrorKind.connection ||
          (err.kind == LocastErrorKind.server &&
              (err.status == null || err.status! >= 500));
      if (stillDown) return;
      await _exitOfflineMode();
    } catch (_) {
      /* still down: stay offline */
    }
  }

  void _startRecoveryProbe() {
    _recoveryTimer ??= Timer.periodic(
        recoveryProbeInterval, (_) => unawaited(recheckServerRecovery()));
  }

  void _stopRecoveryProbe() {
    _recoveryTimer?.cancel();
    _recoveryTimer = null;
  }

  /// Continue offline playback: the head is the next cached pick (the
  /// finished track was excluded when the queue was built). Completed
  /// plays are not recorded server-side while offline — the pinned
  /// Decision 14 payload has no completion event.
  Future<void> _offlineAdvance() async {
    detourReturn = null;
    if (_offlineQueue.isEmpty) {
      stopPlayback();
      status = 'Offline — no more cached tracks.';
      notifyListeners();
      return;
    }
    final next = _offlineQueue.removeAt(0);
    await loadTrack(next, knownReasons[next] ?? const [], detour: true);
  }

  /// Sync pending feedback events after reconnect (Decision 7 / task
  /// 5.1): the server dedupes by client UUID, so replays are
  /// idempotent. Events are removed on a successful response; a
  /// permanently invalid one (400 — unknown track/type) is dropped; a
  /// dead session (401) or a dropped network keeps them for later;
  /// any other failure breaks the pass, keeping order.
  Future<void> _flushPendingFeedback() async {
    final events = pending.list()
      ..sort((a, b) => a.clientTimestamp.compareTo(b.clientTimestamp));
    for (final ev in events) {
      try {
        await api.postFeedback(ev);
        await pending.remove(ev.eventId);
      } on LocastException catch (err) {
        if (err.kind == LocastErrorKind.auth) {
          return; // session gone: keep pending for the next login
        }
        if (err.status == 400) {
          // Permanently invalid (unknown track/type): drop it.
          await pending.remove(ev.eventId);
          continue;
        }
        break; // rate limit / server error: retry later, keep order
      } catch (_) {
        return; // network dropped again
      }
    }
  }

  /// Every playback failure converges here (resilient-offline-
  /// fallback task 1.1): offline, the cached queue continues; while
  /// online, the server-health probe decides — a healthy server keeps
  /// the server skip path (its degraded replans + warm set are what
  /// solve the outage), an unreachable/failing server can neither
  /// skip nor advance, so the cached-queue fallback takes over (gated
  /// by the per-device setting; off = classic halt via the honest
  /// skip path).
  Future<void> _convergePlaybackFailure(String message) async {
    status = message;
    notifyListeners();
    if (_offlineMode) {
      // An offline track failed: continue with the cached queue.
      await _offlineAdvance();
      return;
    }
    final probe = await probeServerHealth();
    if (probe == ProbeResult.unauthenticated) return;
    if (probe == ProbeResult.offline &&
        await tryEnterFallback(advance: true)) {
      return; // fallback engaged; it continues playback from cache
    }
    // Healthy server (or fallback disabled): skip is the existing
    // advance primitive — the server hook evicts, promotes and
    // refills, and that refill is what lets degraded-mode planning
    // replace the unplayable entry.
    await onSkip();
  }

  /// Recent-play mirror (Decision 7): a completed or skipped play
  /// counts for offline "not-recently-played" selection. Best effort —
  /// playback never waits for it.
  void _recordPlay(String trackId) {
    final c = cache;
    if (c == null) return;
    _cacheBestEffort(() => c.recordPlay(trackId), 'recordPlay');
  }

  /// Task 4.1: mirror the queue for offline selection and schedule the
  /// best-effort prefetch of the next 5 upcoming — playback never
  /// waits; a newer fetch supersedes an in-flight batch (generation
  /// guard inside the driver).
  void _mirrorAndPrefetch(QueueResponse q) {
    final c = cache;
    if (c == null) return;
    _cacheBestEffort(
      () => c.saveQueueMirror(
          q.nowPlaying,
          q.upcoming
              .map((i) => MirrorItem(i.trackId, i.pickReason))
              .toList()),
      'queue mirror',
    );
    final p = prefetcher;
    if (p != null) {
      _cacheBestEffort(
        () => p.schedule(
            q.upcoming
                .map((i) => (trackId: i.trackId, pickReason: i.pickReason))
                .toList(),
            measuredBps),
        'prefetch',
      );
    }
  }

  void _cacheBestEffort(Future<void> Function() op, String label) {
    unawaited(op().catchError((Object err) {
      debugPrint('cache: $label failed: $err');
    }));
  }

  Future<void> loadTrack(
    String trackId,
    List<String> pickReason, {
    bool detour = false,
  }) async {
    current = CurrentTrack(trackId, pickReason);
    // Queue-driven loads extend the history the previoustrack rule
    // walks; detours (playing a history item) do not.
    if (!detour) history.push(trackId);
    final c = cache;
    // Flags: the durable mirror (task 4.1) wins over the session map.
    final cachedFlag = c != null ? await c.getFlag(trackId) : null;
    final flag = cachedFlag ?? _flags[trackId];
    liked = flag?.liked ?? false;
    disliked = flag?.disliked ?? false;
    try {
      meta = await api.trackMeta(trackId);
    } catch (_) {
      meta = null;
    }
    if (meta == null && c != null) {
      // Offline, the cached record's metadata stands in (the API
      // adapter returns null on unreachable, so this covers both the
      // null and the throw path; no MB data → no artwork offline).
      final rec = await c.meta(trackId);
      meta = rec == null
          ? null
          : TrackDetail(
              trackId: trackId,
              title: rec.title,
              artist: rec.artist,
              album: rec.album,
            );
    }
    notifyListeners();
    // Cache-first (Decision 7 / spec): a cached track plays from the
    // file — no stream fetch, no probe — so playback survives with the
    // server unreachable.
    final cachedPath = c != null ? await c.cachedFilePath(trackId) : null;
    if (cachedPath != null) {
      debugPrint('playback: load $trackId from cache');
      try {
        await audio.playFile(cachedPath);
        status = '';
        _cacheBestEffort(() => c!.touch(trackId), 'touch');
        notifyListeners();
        return;
      } catch (_) {
        // Every playback failure converges on the server-health probe
        // (resilient-offline-fallback); an unreadable cached file
        // hands the floor to the next pick.
        await _convergePlaybackFailure(
            'Playback failed — skipping to the next track.');
        return;
      }
    }
    // Stream at the quality selected from measured throughput; probe
    // measures the head of the same URL/quality (Decision 5).
    final quality = selectQuality(measuredBps);
    debugPrint('playback: load $trackId at ${quality}kbps '
        '(measured=${measuredBps?.toStringAsFixed(0) ?? "unmeasured"})');
    prober?.probe(trackId, quality);
    try {
      await audio.playUrl(api.streamUrl(trackId, quality));
      status = '';
    } catch (_) {
      // Resilient fallback (task 5.1): during a library outage a cold
      // rung answers 503 — a healthy server keeps the server skip path
      // (its degraded replans + warm set are what solve the outage);
      // an unreachable/failing server takes the cached-queue fallback.
      await _convergePlaybackFailure(
          'Stream unavailable — skipping to the next track.');
      return;
    }
    notifyListeners();
  }

  /// Natural completion: advance records the completed play and promotes
  /// the next track; a stale advance (409) refetches. A detour ending
  /// restores the queue head (server queue state untouched during it).
  /// Offline, the cached queue continues instead (no advance POST —
  /// Decision 14's payload has no completion event).
  Future<void> onEnded() async {
    final cur = current;
    if (cur == null) return;
    // Offline: continue from the cached queue; completed plays are not
    // recorded server-side while offline (see [_offlineAdvance]).
    if (_offlineMode) {
      await _offlineAdvance();
      notifyListeners();
      return;
    }
    // Deferred re-sync boundary (design decision 4): the detour track
    // finished — resume the server queue. The detour completion is not
    // posted to the server (the track sits outside the server queue),
    // matching offline semantics: no advance POST here.
    if (_resyncPending) {
      _resyncPending = false;
      detourReturn = null;
      await refresh();
      notifyListeners();
      return;
    }
    // A `previoustrack` detour ended: restore the queue head (server
    // queue state was untouched during the detour).
    if (detourReturn != null) {
      detourReturn = null;
      final q = await _fetchQueueOrFallback();
      if (q == null) {
        notifyListeners();
        return;
      }
      final np = q.nowPlaying;
      if (np != null) {
        await loadTrack(np, knownReasons[np] ?? const []);
      } else {
        stopPlayback();
        status = 'Queue is empty — the catalog may need more tracks.';
      }
      notifyListeners();
      return;
    }
    final trackId = cur.trackId;
    try {
      final res = await api
          .advance(trackId, newEventId(), DateTime.now().millisecondsSinceEpoch);
      if (res.stale) {
        await refresh();
        return;
      }
      // Recent-play mirror (Decision 7): a completed play counts for
      // offline "not-recently-played" selection.
      _recordPlay(trackId);
      final np = res.nowPlaying;
      if (np != null) {
        await loadTrack(np, knownReasons[np] ?? const []);
      } else {
        stopPlayback();
        status = 'Queue is empty — the catalog may need more tracks.';
      }
    } catch (err) {
      // Resilient fallback (task 5.1): the advance failed while online
      // — probe before halting. The completion is not recorded
      // server-side (matching offline semantics); the finished track
      // must not hold the floor.
      final probe = await probeServerHealth();
      if (probe == ProbeResult.unauthenticated) return;
      if (probe == ProbeResult.offline &&
          await tryEnterFallback(advance: true)) {
        notifyListeners();
        return; // fallback engaged; the offline head takes over
      }
      // Healthy server (or fallback disabled): the completion may have
      // been processed late (response timeout) — refresh once to follow
      // the head; an unchanged head keeps the honest status.
      status = 'Advance failed: $err';
      await refresh();
    }
    notifyListeners();
  }

  /// Skip: a pinned feedback event with listen context. The server hook
  /// evicts the track, promotes the next and refills the tail, so the
  /// refetch lands on the new head. The pending mirror is written
  /// **before** sending: on failure the single record of this skip
  /// survives for the recovery flush (never double-skips on replay).
  Future<void> onSkip() async {
    final cur = current;
    if (cur == null) return;
    // Deferred re-sync boundary (design decision 4): the user skipped
    // the detour track — it sits outside the server queue, so no skip
    // feedback is posted for it; resume the server queue instead.
    if (_resyncPending) {
      _resyncPending = false;
      detourReturn = null;
      await refresh();
      notifyListeners();
      return;
    }
    final ev = FeedbackEvent(
      eventId: newEventId(),
      clientTimestamp: DateTime.now().millisecondsSinceEpoch,
      trackId: cur.trackId,
      type: 'skip',
      listenedPositionMs: audio.positionMs,
      durationMs: audio.durationMs,
      pickReason: cur.pickReason,
    );
    try {
      await pending.add(ev);
    } catch (_) {
      /* store unavailable: online-only event */
    }
    try {
      await api.postFeedback(ev);
      await pending.remove(ev.eventId);
    } catch (err) {
      if (!_offlineMode) {
        // Resilient fallback (task 5.1): the skip failed while online
        // — probe the server before halting. The event is already
        // mirrored as pending; it syncs on recovery.
        final probe = await probeServerHealth();
        if (probe == ProbeResult.unauthenticated) {
          notifyListeners();
          return;
        }
        if (probe == ProbeResult.offline &&
            await tryEnterFallback(advance: true)) {
          // Fallback engaged and the skip intent yielded the floor to
          // the offline head; playback continues from cache.
          notifyListeners();
          return;
        }
        // Healthy server (or fallback disabled): the skip is mirrored
        // but unconfirmed — refresh once; a late-processed skip lands
        // on the new head, an unchanged head keeps the honest status.
        status = 'Skip failed: $err';
        notifyListeners();
        await refresh();
        return;
      }
      // Already offline: the event is mirrored as pending for sync;
      // continue with the cached queue below.
    }
    // Recent-play mirror (Decision 7): offline selection avoids tracks
    // just played/skipped.
    _recordPlay(cur.trackId);
    if (_offlineMode) {
      await _offlineAdvance();
    } else {
      await refresh();
    }
    notifyListeners();
  }

  Future<void> toggleLike() => _toggleFeedback('like', 'like_removed',
      (next) => liked = next, (trackId, next) {
        _flags[trackId] = (liked: next, disliked: _flags[trackId]?.disliked ?? false);
      }, 'Liked.', 'Like removed.');

  Future<void> toggleDislike() => _toggleFeedback('dislike', 'dislike_removed',
      (next) => disliked = next, (trackId, next) {
        _flags[trackId] = (
          liked: _flags[trackId]?.liked ?? false,
          disliked: next
        );
      }, 'Disliked — it will be excluded.', 'Dislike removed.');

  Future<void> _toggleFeedback(
    String onType,
    String offType,
    void Function(bool next) applyLocal,
    void Function(String trackId, bool next) persist,
    String onStatus,
    String offStatus,
  ) async {
    final cur = current;
    if (cur == null) return;
    final isLike = onType == 'like';
    final next = isLike ? !liked : !disliked;
    // Mirrored before sending (ts `sendFeedback`, Decision 14): on
    // failure the event survives for the recovery flush; the server
    // dedupes by client UUID, so replays are idempotent.
    final ev = FeedbackEvent(
      eventId: newEventId(),
      clientTimestamp: DateTime.now().millisecondsSinceEpoch,
      trackId: cur.trackId,
      type: next ? onType : offType,
      pickReason: cur.pickReason,
    );
    try {
      await pending.add(ev);
    } catch (_) {
      /* store unavailable: online-only event */
    }
    try {
      await api.postFeedback(ev);
      await pending.remove(ev.eventId);
    } catch (err) {
      if (!_offlineMode) {
        // Online failure: honest status; the local flag does not move
        // (the mirrored event syncs on recovery).
        status = '${isLike ? 'Like' : 'Dislike'} failed: $err';
        notifyListeners();
        return;
      }
      // Offline: the event is queued as pending for sync (task 5.1);
      // reflect the intent locally regardless.
    }
    applyLocal(next);
    persist(cur.trackId, next);
    // Durable flag mirror (task 4.1): awaited so the session state and
    // the cache never diverge on a failed write.
    final c = cache;
    if (c != null) {
      try {
        await (isLike
            ? c.setFlag(cur.trackId, liked: next)
            : c.setFlag(cur.trackId, disliked: next));
      } catch (err) {
        debugPrint('cache: setFlag failed: $err');
      }
    }
    final base = next ? onStatus : offStatus;
    status = _offlineMode ? '$base Queued for sync.' : base;
    notifyListeners();
  }

  /// `previoustrack` (D4): restart the current track when < 10s in, else
  /// detour to the previous history item without touching server queue
  /// state; when the detour ends, [onEnded] restores the queue head.
  /// Offline, only cached history items are playable (Decision 7).
  Future<void> onPrevious() async {
    if (audio.positionMs < prevRestartMs) {
      await audio.seekTo(0);
      await audio.resume();
      notifyListeners();
      return;
    }
    final prev = history.previous(current?.trackId);
    if (prev == null) return; // nothing before this track in history
    final c = cache;
    if (_offlineMode && c != null) {
      if (await c.meta(prev) == null) return; // uncached: not playable
    }
    detourReturn = current?.trackId;
    await loadTrack(prev, knownReasons[prev] ?? const [], detour: true);
  }

  Future<void> playPause() async {
    if (audio.playing) {
      await audio.pause();
    } else {
      await audio.resume();
    }
    notifyListeners();
  }

  void stopPlayback() {
    current = null;
    detourReturn = null;
    meta = null;
    liked = false;
    disliked = false;
    audio.stop();
  }

  @override
  void dispose() {
    _stopRecoveryProbe();
    super.dispose();
  }
}