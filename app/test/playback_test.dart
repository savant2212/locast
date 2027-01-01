// Task 3.1 gates: advance / feedback / pending logic as plain dart
// tests over the engine's injectable interfaces (ts/player.ts semantics:
// advance = natural completion with 409-stale refetch; skip = feedback
// event with listen context mirrored before sending; like/dislike
// toggles; previoustrack detour rule).

import 'package:flutter_test/flutter_test.dart';
import 'package:locast/src/net/locast_client.dart';
import 'package:locast/src/net/session_store.dart';
import 'package:locast/src/playback/engine.dart';
import 'package:locast/src/playback/feedback.dart';
import 'package:locast/src/playback/history.dart';
import 'package:locast/src/playback/quality.dart';

class FakeApi implements QueueApi {
  QueueResponse queue = QueueResponse();
  Object? queueError;
  AdvanceResult advanceResult = AdvanceResult();
  Object? advanceError;
  final advanceCalls = <(String, String, int)>[];
  final feedback = <FeedbackEvent>[];
  Object? feedbackError;
  final Map<String, TrackDetail> meta = {};

  @override
  Future<QueueResponse> fetchQueue() async {
    if (queueError != null) throw queueError!;
    return queue;
  }

  @override
  Future<AdvanceResult> advance(
      String trackId, String eventId, int clientTimestamp) async {
    advanceCalls.add((trackId, eventId, clientTimestamp));
    if (advanceError != null) throw advanceError!;
    return advanceResult;
  }

  @override
  Future<void> postFeedback(FeedbackEvent event) async {
    feedback.add(event);
    if (feedbackError != null) throw feedbackError!;
  }

  @override
  Future<TrackDetail?> trackMeta(String trackId) async => meta[trackId];

  @override
  String streamUrl(String trackId, int qualityKbps) =>
      'http://server/api/stream/$trackId?quality=$qualityKbps';
}

class FakeAudio implements AudioBackend {
  final played = <String>[];
  final files = <String>[];
  final seeks = <int>[];
  int pauses = 0;
  int resumes = 0;
  int stops = 0;
  int _positionMs = 0;
  int? _durationMs;
  bool _playing = false;
  void Function()? _onEnded;
  void Function()? _onStateChanged;

  @override
  Future<void> playUrl(String url) async {
    played.add(url);
    _playing = true;
  }

  @override
  Future<void> playFile(String path) async {
    files.add(path);
    _playing = true;
  }

  @override
  Future<void> pause() async {
    pauses++;
    _playing = false;
  }

  @override
  Future<void> resume() async {
    resumes++;
    _playing = true;
  }

  @override
  Future<void> seekTo(int positionMs) async => seeks.add(positionMs);

  @override
  Future<void> stop() async {
    stops++;
    _playing = false;
  }

  @override
  int get positionMs => _positionMs;

  @override
  int? get durationMs => _durationMs;

  @override
  bool get playing => _playing;

  @override
  set onEnded(void Function() handler) => _onEnded = handler;

  @override
  set onStateChanged(void Function() handler) => _onStateChanged = handler;

  void triggerEnded() => _onEnded?.call();

  /// Position/play-state tick as the platform player would emit it.
  void tick() => _onStateChanged?.call();
}

class Harness {
  final api = FakeApi();
  final audio = FakeAudio();
  final pending = PendingFeedbackStore(InMemoryKeyValueStore());
  final history = PlayHistory.load(InMemoryKeyValueStore());

  late final PlayerEngine engine = PlayerEngine(
    api: api,
    audio: audio,
    pending: pending,
    history: history,
  );
}

void main() {
  group('quality ladder (ts/quality.ts)', () {
    test('no measurement → default rung', () {
      expect(selectQuality(null), 192);
      expect(selectQuality(0), 192);
      expect(selectQuality(-5), 192);
      expect(selectQuality(double.nan), 192);
    });

    test('abundant throughput → top rung', () {
      expect(selectQuality(300 * 1000), 256);
    });

    test('scarce traffic floors at the lowest rung', () {
      expect(selectQuality(1000), 64);
    });

    test('middle rungs fit within the safety fraction', () {
      // 20000 B/s * 0.8 = 16000 B/s: 64 (8000) and 128 (16000) fit.
      expect(selectQuality(20000), 128);
      // 30000 B/s * 0.8 = 24000 B/s: 192 (24000) fits.
      expect(selectQuality(30000), 192);
    });

    test('EWMA ignores invalid samples and leads with the latest', () {
      expect(updateMeasured(null, 500), 500);
      expect(updateMeasured(100, -1), 100);
      expect(updateMeasured(100, double.nan), 100);
      // (1 - 0.4) * 100 + 0.4 * 200 = 140
      expect(updateMeasured(100, 200), 140);
    });
  });

  group('pending feedback mirror', () {
    test('add / list / remove round-trips', () async {
      final store = PendingFeedbackStore(InMemoryKeyValueStore());
      final ev = FeedbackEvent(
        eventId: 'e1',
        clientTimestamp: 1,
        trackId: 't1',
        type: 'skip',
        listenedPositionMs: 5000,
        pickReason: const ['recent'],
      );
      await store.add(ev);
      expect(store.list().single.eventId, 'e1');
      await store.remove('e1');
      expect(store.list(), isEmpty);
    });

    test('corrupt storage degrades to empty, not a crash', () async {
      final kv = InMemoryKeyValueStore();
      await kv.set('flutter.playback.pending.v1', 'not json');
      final store = PendingFeedbackStore(kv);
      expect(store.list(), isEmpty);
    });

    test('event ids are uuid-shaped and unique', () {
      final ids = {for (var i = 0; i < 50; i++) newEventId()};
      expect(ids.length, 50);
      expect(ids.first, matches(RegExp(r'^[0-9a-f]{8}-[0-9a-f]{4}-4'
          r'[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$')));
    });
  });

  group('play history', () {
    test('consecutive duplicates do not extend the stack', () {
      final history = PlayHistory.load(InMemoryKeyValueStore());
      history.push('t1');
      history.push('t1');
      history.push('t2');
      expect(history.items, ['t1', 't2']);
    });

    test('previous() walks the stack, never onto the current track', () {
      final history = PlayHistory.load(InMemoryKeyValueStore());
      expect(history.previous('t1'), isNull);
      history.push('t1');
      history.push('t2');
      expect(history.previous('t2'), 't1');
      expect(history.previous('t1'), isNull); // equals current
    });

    test('cap keeps the most recent entries', () {
      final history = PlayHistory.load(InMemoryKeyValueStore());
      for (var i = 0; i < 25; i++) {
        history.push('t$i');
      }
      expect(history.items.length, historyCap);
      expect(history.items.last, 't24');
      expect(history.items.first, 't5');
    });
  });

  group('PlayerEngine', () {
    test('refresh follows the head and streams at the default rung',
        () async {
      final h = Harness();
      h.api.queue = QueueResponse(
        nowPlaying: 't1',
        upcoming: [UpcomingItem('t2', ['recent'])],
        queueDepth: 2,
      );
      await h.engine.refresh();
      expect(h.engine.current?.trackId, 't1');
      expect(h.engine.queueDepth, 2);
      expect(h.audio.played.single,
          contains('/api/stream/t1?quality=192'));
      expect(h.history.items, ['t1']);
    });

    test('ended advances and loads the promoted head', () async {
      final h = Harness();
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.advanceResult = AdvanceResult(nowPlaying: 't2');
      h.audio.triggerEnded();
      await Future<void>.delayed(Duration.zero);
      expect(h.api.advanceCalls.single.$1, 't1');
      expect(h.api.advanceCalls.single.$2,
          matches(RegExp(r'^[0-9a-f]{8}-')));
      expect(h.engine.current?.trackId, 't2');
    });

    test('stale advance (409) refetches and follows the new head', () async {
      final h = Harness();
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.advanceResult = AdvanceResult(stale: true);
      h.api.queue = QueueResponse(nowPlaying: 't3');
      h.audio.triggerEnded();
      await Future<void>.delayed(Duration.zero);
      expect(h.engine.current?.trackId, 't3');
    });

    test('skip carries listen context and acks the mirror', () async {
      final h = Harness();
      h.api.queue = QueueResponse(
        nowPlaying: 't1',
        upcoming: [UpcomingItem('t1', ['recent'])],
      );
      await h.engine.refresh();
      h.audio._positionMs = 5000;
      h.audio._durationMs = 10000;
      await h.engine.onSkip();
      final sent = h.api.feedback.single;
      expect(sent.type, 'skip');
      expect(sent.listenedPositionMs, 5000);
      expect(sent.durationMs, 10000);
      expect(sent.pickReason, ['recent']);
      expect(h.pending.list(), isEmpty, reason: 'ack cleans the mirror');
    });

    test('a failed skip keeps exactly one mirror record', () async {
      final h = Harness();
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.feedbackError = LocastException(
          LocastErrorKind.server, 'boom', status: 500);
      await h.engine.onSkip();
      expect(h.pending.list().length, 1,
          reason: 'the mirror is the single record of this skip');
      expect(h.engine.status, startsWith('Skip failed'));
    });

    test('like/dislike toggle sends the pinned event types', () async {
      final h = Harness();
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      await h.engine.toggleLike();
      expect(h.api.feedback.last.type, 'like');
      expect(h.engine.liked, isTrue);
      await h.engine.toggleLike();
      expect(h.api.feedback.last.type, 'like_removed');
      expect(h.engine.liked, isFalse);
      await h.engine.toggleDislike();
      expect(h.api.feedback.last.type, 'dislike');
      expect(h.engine.disliked, isTrue);
    });

    test('a failed like leaves the local flag untouched', () async {
      final h = Harness();
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.feedbackError =
          LocastException(LocastErrorKind.server, 'boom', status: 500);
      await h.engine.toggleLike();
      expect(h.engine.liked, isFalse);
      expect(h.engine.status, startsWith('Like failed'));
    });

    test('previous restarts under 10s, detours over it (D4)', () async {
      final h = Harness();
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.audio._positionMs = 5000;
      await h.engine.onPrevious();
      expect(h.audio.seeks, [0]);
      expect(h.audio.resumes, 1);
      expect(h.engine.detourReturn, isNull);

      // Promote to t2, get past the restart window, then detour.
      h.api.queue = QueueResponse(nowPlaying: 't2');
      await h.engine.refresh();
      h.audio._positionMs = 20000;
      await h.engine.onPrevious();
      expect(h.engine.detourReturn, 't2');
      expect(h.audio.played.last, contains('/api/stream/t1'));
      expect(h.history.items, ['t1', 't2'],
          reason: 'a detour does not extend the history');

      // The detour ending restores the queue head without an advance.
      h.api.queue = QueueResponse(nowPlaying: 't3');
      h.audio.triggerEnded();
      await Future<void>.delayed(Duration.zero);
      expect(h.engine.detourReturn, isNull);
      expect(h.engine.current?.trackId, 't3');
      expect(h.api.advanceCalls, isEmpty,
          reason: 'the detour sits outside the server queue');
    });

    test('empty queue stops playback with the honest status', () async {
      final h = Harness();
      h.api.queue = QueueResponse(nowPlaying: 't1');
      await h.engine.refresh();
      h.api.queue = QueueResponse();
      await h.engine.refresh();
      expect(h.engine.current, isNull);
      expect(h.audio.stops, 1);
      expect(h.engine.status, contains('Queue is empty'));
    });
  });
}