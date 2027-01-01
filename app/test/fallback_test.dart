// Task 5.1 gates: the resilient offline fallback mirrored from
// ts/player.ts — probe convergence over the four playback-path
// failures (queue fetch, stream, skip feedback, advance), cached-queue
// entry with the selection order, deferred re-sync at the natural
// boundary, pending-feedback flush on recovery (UUID-dedupe
// idempotent), the recovery probe while offline, and the per-device
// disable toggle (default on).

import 'dart:io';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:locast/src/net/locast_client.dart';
import 'package:locast/src/net/session_store.dart';
import 'package:locast/src/playback/audio_cache.dart';
import 'package:locast/src/playback/engine.dart';
import 'package:locast/src/playback/feedback.dart';
import 'package:locast/src/playback/history.dart';

// ---------------------------------------------------------------- fakes

class FakeApi implements QueueApi {
  QueueResponse queue = QueueResponse();

  /// Thrown by every fetchQueue call (static) or chosen per call
  /// (dynamic: the call counter lets a test fail the probe while the
  /// initial refresh succeeds).
  Object? queueError;
  Object? Function(int call)? queueErrorFn;
  int fetchQueueCalls = 0;

  AdvanceResult advanceResult = AdvanceResult();
  Object? advanceError;
  final advanceCalls = <String>[];

  final feedback = <FeedbackEvent>[];
  Object? feedbackError;
  Object? Function(FeedbackEvent ev)? feedbackErrorFn;

  @override
  Future<QueueResponse> fetchQueue() async {
    fetchQueueCalls++;
    final err = queueErrorFn?.call(fetchQueueCalls) ?? queueError;
    if (err != null) throw err;
    return queue;
  }

  @override
  Future<AdvanceResult> advance(
      String trackId, String eventId, int clientTimestamp) async {
    advanceCalls.add(trackId);
    if (advanceError != null) throw advanceError!;
    return advanceResult;
  }

  @override
  Future<void> postFeedback(FeedbackEvent event) async {
    feedback.add(event);
    final err = feedbackErrorFn?.call(event) ?? feedbackError;
    if (err != null) throw err;
  }

  @override
  Future<TrackDetail?> trackMeta(String trackId) async =>
      TrackDetail(trackId: trackId, title: 'T-$trackId');

  @override
  String streamUrl(String trackId, int qualityKbps) =>
      'https://x/api/stream/$trackId?quality=$qualityKbps';
}

class FakeAudio implements AudioBackend {
  final played = <String>[];
  final files = <String>[];
  Object? playUrlError;
  int _positionMs = 0;
  bool _playing = false;
  void Function()? _onEnded;

  @override
  Future<void> playUrl(String url) async {
    played.add(url);
    if (playUrlError != null) throw playUrlError!;
    _playing = true;
  }

  @override
  Future<void> playFile(String path) async {
    files.add(path);
    _playing = true;
  }

  @override
  Future<void> pause() async => _playing = false;

  @override
  Future<void> resume() async => _playing = true;

  @override
  Future<void> seekTo(int positionMs) async {}

  @override
  Future<void> stop() async => _playing = false;

  @override
  int get positionMs => _positionMs;

  @override
  int? get durationMs => null;

  @override
  bool get playing => _playing;

  @override
  set onEnded(void Function() handler) => _onEnded = handler;

  @override
  set onStateChanged(void Function() handler) {}

  void triggerEnded() => _onEnded?.call();

  set positionMs(int ms) => _positionMs = ms;
}

class Harness {
  final api = FakeApi();
  final audio = FakeAudio();
  final pending = PendingFeedbackStore(InMemoryKeyValueStore());
  final history = PlayHistory.load(InMemoryKeyValueStore());
  late final Directory root =
      Directory.systemTemp.createTempSync('locast-fallback-test');
  late final AudioCache cache =
      AudioCache(endpointDir: Directory('${root.path}/endpoint'), userId: 'u1');
  late final PlayerEngine engine = PlayerEngine(
    api: api,
    audio: audio,
    pending: pending,
    history: history,
    cache: cache,
  );

  void dispose() {
    engine.dispose();
    if (root.existsSync()) root.deleteSync(recursive: true);
  }
}

Uint8List bytesOf(int n) => Uint8List(n);

/// Poll a sync condition while real async IO (cache file writes/reads)
/// settles — the engine's bookkeeping is fire-and-forget.
Future<void> settleUntil(bool Function() cond) async {
  final deadline = DateTime.now().add(const Duration(seconds: 2));
  while (DateTime.now().isBefore(deadline)) {
    if (cond()) return;
    await Future<void>.delayed(const Duration(milliseconds: 10));
  }
}

Future<void> seedCached(Harness h, List<String> ids) async {
  for (final id in ids) {
    await h.cache.put(trackId: id, quality: 192, bytes: bytesOf(4));
  }
}

final LocastException down =
    LocastException(LocastErrorKind.connection, 'unreachable');

void main() {
  group('probe convergence (resilient-offline-fallback)', () {
    test('queue fetch network failure enters the fallback; the cached head continues', () async {
      final h = Harness();
      await seedCached(h, ['t1', 't2']);
      await h.cache
          .saveQueueMirror('t1', [const MirrorItem('t2', [])]);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh(); // t1 plays from cache
      h.api.queueError = down;
      await h.engine.refresh();
      expect(h.engine.offlineMode, isTrue);
      expect(h.engine.current?.trackId, 't1',
          reason: 'a cached head continues untouched');
      expect(h.audio.files, hasLength(1), reason: 'no detour reload');
      expect(h.engine.status, 'Offline — playing from cache.');
      h.dispose();
    });

    test('queue fetch 5xx enters the fallback too', () async {
      final h = Harness();
      await seedCached(h, ['t1']);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.queueError =
          LocastException(LocastErrorKind.server, 'boom', status: 503);
      await h.engine.refresh();
      expect(h.engine.offlineMode, isTrue);
      h.dispose();
    });

    test('queue fetch 401 surfaces to the auth flow, never the fallback', () async {
      final h = Harness();
      await seedCached(h, ['t1']);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.queueError =
          LocastException(LocastErrorKind.auth, 'auth', status: 401);
      await expectLater(h.engine.refresh(), throwsA(isA<LocastException>()));
      expect(h.engine.offlineMode, isFalse);
      h.dispose();
    });

    test('advance failure with an offline probe yields the floor even when cached', () async {
      final h = Harness();
      await seedCached(h, ['t1', 't2']);
      await h.cache
          .saveQueueMirror('t1', [const MirrorItem('t2', [])]);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh(); // t1 from cache
      h.api.advanceError =
          LocastException(LocastErrorKind.server, 'boom', status: 503);
      h.api.queueError = down;
      await h.engine.onEnded();
      expect(h.engine.offlineMode, isTrue);
      expect(h.engine.current?.trackId, 't2',
          reason: 'the finished track must not hold the floor');
      expect(h.audio.files, hasLength(2), reason: 'the offline head plays from cache');
      expect(h.engine.status, 'Offline — playing from cache.');
      h.dispose();
    });

    test('skip failure with an offline probe yields the floor to the cache', () async {
      final h = Harness();
      await seedCached(h, ['t1', 't2']);
      await h.cache
          .saveQueueMirror('t1', [const MirrorItem('t2', [])]);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.feedbackError = down;
      h.api.queueError = down;
      await h.engine.onSkip();
      expect(h.engine.offlineMode, isTrue);
      expect(h.engine.current?.trackId, 't2');
      expect(h.pending.list(), hasLength(1),
          reason: 'the skip intent mirrors for the recovery sync');
      h.dispose();
    });

    test('skip failure with a healthy probe keeps the honest status', () async {
      final h = Harness();
      await seedCached(h, ['t1']);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.feedbackError = down;
      await h.engine.onSkip();
      expect(h.engine.offlineMode, isFalse);
      expect(h.engine.status, startsWith('Skip failed'));
      expect(h.pending.list(), hasLength(1),
          reason: 'mirrored but unconfirmed — it syncs on recovery');
      h.dispose();
    });

    test('stream failure: a healthy server skips server-side', () async {
      final h = Harness();
      h.api.queue = QueueResponse(nowPlaying: 't1'); // t1 NOT cached
      h.audio.playUrlError = Exception('stream 503');
      await h.engine.refresh();
      expect(h.api.feedback.single.type, 'skip',
          reason: 'the server skip path replaces the unplayable entry');
      expect(h.engine.offlineMode, isFalse);
      h.dispose();
    });

    test('stream failure with an offline probe falls back to the cache', () async {
      final h = Harness();
      await seedCached(h, ['t2']); // t1 NOT cached
      h.api.queue = QueueResponse(nowPlaying: 't1');
      // The initial refresh succeeds; the failure-path probe fails.
      h.api.queueErrorFn = (call) =>
          call > 1 ? LocastException(LocastErrorKind.connection, 'down') : null;
      h.audio.playUrlError = Exception('stream 503');
      await h.engine.refresh();
      expect(h.engine.offlineMode, isTrue);
      expect(h.engine.current?.trackId, 't2');
      expect(h.audio.files, hasLength(1));
      h.dispose();
    });

    test('an unauthenticated probe never enters the fallback', () async {
      final h = Harness();
      await seedCached(h, ['t1', 't2']);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.advanceError = down;
      h.api.queueError =
          LocastException(LocastErrorKind.auth, 'auth', status: 401);
      await h.engine.onEnded();
      expect(h.engine.offlineMode, isFalse);
      expect(h.engine.status, isNot(contains('Advance failed')),
          reason: 'the auth flow owns 401, silently');
      h.dispose();
    });

    test('offline playback failure continues the cached queue', () async {
      final h = Harness();
      await seedCached(h, ['t1', 't2']);
      await h.cache
          .saveQueueMirror('t1', [const MirrorItem('t2', [])]);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.queueError = down;
      await h.engine.refresh(); // enter offline; t1 continues
      // Defensive branch (ts guards it the same way): the offline
      // paths only load cached tracks, but a failing load still hands
      // the floor to the next cached pick.
      h.audio.playUrlError = Exception('503');
      await h.engine.loadTrack('tX', const [], detour: true);
      expect(h.engine.current?.trackId, 't2');
      h.dispose();
    });
  });

  group('offline entry + advance', () {
    test('offline with no cached tracks halts at the next boundary', () async {
      final h = Harness(); // nothing cached
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh(); // t1 streams
      h.api.queueError = down;
      await h.engine.refresh();
      expect(h.engine.offlineMode, isTrue);
      expect(h.engine.status, contains('Offline'));
      h.audio.triggerEnded();
      await settleUntil(() => h.engine.current == null);
      expect(h.engine.status, 'Offline — no more cached tracks.');
      h.dispose();
    });

    test('offline previous only detours to cached history items', () async {
      final h = Harness();
      await seedCached(h, ['t2']); // t1 NOT cached
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh(); // t1 streams
      h.api.queue = QueueResponse(nowPlaying: 't2');
      await h.engine.refresh(); // t2 from cache; history [t1, t2]
      h.audio.positionMs = 20000;
      h.api.queueError = down;
      await h.engine.refresh(); // enter offline; t2 (cached) continues
      await h.engine.onPrevious();
      expect(h.engine.detourReturn, isNull, reason: 't1 is not cached');
      expect(h.engine.current?.trackId, 't2');
      await seedCached(h, ['t1']);
      await h.engine.onPrevious();
      expect(h.engine.detourReturn, 't2');
      expect(h.engine.current?.trackId, 't1');
      h.dispose();
    });

    test('the toggle-off gate halts every failure path honestly', () async {
      final h = Harness();
      h.engine.fallbackEnabled = false;
      await seedCached(h, ['t1', 't2']);
      await h.cache
          .saveQueueMirror('t1', [const MirrorItem('t2', [])]);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      // Queue fetch failure: honest status, no fallback.
      h.api.queueError = down;
      await h.engine.refresh();
      expect(h.engine.offlineMode, isFalse);
      expect(h.engine.status, startsWith('Queue unavailable'));
      // Skip failure (probe healthy): honest status + one refresh.
      h.api.queueError = null;
      h.api.feedbackError = down;
      await h.engine.onSkip();
      expect(h.engine.offlineMode, isFalse);
      expect(h.engine.status, startsWith('Skip failed'));
      // Advance failure (probe healthy): honest status + one refresh.
      h.api.feedbackError = null;
      h.api.advanceError = down;
      await h.engine.onEnded();
      expect(h.engine.offlineMode, isFalse);
      expect(h.engine.status, startsWith('Advance failed'));
      // Stream failure (probe healthy): the skip primitive, honest too.
      h.audio.playUrlError = Exception('503');
      await h.engine.loadTrack('t3', const []); // uncached → stream fails
      expect(h.engine.offlineMode, isFalse);
      expect(h.api.feedback.last.type, 'skip');
      h.dispose();
    });
  });

  group('deferred re-sync + pending flush', () {
    test('outage → cached skip → recovery → deferred re-sync → flush', () async {
      final h = Harness();
      await seedCached(h, ['t1', 't2']);
      await h.cache
          .saveQueueMirror('t1', [const MirrorItem('t2', [])]);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      // Outage: the queue fetch fails; an offline skip mirrors as
      // pending and continues the cached queue.
      h.api.queueError = down;
      h.api.feedbackError = down;
      await h.engine.refresh();
      expect(h.engine.offlineMode, isTrue);
      await h.engine.onSkip();
      expect(h.pending.list(), hasLength(1));
      expect(h.engine.current?.trackId, 't2',
          reason: 'the offline head plays from cache');
      // Recovery: flush + the deferred re-sync window.
      h.api.queueError = null;
      h.api.feedbackError = null;
      h.api.queue = QueueResponse(nowPlaying: 'tX');
      await h.engine.recheckServerRecovery();
      expect(h.engine.offlineMode, isFalse);
      expect(h.engine.resyncPending, isTrue);
      expect(h.engine.current?.trackId, 't2',
          reason: 'the detour track keeps playing to its boundary');
      expect(h.api.feedback.map((e) => e.type), ['skip', 'skip'],
          reason: 'the failed attempt + the idempotent flush replay');
      expect(h.pending.list(), isEmpty, reason: 'ack-cleaned');
      // The boundary: skipping the detour track resumes the server
      // queue without posting feedback for it (it sits outside).
      await h.engine.onSkip();
      expect(h.api.feedback.length, 2, reason: 'no feedback for the detour');
      expect(h.engine.current?.trackId, 'tX');
      expect(h.engine.resyncPending, isFalse);
      h.dispose();
    });

    test('the detour track ending resumes the server queue (no advance POST)', () async {
      final h = Harness();
      await seedCached(h, ['t1']);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.queueError = down;
      await h.engine.refresh(); // enter offline
      h.api.queueError = null;
      h.api.queue = QueueResponse(nowPlaying: 'tX');
      await h.engine.recheckServerRecovery(); // recovery → resync pending
      expect(h.engine.resyncPending, isTrue);
      h.audio.triggerEnded();
      await settleUntil(() => h.engine.current?.trackId == 'tX');
      expect(h.engine.resyncPending, isFalse);
      expect(h.api.advanceCalls, isEmpty,
          reason: 'the detour sits outside the server queue');
      h.dispose();
    });

    test('re-entering offline voids the deferred re-sync', () async {
      final h = Harness();
      await seedCached(h, ['t1']);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.queueError = down;
      await h.engine.refresh(); // enter offline
      h.api.queueError = null;
      await h.engine.recheckServerRecovery(); // recovery
      expect(h.engine.resyncPending, isTrue);
      h.api.queueError = down;
      await h.engine.refresh(); // fail again
      expect(h.engine.offlineMode, isTrue);
      expect(h.engine.resyncPending, isFalse,
          reason: 'a re-failure voids the deferral');
      h.dispose();
    });

    test('flush keeps timestamp order and drops permanently invalid events', () async {
      final h = Harness();
      await seedCached(h, ['t1']);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.queueError = down;
      await h.engine.refresh(); // offline
      // Plant pending events out of order.
      await h.pending.add(FeedbackEvent(
          eventId: 'e-late',
          clientTimestamp: 200,
          trackId: 't1',
          type: 'like'));
      await h.pending.add(FeedbackEvent(
          eventId: 'e-early',
          clientTimestamp: 100,
          trackId: 't1',
          type: 'dislike'));
      // Recovery: the 400 drops e-early, e-late ack-cleans.
      h.api.queueError = null;
      h.api.feedbackErrorFn = (ev) => ev.eventId == 'e-early'
          ? LocastException(
              LocastErrorKind.server, 'unknown track', status: 400)
          : null;
      await h.engine.recheckServerRecovery();
      expect(h.api.feedback.map((e) => e.eventId), ['e-early', 'e-late'],
          reason: 'flushed in clientTimestamp order');
      expect(h.pending.list(), isEmpty);
      h.dispose();
    });

    test('flush keeps pending when the session dies (401)', () async {
      final h = Harness();
      await seedCached(h, ['t1']);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.queueError = down;
      await h.engine.refresh(); // offline
      await h.pending.add(FeedbackEvent(
          eventId: 'e1', clientTimestamp: 1, trackId: 't1', type: 'like'));
      h.api.queueError = null;
      h.api.feedbackErrorFn = (_) => LocastException(
          LocastErrorKind.auth, 'session gone', status: 401);
      await h.engine.recheckServerRecovery();
      expect(h.pending.list(), hasLength(1),
          reason: 'kept for the next login');
      h.dispose();
    });

    test('flush keeps pending when the network drops again', () async {
      final h = Harness();
      await seedCached(h, ['t1']);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.queueError = down;
      await h.engine.refresh(); // offline
      await h.pending.add(FeedbackEvent(
          eventId: 'e1', clientTimestamp: 1, trackId: 't1', type: 'like'));
      h.api.queueError = null; // the probe succeeds...
      h.api.feedbackErrorFn = (_) => down; // ...but the flush drops
      await h.engine.recheckServerRecovery();
      expect(h.pending.list(), hasLength(1));
      h.dispose();
    });

    test('offline like/dislike reflect locally and queue for sync', () async {
      final h = Harness();
      await seedCached(h, ['t1']);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.queueError = down;
      h.api.feedbackError = down;
      await h.engine.refresh(); // enter offline
      await h.engine.toggleLike();
      expect(h.engine.liked, isTrue, reason: 'the intent reflects regardless');
      expect(h.engine.status, contains('Queued for sync'));
      expect(h.pending.list().single.type, 'like');
      expect(await h.cache.getFlag('t1'), (liked: true, disliked: false),
          reason: 'the durable flag mirror still writes through');
      h.dispose();
    });
  });

  group('recovery probe', () {
    test('a 5xx answer keeps the outage going; a non-5xx exits', () async {
      final h = Harness();
      await seedCached(h, ['t1']);
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.queueError =
          LocastException(LocastErrorKind.server, 'boom', status: 503);
      await h.engine.refresh(); // enter offline
      await h.engine.recheckServerRecovery();
      expect(h.engine.offlineMode, isTrue, reason: 'still down');
      h.api.queueError =
          LocastException(LocastErrorKind.auth, 'auth', status: 401);
      await h.engine.recheckServerRecovery();
      expect(h.engine.offlineMode, isFalse,
          reason: 'a 401 counts as recovered; the refresh routes to auth');
      h.dispose();
    });
  });
}