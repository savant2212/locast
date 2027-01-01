// Prefetch + upgrade driver (android-app task 4.1; ts/player.ts
// `schedulePrefetch`/`runUpgradePass` reference). All network downloads
// are best-effort — playback never waits for them. A newer queue fetch
// supersedes an in-flight batch (generation guard).

import 'package:flutter/foundation.dart';

import 'audio_cache.dart';
import 'cache_policy.dart';
import 'quality.dart';

/// One upcoming queue entry as the driver sees it.
typedef UpcomingEntry = ({String trackId, List<String> pickReason});

/// Catalog metadata for a cached record (best-effort; nulls degrade
/// gracefully in the offline queue display).
typedef TrackMetaInfo = ({String? title, String? artist, String? album});

typedef TrackDownload = Future<Uint8List> Function(
    String trackId, int qualityKbps);
typedef TrackMetaFetch = Future<TrackMetaInfo?> Function(String trackId);

class PrefetchDriver {
  final AudioCache cache;
  final TrackDownload download;
  final TrackMetaFetch? fetchMeta;

  PrefetchDriver({
    required this.cache,
    required this.download,
    this.fetchMeta,
  });

  int _gen = 0;

  /// Distinct "device storage critically low" signal (Decision 7):
  /// repeated quota failures under the app cap — guidance to free
  /// space or unpin, never a silent playback failure.
  bool quotaHit = false;

  /// Auto-prefetch the next 5 upcoming tracks at the client-selected
  /// quality (Decision 7), sequentially with a generation guard.
  /// Already-cached tracks are skipped (the upgrade pass handles the
  /// >= 192 kbps floor).
  Future<void> schedule(
    List<UpcomingEntry> upcoming,
    double? measuredBps,
  ) async {
    final gen = ++_gen;
    quotaHit = false;
    final selected = selectQuality(measuredBps);
    for (final item in upcoming.take(5)) {
      if (gen != _gen) return;
      try {
        if (await cache.meta(item.trackId) != null) continue;
        debugPrint('prefetch: downloading ${item.trackId} '
            'at ${selected}kbps');
        final bytes = await download(item.trackId, selected);
        if (gen != _gen) return;
        final meta = await fetchMeta?.call(item.trackId);
        final res = await cache.put(
          trackId: item.trackId,
          quality: selected,
          bytes: bytes,
          title: meta?.title,
          artist: meta?.artist,
          album: meta?.album,
          pickReason: item.pickReason,
        );
        debugPrint('prefetch: ${item.trackId} result ${res.name} '
            '(${(bytes.length / 1024).round()} KiB)');
        if (res == CacheWriteResult.quota) {
          quotaHit = true;
          return;
        }
      } catch (err) {
        // best-effort: skip this track, keep prefetching
        debugPrint('prefetch: ${item.trackId} failed: $err');
      }
    }
    if (gen == _gen) await runUpgradePass(upcoming, measuredBps);
  }

  /// Background quality upgrade (Decision 7): raise upcoming cached
  /// tracks below the floor to >= 192 kbps — only when measured
  /// traffic allows, downloading the new blob first and replacing only
  /// after success, never downgrading, keeping the existing track on
  /// failure or quota errors.
  Future<void> runUpgradePass(
    List<UpcomingEntry> upcoming,
    double? measuredBps,
  ) async {
    final selected = selectQuality(measuredBps);
    if (selected < upgradeMinKbps) return; // scarce traffic: leave as-is
    final ids = upcoming.map((u) => u.trackId).toList();
    final recs = await cache.listCached();
    for (final rec in recs) {
      if (!needsUpgrade(
          trackId: rec.trackId, quality: rec.quality, upcoming: ids)) {
        continue;
      }
      try {
        final bytes = await download(rec.trackId, upgradeMinKbps);
        final res = await cache.put(
          trackId: rec.trackId,
          quality: upgradeMinKbps,
          bytes: bytes,
          title: rec.title,
          artist: rec.artist,
          album: rec.album,
          pickReason: rec.pickReason,
        );
        if (res == CacheWriteResult.quota) return;
      } catch (err) {
        /* failure/quota: keep the existing cached track (Decision 7) */
        debugPrint('prefetch: upgrade ${rec.trackId} failed: $err');
      }
    }
  }
}