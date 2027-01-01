// Queue/playback engine (android-app task 3.1; mirrors ts/player.ts
// online paths — design Decisions 4/5/14/15). The engine owns queue
// head-following, natural completion (advance), skip (feedback event
// with listen context), like/dislike toggles, the previoustrack detour
// rule, and the measured-throughput quality ladder.
//
// Everything platform-facing sits behind interfaces ([QueueApi],
// [AudioBackend], [ThroughputProber]) so the advance/feedback/pending
// logic the task gates on runs as plain dart tests. Offline fallback,
// deferred re-sync and the cache-backed paths land with tasks 4.1/5.1;
// this engine keeps their boundary hooks (`detourReturn`, the pending
// mirror) but halts honestly in their place.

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
    final QueueResponse q;
    try {
      q = await api.fetchQueue();
    } on LocastException catch (err) {
      // Task 5.1 converges the failure paths (probe → fallback); 3.1
      // keeps the honest status. Auth failures surface to the auth flow
      // via the kind on the exception.
      status = 'Queue unavailable: ${err.message}';
      notifyListeners();
      rethrow;
    }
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
    if (!detour && c != null) {
      _cacheBestEffort(() => c.recordPlay(trackId), 'recordPlay');
    }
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
      } catch (err) {
        status = 'Playback failed: $err';
      }
      notifyListeners();
      return;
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
    } catch (err) {
      status = 'Playback failed: $err';
    }
    notifyListeners();
  }

  /// Natural completion: advance records the completed play and promotes
  /// the next track; a stale advance (409) refetches. A detour ending
  /// restores the queue head (server queue state untouched during it).
  Future<void> onEnded() async {
    final cur = current;
    if (cur == null) return;
    if (detourReturn != null) {
      detourReturn = null;
      final q = await api.fetchQueue();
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
    try {
      final res = await api
          .advance(cur.trackId, newEventId(), DateTime.now().millisecondsSinceEpoch);
      if (res.stale) {
        await refresh();
        return;
      }
      final np = res.nowPlaying;
      if (np != null) {
        await loadTrack(np, knownReasons[np] ?? const []);
      } else {
        stopPlayback();
        status = 'Queue is empty — the catalog may need more tracks.';
      }
    } catch (err) {
      // Task 5.1 probes before halting here; 3.1: the completion may
      // have been processed late — refresh once to follow the head.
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
      // The mirror holds the event for the recovery flush (task 5.1).
      status = 'Skip failed: $err';
    }
    await refresh();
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
    try {
      await _sendSimple(next ? onType : offType, cur.trackId, cur.pickReason);
    } catch (err) {
      // Task 5.1 mirrors for sync when offline; 3.1: honest status, the
      // local flag does not move.
      status = '${isLike ? 'Like' : 'Dislike'} failed: $err';
      notifyListeners();
      return;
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
    status = next ? onStatus : offStatus;
    notifyListeners();
  }

  Future<void> _sendSimple(String type, String trackId, List<String> reasons) {
    return api.postFeedback(FeedbackEvent(
      eventId: newEventId(),
      clientTimestamp: DateTime.now().millisecondsSinceEpoch,
      trackId: trackId,
      type: type,
      pickReason: reasons,
    ));
  }

  /// `previoustrack` (D4): restart the current track when < 10s in, else
  /// detour to the previous history item without touching server queue
  /// state; when the detour ends, [onEnded] restores the queue head.
  Future<void> onPrevious() async {
    if (audio.positionMs < prevRestartMs) {
      await audio.seekTo(0);
      await audio.resume();
      notifyListeners();
      return;
    }
    final prev = history.previous(current?.trackId);
    if (prev == null) return; // nothing before this track in history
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
}