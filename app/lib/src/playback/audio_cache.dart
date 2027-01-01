// Native audio cache (android-app design D5 / ts/cache.ts reference):
// whole-file audio on app-specific storage, keyed by (endpoint, user) —
// the PWA's same-origin assumption does not exist natively. One blob
// per track with its quality as metadata; replacement writes the new
// blob first and only swaps the record after success (temp+rename —
// the native atomic `put`), so a failed write never deletes the
// existing cached track.
//
// Cap enforcement is through the write path (Decision 7): a disk-full
// failure evicts unpinned tracks (stale prefetched first, then
// least-likely-to-play-next) and retries once; repeated failures
// surface `CacheWriteResult.quota` — never a silent playback failure.
// The user cap (100–2000 MB, default 250, per device+endpoint) is what
// we enforce; platform storage limits are the advisory outer bound.

import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter/foundation.dart';

import 'cache_policy.dart';

/// Metadata for one cached track (no blob payload).
class CacheRecord {
  final String trackId;
  final int quality; // kbps rung the blob was transcoded at
  final int size; // blob bytes (cap accounting)
  final bool pinned;
  final int addedAt; // epoch ms, first cached
  final int lastUsed; // epoch ms, last playback from cache
  final String? title;
  final String? artist;
  final String? album;
  final List<String> pickReason;

  const CacheRecord({
    required this.trackId,
    required this.quality,
    required this.size,
    required this.pinned,
    required this.addedAt,
    required this.lastUsed,
    this.title,
    this.artist,
    this.album,
    this.pickReason = const [],
  });

  factory CacheRecord.fromJson(String trackId, Map<String, dynamic> json) =>
      CacheRecord(
        trackId: trackId,
        quality: (json['quality'] as num?)?.toInt() ?? 0,
        size: (json['size'] as num?)?.toInt() ?? 0,
        pinned: json['pinned'] == true,
        addedAt: (json['addedAt'] as num?)?.toInt() ?? 0,
        lastUsed: (json['lastUsed'] as num?)?.toInt() ?? 0,
        title: json['title'] as String?,
        artist: json['artist'] as String?,
        album: json['album'] as String?,
        pickReason: (json['pickReason'] as List<dynamic>? ?? const [])
            .map((e) => e.toString())
            .toList(),
      );

  Map<String, dynamic> toJson() => {
        'quality': quality,
        'size': size,
        'pinned': pinned,
        'addedAt': addedAt,
        'lastUsed': lastUsed,
        'title': title,
        'artist': artist,
        'album': album,
        'pickReason': pickReason,
      };
}

/// One upcoming entry in the queue mirror.
class MirrorItem {
  final String trackId;
  final List<String> pickReason;

  const MirrorItem(this.trackId, this.pickReason);
}

/// The queue mirror (Decision 7): offline playback needs the queue
/// order + pick reasons when the server is unreachable.
class QueueMirror {
  final String? nowPlaying;
  final List<MirrorItem> upcoming;
  final int updatedAt;

  const QueueMirror({
    this.nowPlaying,
    this.upcoming = const [],
    required this.updatedAt,
  });
}

/// Write-path outcome (Decision 7): `quota` = device storage critically
/// low even after eviction — the caller surfaces distinct guidance.
enum CacheWriteResult { ok, quota }

/// Filesystem-safe directory/file name component.
String _safe(String raw) => raw.replaceAll(RegExp(r'[^A-Za-z0-9._-]'), '_');

/// Endpoint directory name: readable origin + a stable djb2 suffix so
/// two origins that sanitize alike never share a cache.
String endpointCacheKey(String baseUrl) {
  var hash = 5381;
  for (final unit in baseUrl.codeUnits) {
    hash = ((hash << 5) + hash + unit) & 0xFFFFFFFF;
  }
  return '${_safe(baseUrl)}_$hash';
}

class AudioCache {
  /// Per device+endpoint (the cap is a device setting); cache/mirror/
  /// flag state is per user inside it (design D5).
  final Directory endpointDir;
  final Directory userDir;
  final Directory blobsDir;

  AudioCache({required this.endpointDir, required String userId})
      : userDir = Directory('${endpointDir.path}/users/${_safe(userId)}'),
        blobsDir = Directory('${endpointDir.path}/users/${_safe(userId)}/blobs') {
    blobsDir.createSync(recursive: true);
  }

  factory AudioCache.create(
    Directory supportRoot,
    String endpointBaseUrl,
    String userId,
  ) =>
      AudioCache(
        endpointDir:
            Directory('${supportRoot.path}/cache/${endpointCacheKey(endpointBaseUrl)}'),
        userId: userId,
      );

  File get _recordsFile => File('${userDir.path}/records.json');
  File get _settingsFile => File('${endpointDir.path}/settings.json');
  File get _mirrorFile => File('${userDir.path}/queue-mirror.json');
  File get _flagsFile => File('${userDir.path}/flags.json');
  File get _playsFile => File('${userDir.path}/plays.json');

  File _blobFile(String trackId) => File('${blobsDir.path}/${_safe(trackId)}.bin');

  // ------------------------------------------------------------- plumbing

  static Future<Map<String, dynamic>> _readJson(File file) async {
    try {
      final raw = await file.readAsString();
      final decoded = jsonDecode(raw);
      return decoded is Map<String, dynamic> ? decoded : <String, dynamic>{};
    } on FileSystemException {
      return <String, dynamic>{};
    } on FormatException {
      // Corrupt state degrades to empty, never crashes playback.
      return <String, dynamic>{};
    }
  }

  static Future<void> _writeJsonAtomic(File file, Object data) async {
    final tmp = File('${file.path}.tmp');
    await tmp.writeAsString(jsonEncode(data), flush: true);
    await tmp.rename(file.path);
  }

  Future<Map<String, CacheRecord>> _readRecords() async {
    final raw = await _readJson(_recordsFile);
    return {
      for (final entry in raw.entries)
        if (entry.value is Map<String, dynamic>)
          entry.key: CacheRecord.fromJson(entry.key, entry.value as Map<String, dynamic>),
    };
  }

  Future<void> _writeRecords(Map<String, CacheRecord> records) =>
      _writeJsonAtomic(_recordsFile,
          {for (final e in records.entries) e.key: e.value.toJson()});

  // ------------------------------------------------------------- records

  /// Cached-track metadata (no blobs), sorted by track id (ts parity).
  Future<List<CacheRecord>> listCached() async {
    final records = await _readRecords();
    final list = records.values.toList()
      ..sort((a, b) => a.trackId.compareTo(b.trackId));
    return list;
  }

  Future<CacheRecord?> meta(String trackId) async =>
      (await _readRecords())[trackId];

  /// The cached blob's path when the track is cached and the file is
  /// present — the cache-first playback input.
  Future<String?> cachedFilePath(String trackId) async {
    final records = await _readRecords();
    if (!records.containsKey(trackId)) return null;
    final file = _blobFile(trackId);
    return file.existsSync() ? file.path : null;
  }

  /// Store a whole-file blob (replacement semantics: an existing
  /// record's `pinned`/`addedAt`/`lastUsed` survive; the temp+rename
  /// swap is atomic — a failed write never removes the old blob).
  Future<CacheWriteResult> put({
    required String trackId,
    required int quality,
    required Uint8List bytes,
    String? title,
    String? artist,
    String? album,
    List<String> pickReason = const [],
  }) async {
    final records = await _readRecords();
    final existing = records[trackId];
    final now = DateTime.now().millisecondsSinceEpoch;
    final record = CacheRecord(
      trackId: trackId,
      quality: quality,
      size: bytes.length,
      pinned: existing?.pinned ?? false,
      addedAt: existing?.addedAt ?? now,
      lastUsed: existing?.lastUsed ?? 0,
      title: title,
      artist: artist,
      album: album,
      pickReason: pickReason,
    );
    Future<void> writeBlob() async {
      final tmp = File('${_blobFile(trackId).path}.tmp');
      await tmp.writeAsBytes(bytes, flush: true);
      await tmp.rename(_blobFile(trackId).path);
    }

    try {
      await writeBlob();
    } on FileSystemException {
      // Disk full (Decision 7): evict unpinned, retry once.
      await evictToCap();
      try {
        await writeBlob();
      } on FileSystemException {
        return CacheWriteResult.quota;
      }
    }
    records[trackId] = record;
    await _writeRecords(records);
    await evictToCap(); // proactive enforcement after a successful write
    return CacheWriteResult.ok;
  }

  Future<void> delete(String trackId) async {
    final records = await _readRecords();
    records.remove(trackId);
    await _writeRecords(records);
    final file = _blobFile(trackId);
    if (file.existsSync()) await file.delete();
  }

  /// Stamp `lastUsed` (playback from cache).
  Future<void> touch(String trackId) async {
    final records = await _readRecords();
    final rec = records[trackId];
    if (rec == null) return;
    records[trackId] = CacheRecord(
      trackId: rec.trackId,
      quality: rec.quality,
      size: rec.size,
      pinned: rec.pinned,
      addedAt: rec.addedAt,
      lastUsed: DateTime.now().millisecondsSinceEpoch,
      title: rec.title,
      artist: rec.artist,
      album: rec.album,
      pickReason: rec.pickReason,
    );
    await _writeRecords(records);
  }

  /// Pin/unpin (Decision 7): pinned tracks are protected from
  /// eviction. Nothing cached → nothing to pin.
  Future<void> pin(String trackId, bool pinned) async {
    final records = await _readRecords();
    final rec = records[trackId];
    if (rec == null) return;
    records[trackId] = CacheRecord(
      trackId: rec.trackId,
      quality: rec.quality,
      size: rec.size,
      pinned: pinned,
      addedAt: rec.addedAt,
      lastUsed: rec.lastUsed,
      title: rec.title,
      artist: rec.artist,
      album: rec.album,
      pickReason: rec.pickReason,
    );
    await _writeRecords(records);
  }

  // ------------------------------------------------------- cap / eviction

  Future<int> getCapMb() async {
    final settings = await _readJson(_settingsFile);
    final mb = (settings['capMb'] as num?)?.toInt();
    return mb != null ? clampCapMb(mb) : defaultCapMb;
  }

  /// User-settable cap (per device, Decision 7): clamped to the
  /// bounds, persisted, and enforced immediately (a lowered cap may
  /// require unpins — the caller surfaces the pinned-over-cap warning).
  Future<int> setCapMb(int mb) async {
    final clamped = clampCapMb(mb);
    await _writeJsonAtomic(_settingsFile, {'capMb': clamped});
    await evictToCap();
    return clamped;
  }

  /// Evict unpinned tracks until the user cache fits the cap.
  Future<void> evictToCap({int? capBytesOverride}) async {
    final capMb = await getCapMb();
    final capBytes = capBytesOverride ?? capMb * 1024 * 1024;
    final records = await _readRecords();
    if (records.isEmpty) return;
    final total = records.values.fold<int>(0, (sum, r) => sum + r.size);
    if (total <= capBytes) return;
    final mirror = await loadQueueMirror();
    final upcoming = mirror?.upcoming.map((u) => u.trackId).toList() ?? const [];
    final candidates = records.values.map((r) {
      final idx = upcoming.indexOf(r.trackId);
      return EvictCandidate(
        trackId: r.trackId,
        pinned: r.pinned,
        lastUsed: r.lastUsed,
        size: r.size,
        upcomingIndex: idx >= 0 ? idx : null,
      );
    }).toList();
    for (final victim in planEviction(candidates, total, capBytes)) {
      records.remove(victim.trackId);
      final file = _blobFile(victim.trackId);
      if (file.existsSync()) {
        try {
          await file.delete();
        } on FileSystemException catch (err) {
          debugPrint('cache: eviction delete failed for ${victim.trackId}: $err');
        }
      }
    }
    await _writeRecords(records);
  }

  /// True when pinned tracks alone exceed the cap (Decision 7: warn
  /// and require unpins — never evict pinned content).
  Future<bool> pinnedOverCap() async {
    final capBytes = (await getCapMb()) * 1024 * 1024;
    final records = await _readRecords();
    final pinned = records.values
        .where((r) => r.pinned)
        .fold<int>(0, (sum, r) => sum + r.size);
    return pinned > capBytes;
  }

  // ------------------------------------------------------- queue mirror

  Future<void> saveQueueMirror(
    String? nowPlaying,
    List<MirrorItem> upcoming,
  ) async {
    final mirror = {
      'nowPlaying': nowPlaying,
      'upcoming': [
        for (final u in upcoming)
          {'trackId': u.trackId, 'pickReason': u.pickReason},
      ],
      'updatedAt': DateTime.now().millisecondsSinceEpoch,
    };
    await _writeJsonAtomic(_mirrorFile, mirror);
  }

  /// Null when no mirror is stored (ts parity: `loadQueueMirror`
  /// returns undefined when the record is absent).
  Future<QueueMirror?> loadQueueMirror() async {
    if (!_mirrorFile.existsSync()) return null;
    final raw = await _readJson(_mirrorFile);
    if (raw.isEmpty) return null;
    final upcoming = (raw['upcoming'] as List<dynamic>? ?? const [])
        .whereType<Map<String, dynamic>>()
        .map((e) => MirrorItem(
              e['trackId'] as String? ?? '',
              (e['pickReason'] as List<dynamic>? ?? const [])
                  .map((r) => r.toString())
                  .toList(),
            ))
        .toList();
    return QueueMirror(
      nowPlaying: raw['nowPlaying'] as String?,
      upcoming: upcoming,
      updatedAt: (raw['updatedAt'] as num?)?.toInt() ?? 0,
    );
  }

  // ------------------------------------------------------ flags / plays

  /// Null when the track has no stored flag record.
  Future<({bool liked, bool disliked})?> getFlag(String trackId) async {
    final raw = await _readJson(_flagsFile);
    final entry = raw[trackId];
    if (entry is! Map<String, dynamic>) return null;
    return (liked: entry['liked'] == true, disliked: entry['disliked'] == true);
  }

  Future<void> setFlag(
    String trackId, {
    bool? liked,
    bool? disliked,
  }) async {
    final raw = await _readJson(_flagsFile);
    final existing = raw[trackId] is Map<String, dynamic>
        ? raw[trackId] as Map<String, dynamic>
        : <String, dynamic>{};
    raw[trackId] = {
      'liked': liked ?? existing['liked'] == true,
      'disliked': disliked ?? existing['disliked'] == true,
    };
    await _writeJsonAtomic(_flagsFile, raw);
  }

  /// Recent-play timestamps (offline selection: "not-recently-played",
  /// no immediate repeats — Decision 7).
  Future<void> recordPlay(String trackId) async {
    final raw = await _readJson(_playsFile);
    raw[trackId] = DateTime.now().millisecondsSinceEpoch;
    await _writeJsonAtomic(_playsFile, raw);
  }

  Future<Map<String, int>> getRecentPlays() async {
    final raw = await _readJson(_playsFile);
    return {
      for (final entry in raw.entries)
        if (entry.value is num) entry.key: (entry.value as num).toInt(),
    };
  }

  // ------------------------------------------------- selection (D5 port)

  /// The offline selection order over the current cache (Decision 7 /
  /// task 5.1 input): pinned LRU, prefetched in queue-mirror order,
  /// then liked / not-recently-played others.
  Future<List<String>> offlineOrder({String? exclude}) async {
    final records = await _readRecords();
    final mirror = await loadQueueMirror();
    final flags = <String, ({bool liked, bool disliked})>{};
    final rawFlags = await _readJson(_flagsFile);
    for (final entry in rawFlags.entries) {
      if (entry.value is Map<String, dynamic>) {
        flags[entry.key] = (
          liked: (entry.value as Map<String, dynamic>)['liked'] == true,
          disliked: (entry.value as Map<String, dynamic>)['disliked'] == true,
        );
      }
    }
    final plays = await getRecentPlays();
    return offlineSelectionOrder(
      records.values
          .map((r) =>
              OfflineRecord(trackId: r.trackId, pinned: r.pinned, lastUsed: r.lastUsed))
          .toList(),
      mirror?.upcoming.map((u) => u.trackId).toList() ?? const [],
      flags,
      plays,
      exclude,
    );
  }
}