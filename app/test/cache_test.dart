// Task 4.1 gates: selection/eviction/upgrade policy (the pure D5 port),
// the file-backed cache store, the engine's cache-first playback path
// and the prefetch/upgrade driver — plain dart tests over temp dirs.

import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:locast/src/net/session_store.dart';
import 'package:locast/src/playback/audio_cache.dart';
import 'package:locast/src/playback/cache_policy.dart';
import 'package:locast/src/playback/engine.dart';
import 'package:locast/src/playback/feedback.dart';
import 'package:locast/src/playback/history.dart';
import 'package:locast/src/playback/prefetch.dart';

// ---------------------------------------------------------------- fakes

class FakeApi implements QueueApi {
  QueueResponse queue = QueueResponse();
  Object? metaError;
  bool metaNull = false;

  @override
  Future<QueueResponse> fetchQueue() async => queue;

  @override
  Future<AdvanceResult> advance(
          String trackId, String eventId, int clientTimestamp) async =>
      AdvanceResult(nowPlaying: null);

  @override
  Future<void> postFeedback(FeedbackEvent event) async {}

  @override
  Future<TrackDetail?> trackMeta(String trackId) async {
    if (metaError != null) throw metaError!;
    if (metaNull) return null; // the production adapter's offline shape
    return TrackDetail(trackId: trackId, title: 'T-$trackId');
  }

  @override
  String streamUrl(String trackId, int qualityKbps) =>
      'https://x/api/stream/$trackId?quality=$qualityKbps';
}

class FakeAudio implements AudioBackend {
  final played = <String>[];
  final files = <String>[];
  bool _playing = false;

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
  Future<void> pause() async => _playing = false;

  @override
  Future<void> resume() async => _playing = true;

  @override
  Future<void> seekTo(int positionMs) async {}

  @override
  Future<void> stop() async => _playing = false;

  @override
  int get positionMs => 0;

  @override
  int? get durationMs => null;

  @override
  bool get playing => _playing;

  @override
  set onEnded(void Function() handler) {}

  @override
  set onStateChanged(void Function() handler) {}
}

AudioCache tempCache(Directory root) =>
    AudioCache(endpointDir: Directory('${root.path}/endpoint'), userId: 'u1');

Uint8List bytesOf(int n) => Uint8List(n);

/// The engine's cache bookkeeping (touch/recordPlay/mirror) is
/// best-effort fire-and-forget — playback never waits for it — so
/// tests settle on the durable state instead of asserting instantly.
Future<void> settle(Future<bool> Function() cond) async {
  final deadline = DateTime.now().add(const Duration(seconds: 2));
  while (DateTime.now().isBefore(deadline)) {
    if (await cond()) return;
    await Future.delayed(const Duration(milliseconds: 10));
  }
}

void main() {
  // ------------------------------------------------------- policy (pure)

  group('clampCapMb', () {
    test('bounds are the Decision 7 range', () {
      expect(clampCapMb(50), minCapMb);
      expect(clampCapMb(250), 250);
      expect(clampCapMb(2000), maxCapMb);
      expect(clampCapMb(5000), maxCapMb);
    });
  });

  group('evictionOrder', () {
    test('pinned tracks are never candidates', () {
      final order = evictionOrder([
        const EvictCandidate(
            trackId: 'p', pinned: true, lastUsed: 1, size: 10),
        const EvictCandidate(
            trackId: 's', pinned: false, lastUsed: 2, size: 10),
      ]);
      expect(order.map((c) => c.trackId), ['s']);
    });

    test('stale prefetched go first, oldest lastUsed first', () {
      final order = evictionOrder([
        const EvictCandidate(
            trackId: 'q1', pinned: false, lastUsed: 5, size: 10, upcomingIndex: 0),
        const EvictCandidate(
            trackId: 's2', pinned: false, lastUsed: 30, size: 10),
        const EvictCandidate(
            trackId: 's1', pinned: false, lastUsed: 10, size: 10),
      ]);
      expect(order.map((c) => c.trackId), ['s1', 's2', 'q1']);
    });

    test('queued tracks drop tail-first, oldest-used tie-break', () {
      final order = evictionOrder([
        const EvictCandidate(
            trackId: 'q0', pinned: false, lastUsed: 1, size: 10, upcomingIndex: 0),
        const EvictCandidate(
            trackId: 'q2', pinned: false, lastUsed: 20, size: 10, upcomingIndex: 2),
        const EvictCandidate(
            trackId: 'q1', pinned: false, lastUsed: 20, size: 10, upcomingIndex: 1),
      ]);
      expect(order.map((c) => c.trackId), ['q2', 'q1', 'q0']);
    });
  });

  group('planEviction', () {
    test('empty when already under cap', () {
      final plan = planEviction(
        [const EvictCandidate(
            trackId: 's', pinned: false, lastUsed: 1, size: 10)],
        50,
        100,
      );
      expect(plan, isEmpty);
    });

    test('a prefix until under cap', () {
      final plan = planEviction(
        [
          const EvictCandidate(
              trackId: 's1', pinned: false, lastUsed: 1, size: 40),
          const EvictCandidate(
              trackId: 's2', pinned: false, lastUsed: 2, size: 40),
          const EvictCandidate(
              trackId: 's3', pinned: false, lastUsed: 3, size: 40),
        ],
        100,
        30,
      );
      expect(plan.map((c) => c.trackId), ['s1', 's2']);
    });

    test('under-delivers when only pinned remain', () {
      final plan = planEviction(
        [const EvictCandidate(
            trackId: 'p', pinned: true, lastUsed: 1, size: 100)],
        100,
        10,
      );
      expect(plan, isEmpty);
    });
  });

  group('needsUpgrade', () {
    test('only upcoming tracks below the floor qualify', () {
      expect(
          needsUpgrade(trackId: 'a', quality: 64, upcoming: ['a', 'b']), isTrue);
      expect(
          needsUpgrade(trackId: 'z', quality: 64, upcoming: ['a', 'b']), isFalse);
      expect(
          needsUpgrade(trackId: 'a', quality: 192, upcoming: ['a']), isFalse);
      expect(
          needsUpgrade(
              trackId: 'a', quality: 128, upcoming: ['a'], minKbps: 192),
          isTrue);
    });
  });

  group('offlineSelectionOrder', () {
    final recs = [
      const OfflineRecord(trackId: 'pin-new', pinned: true, lastUsed: 200),
      const OfflineRecord(trackId: 'pin-old', pinned: true, lastUsed: 100),
      const OfflineRecord(trackId: 'q2', pinned: false, lastUsed: 5),
      const OfflineRecord(trackId: 'q0', pinned: false, lastUsed: 6),
      const OfflineRecord(trackId: 'plain-liked', pinned: false, lastUsed: 7),
      const OfflineRecord(trackId: 'plain-old', pinned: false, lastUsed: 8),
      const OfflineRecord(trackId: 'plain-fresh', pinned: false, lastUsed: 9),
    ];
    const upcoming = ['q0', 'q2'];

    test('pinned LRU, then queue-mirror order, then liked/not-recent', () {
      final order = offlineSelectionOrder(
        recs,
        upcoming,
        {'plain-liked': (liked: true, disliked: false)},
        {'plain-old': 10, 'plain-fresh': 999},
        null,
      );
      expect(order, [
        'pin-old', // pinned, least recently used first
        'pin-new',
        'q0', // prefetched upcoming in queue order
        'q2',
        'plain-liked', // liked first
        'plain-old', // then not-recently-played (10 < 999)
        'plain-fresh',
      ]);
    });

    test('exclude drops the track when others remain', () {
      final order = offlineSelectionOrder(recs, upcoming, {}, {}, 'q0');
      expect(order, isNot(contains('q0')));
      expect(order, hasLength(recs.length - 1));
    });

    test('exclude is kept when it is all there is', () {
      final order = offlineSelectionOrder(
        [const OfflineRecord(trackId: 'only', pinned: false, lastUsed: 1)],
        [],
        {},
        {},
        'only',
      );
      expect(order, ['only']);
    });
  });

  // ------------------------------------------------------ file store

  group('AudioCache store', () {
    late Directory root;
    late AudioCache cache;

    setUp(() {
      root = Directory.systemTemp.createTempSync('locast-cache-test');
      cache = tempCache(root);
    });
    tearDown(() {
      if (root.existsSync()) root.deleteSync(recursive: true);
    });

    test('put → list/meta/cachedFilePath, blob intact', () async {
      final res = await cache.put(
        trackId: 't1',
        quality: 192,
        bytes: bytesOf(1234),
        title: 'Title',
        artist: 'Artist',
        pickReason: ['discovery'],
      );
      expect(res, CacheWriteResult.ok);
      final listed = await cache.listCached();
      expect(listed.single.trackId, 't1');
      expect(listed.single.quality, 192);
      expect(listed.single.size, 1234);
      expect(listed.single.title, 'Title');
      expect(listed.single.pickReason, ['discovery']);
      final path = await cache.cachedFilePath('t1');
      expect(path, isNotNull);
      expect(File(path!).lengthSync(), 1234);
      expect(await cache.cachedFilePath('nope'), isNull);
    });

    test('replacement keeps pinned/addedAt/lastUsed, updates the blob',
        () async {
      await cache.put(trackId: 't1', quality: 64, bytes: bytesOf(10));
      await cache.pin('t1', true);
      await cache.touch('t1');
      await cache.put(trackId: 't1', quality: 192, bytes: bytesOf(20));
      final rec = (await cache.meta('t1'))!;
      expect(rec.quality, 192);
      expect(rec.size, 20);
      expect(rec.pinned, isTrue);
      expect(rec.lastUsed, greaterThan(0));
      expect(File((await cache.cachedFilePath('t1'))!).lengthSync(), 20);
    });

    test('pin on an uncached track is a no-op', () async {
      await cache.pin('ghost', true);
      expect(await cache.listCached(), isEmpty);
    });

    test('touch stamps lastUsed', () async {
      await cache.put(trackId: 't1', quality: 192, bytes: bytesOf(5));
      expect((await cache.meta('t1'))!.lastUsed, 0);
      await cache.touch('t1');
      expect((await cache.meta('t1'))!.lastUsed, greaterThan(0));
    });

    test('evictToCap drops unpinned per plan, pinned survives', () async {
      await cache.saveQueueMirror(null, [const MirrorItem('queued', [])]);
      await cache.put(trackId: 'stale', quality: 192, bytes: bytesOf(60));
      await cache.put(trackId: 'queued', quality: 192, bytes: bytesOf(60));
      await cache.put(trackId: 'pinned', quality: 192, bytes: bytesOf(60));
      await cache.pin('pinned', true);
      // total 180 > 70 cap: stale first (oldest), then queued tail.
      await cache.evictToCap(capBytesOverride: 70);
      final ids = (await cache.listCached()).map((r) => r.trackId).toList();
      expect(ids, ['pinned']);
      expect(File((await cache.cachedFilePath('pinned'))!).existsSync(), isTrue);
    });

    test('cap default/clamping', () async {
      expect(await cache.getCapMb(), defaultCapMb);
      expect(await cache.setCapMb(50), minCapMb);
      expect(await cache.getCapMb(), minCapMb);
      expect(await cache.setCapMb(5000), maxCapMb);
      expect(await cache.getCapMb(), maxCapMb);
    });

    test('pinnedOverCap', () async {
      await cache.put(trackId: 'p', quality: 192, bytes: bytesOf(10));
      expect(await cache.pinnedOverCap(), isFalse);
      await cache.pin('p', true);
      // Cap floor is 100 MB; a 10-byte pinned blob is under it.
      expect(await cache.pinnedOverCap(), isFalse);
    });

    test('queue mirror round-trip', () async {
      await cache.saveQueueMirror('np1', [
        const MirrorItem('a', ['discovery']),
        const MirrorItem('b', ['new-addition']),
      ]);
      final mirror = (await cache.loadQueueMirror())!;
      expect(mirror.nowPlaying, 'np1');
      expect(mirror.upcoming.map((u) => u.trackId), ['a', 'b']);
      expect(mirror.upcoming.first.pickReason, ['discovery']);
      expect(mirror.updatedAt, greaterThan(0));
    });

    test('flags merge and read back', () async {
      expect(await cache.getFlag('t1'), isNull);
      await cache.setFlag('t1', liked: true);
      expect(await cache.getFlag('t1'), (liked: true, disliked: false));
      await cache.setFlag('t1', disliked: true);
      expect(await cache.getFlag('t1'), (liked: true, disliked: true));
    });

    test('recent plays', () async {
      await cache.recordPlay('t1');
      final plays = await cache.getRecentPlays();
      expect(plays['t1'], greaterThan(0));
    });

    test('offlineOrder uses mirror + flags + plays', () async {
      await cache.saveQueueMirror(null, [const MirrorItem('q0', [])]);
      for (final id in ['pin', 'q0', 'plain']) {
        await cache.put(trackId: id, quality: 192, bytes: bytesOf(1));
      }
      await cache.pin('pin', true);
      await cache.setFlag('plain', liked: true);
      final order = await cache.offlineOrder();
      expect(order.first, 'pin');
      expect(order[1], 'q0');
      expect(order.last, 'plain');
    });

    test('endpoint keying separates origins', () {
      expect(endpointCacheKey('https://a.example.org'),
          isNot(endpointCacheKey('https://b.example.org')));
      expect(endpointCacheKey('https://a.example.org'),
          endpointCacheKey('https://a.example.org'));
    });
  });

  // -------------------------------------------------- engine cache-first

  group('engine cache-first (task 4.1)', () {
    late Directory root;
    late AudioCache cache;
    late FakeApi api;
    late FakeAudio audio;

    setUp(() {
      root = Directory.systemTemp.createTempSync('locast-engine-test');
      cache = tempCache(root);
      api = FakeApi();
      audio = FakeAudio();
    });
    tearDown(() {
      if (root.existsSync()) root.deleteSync(recursive: true);
    });

    PlayerEngine buildEngine() => PlayerEngine(
          api: api,
          audio: audio,
          pending: PendingFeedbackStore(InMemoryKeyValueStore()),
          history: PlayHistory.load(InMemoryKeyValueStore()),
          cache: cache,
        );

    test('a cached track plays from the file, not the stream', () async {
      await cache.put(trackId: 't1', quality: 192, bytes: bytesOf(9));
      final engine = buildEngine();
      await engine.loadTrack('t1', const []);
      expect(audio.files, hasLength(1));
      expect(audio.played, isEmpty);
      await settle(() async => (await cache.meta('t1'))!.lastUsed > 0);
      engine.dispose();
    });

    test('an uncached track streams', () async {
      final engine = buildEngine();
      await engine.loadTrack('t1', const []);
      expect(audio.played, hasLength(1));
      expect(audio.files, isEmpty);
      engine.dispose();
    });

    test('cached track plays with metadata fetch failing (offline)', () async {
      await cache.put(
          trackId: 't1', quality: 192, bytes: bytesOf(9), title: 'Cached Title');
      // The production adapter returns null when the server is
      // unreachable (it swallows LocastException) — and may also throw.
      for (final mode in ['null', 'throw']) {
        api
          ..metaNull = mode == 'null'
          ..metaError = mode == 'throw' ? Exception('unreachable') : null;
        final engine = buildEngine();
        final before = audio.files.length;
        await engine.loadTrack('t1', const []);
        expect(audio.files.length, before + 1);
        // The cached record's metadata stands in offline.
        expect(engine.meta?.title, 'Cached Title');
        engine.dispose();
      }
      await settle(() async => (await cache.meta('t1'))!.lastUsed > 0);
    });

    test('like persists to the durable mirror and wins on reload', () async {
      final engine = buildEngine();
      await engine.loadTrack('t1', const []);
      await engine.toggleLike();
      expect(await cache.getFlag('t1'), (liked: true, disliked: false));
      engine.dispose();
      // A fresh engine over the same cache reads the stored flag.
      final audio2 = FakeAudio();
      final engine2 = PlayerEngine(
        api: api,
        audio: audio2,
        pending: PendingFeedbackStore(InMemoryKeyValueStore()),
        history: PlayHistory.load(InMemoryKeyValueStore()),
        cache: cache,
      );
      await engine2.loadTrack('t1', const []);
      expect(engine2.liked, isTrue);
      engine2.dispose();
    });

    test('recordPlay stamps completions and skips, not loads (ts parity)', () async {
      final engine = buildEngine();
      await engine.loadTrack('t1', const []);
      await engine.loadTrack('t2', const [], detour: true);
      // A load alone never stamps: ts records a play on natural
      // completion or skip, so offline selection avoids tracks the
      // user just heard/rejected — not tracks that merely started.
      await Future<void>.delayed(const Duration(milliseconds: 150));
      expect((await cache.getRecentPlays()).keys, isEmpty);
      // Natural completion stamps the completed track (current = t2).
      await engine.onEnded();
      await settle(() async => (await cache.getRecentPlays()).containsKey('t2'));
      expect((await cache.getRecentPlays()).containsKey('t2'), isTrue);
      // A skip stamps the skipped track.
      await engine.loadTrack('t3', const []);
      await engine.onSkip();
      await settle(() async => (await cache.getRecentPlays()).containsKey('t3'));
      expect((await cache.getRecentPlays()).containsKey('t3'), isTrue);
      engine.dispose();
    });

    test('refresh mirrors the queue', () async {
      api.queue = QueueResponse(
        nowPlaying: 'np',
        upcoming: [UpcomingItem('a', ['discovery'])],
        queueDepth: 3,
      );
      final engine = buildEngine();
      await engine.refresh();
      QueueMirror? mirror;
      await settle(() async {
        mirror = await cache.loadQueueMirror();
        return mirror?.nowPlaying == 'np';
      });
      expect(mirror!.nowPlaying, 'np');
      expect(mirror!.upcoming.single.trackId, 'a');
      engine.dispose();
    });
  });

  // ---------------------------------------------------- prefetch driver

  group('PrefetchDriver', () {
    late Directory root;
    late AudioCache cache;

    setUp(() {
      root = Directory.systemTemp.createTempSync('locast-prefetch-test');
      cache = tempCache(root);
    });
    tearDown(() {
      if (root.existsSync()) root.deleteSync(recursive: true);
    });

    List<UpcomingEntry> ups(List<String> ids) =>
        [for (final id in ids) (trackId: id, pickReason: const ['discovery'])];

    test('downloads the next 5 at the selected quality, skips cached',
        () async {
      await cache.put(trackId: 'b', quality: 256, bytes: bytesOf(1));
      final downloads = <String>[];
      final driver = PrefetchDriver(
        cache: cache,
        download: (id, q) async {
          downloads.add('$id@$q');
          return bytesOf(7);
        },
      );
      await driver.schedule(ups(['a', 'b', 'c', 'd', 'e', 'f']), null);
      // b already cached; a, c, d, e downloaded at the default rung.
      expect(downloads, ['a@192', 'c@192', 'd@192', 'e@192']);
      final ids = (await cache.listCached()).map((r) => r.trackId).toSet();
      expect(ids, {'a', 'b', 'c', 'd', 'e'});
    });

    test('a newer schedule supersedes an in-flight batch', () async {
      final gate = Completer<Uint8List>();
      var downloads = 0;
      final driver = PrefetchDriver(
        cache: cache,
        download: (id, q) {
          downloads++;
          return id == 'a' ? gate.future : Future.value(bytesOf(3));
        },
      );
      final batch1 = driver.schedule(ups(['a', 'b', 'c']), null);
      await Future.delayed(const Duration(milliseconds: 100));
      final batch2 = driver.schedule(ups(['x', 'y']), null);
      gate.complete(bytesOf(3));
      await batch1;
      await batch2;
      // batch1 stopped at the generation change (only 'a' attempted);
      // batch2 downloaded x and y.
      expect(downloads, 3);
    });

    test('upgrade pass raises an upcoming cached track to the floor',
        () async {
      await cache.put(trackId: 'a', quality: 64, bytes: bytesOf(2));
      await cache.put(trackId: 'z', quality: 64, bytes: bytesOf(2));
      final downloads = <String>[];
      final driver = PrefetchDriver(
        cache: cache,
        download: (id, q) async {
          downloads.add('$id@$q');
          return bytesOf(9);
        },
      );
      // Measured throughput allows 256: b and c download fresh at it,
      // then the upgrade pass raises 'a' (upcoming, below the floor) to
      // 192; 'z' is not upcoming → untouched.
      await driver.schedule(ups(['a', 'b', 'c']), 1000000);
      expect(downloads, ['b@256', 'c@256', 'a@192']);
      expect((await cache.meta('a'))!.quality, 192);
      expect((await cache.meta('z'))!.quality, 64);
    });

    test('scarce traffic leaves cached tracks as-is (no downgrade churn)',
        () async {
      await cache.put(trackId: 'a', quality: 64, bytes: bytesOf(2));
      final downloads = <String>[];
      final driver = PrefetchDriver(
        cache: cache,
        download: (id, q) async {
          downloads.add('$id@$q');
          return bytesOf(4);
        },
      );
      // 1500 B/s → selected rung 64 < the 192 floor → upgrade skipped.
      await driver.schedule(ups(['a', 'b']), 1500);
      expect((await cache.meta('a'))!.quality, 64);
      expect(downloads, ['b@64']);
    });
  });
}