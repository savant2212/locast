// Pure cache policy (android-app design D5: the pure selection logic
// ports 1:1 to Dart; ts/cache.ts is the reference — Decision 7 bounds
// and orderings unchanged). Kept free of dart:io so the policy is
// unit-testable without a filesystem.

/// User-settable cache cap (per device), Decision 7 bounds.
const int defaultCapMb = 250;
const int minCapMb = 100;
const int maxCapMb = 2000;

/// Background upgrade floor: upcoming cached tracks are raised to at
/// least this rung (never downgraded), and only after measured traffic
/// allows it (Decision 7).
const int upgradeMinKbps = 192;

int clampCapMb(int mb) {
  if (mb < minCapMb) return minCapMb;
  if (mb > maxCapMb) return maxCapMb;
  return mb;
}

/// Drop-order input for one cached track. [upcomingIndex] null = stale
/// prefetch (no longer queued) — the least-likely-to-play-next extreme.
class EvictCandidate {
  final String trackId;
  final bool pinned;
  final int lastUsed;
  final int size;
  final int? upcomingIndex;

  const EvictCandidate({
    required this.trackId,
    required this.pinned,
    required this.lastUsed,
    required this.size,
    this.upcomingIndex,
  });
}

/// Drop order when over cap (Decision 7): pinned tracks are never
/// candidates. Stale prefetched tracks go first (oldest `lastUsed`),
/// then upcoming tracks from the tail ("least likely to play next"),
/// oldest-used as the tie-break.
List<EvictCandidate> evictionOrder(List<EvictCandidate> candidates) {
  final stale =
      candidates.where((c) => !c.pinned && c.upcomingIndex == null).toList()
        ..sort((a, b) => a.lastUsed.compareTo(b.lastUsed));
  final queued =
      candidates.where((c) => !c.pinned && c.upcomingIndex != null).toList()
        ..sort((a, b) {
          final byIndex = b.upcomingIndex!.compareTo(a.upcomingIndex!);
          return byIndex != 0 ? byIndex : a.lastUsed.compareTo(b.lastUsed);
        });
  return [...stale, ...queued];
}

/// The eviction plan to get under [capBytes]: a prefix of the drop
/// order. Empty when already under cap; may under-deliver when only
/// pinned tracks remain (the caller then surfaces the pinned-over-cap
/// warning instead of evicting pinned content).
List<EvictCandidate> planEviction(
  List<EvictCandidate> candidates,
  int totalBytes,
  int capBytes,
) {
  final plan = <EvictCandidate>[];
  var remaining = totalBytes;
  for (final c in evictionOrder(candidates)) {
    if (remaining <= capBytes) break;
    plan.add(c);
    remaining -= c.size;
  }
  return plan;
}

/// Background-upgrade eligibility (Decision 7): only tracks in the
/// current upcoming order cached below the floor; never a downgrade.
bool needsUpgrade({
  required String trackId,
  required int quality,
  required List<String> upcoming,
  int minKbps = upgradeMinKbps,
}) {
  return upcoming.contains(trackId) && quality < minKbps;
}

/// One cached record as the offline selection sees it.
class OfflineRecord {
  final String trackId;
  final bool pinned;
  final int lastUsed;

  const OfflineRecord({
    required this.trackId,
    required this.pinned,
    required this.lastUsed,
  });
}

/// Offline selection order (Decision 7 / task 5.1): pinned first (least
/// recently used first), then prefetched upcoming tracks in queue-mirror
/// order, then other cached tracks favoring liked / not-recently-played;
/// no immediate repeats — [exclude] (the track being replaced) is
/// dropped when others remain, and kept alone when it is all there is.
List<String> offlineSelectionOrder(
  List<OfflineRecord> recs,
  List<String> upcoming,
  Map<String, ({bool liked, bool disliked})> flags,
  Map<String, int> plays,
  String? exclude,
) {
  int byQueue(OfflineRecord a, OfflineRecord b) =>
      upcoming.indexOf(a.trackId).compareTo(upcoming.indexOf(b.trackId));
  // Pinned: least-recently-used first (revisit what hasn't been heard).
  final pinned = recs.where((r) => r.pinned).toList()
    ..sort((a, b) => a.lastUsed.compareTo(b.lastUsed));
  // Prefetched upcoming: queue-mirror order keeps the radio continuity.
  final prefetched =
      recs.where((r) => !r.pinned && upcoming.contains(r.trackId)).toList()
        ..sort(byQueue);
  // Others: liked first, then not-recently-played.
  final others =
      recs.where((r) => !r.pinned && !upcoming.contains(r.trackId)).toList()
        ..sort((a, b) {
          final fa = flags[a.trackId];
          final fb = flags[b.trackId];
          final likedDiff =
              (fb?.liked == true ? 1 : 0) - (fa?.liked == true ? 1 : 0);
          if (likedDiff != 0) return likedDiff;
          final pa = plays[a.trackId] ?? 0;
          final pb = plays[b.trackId] ?? 0;
          if (pa != pb) return pa.compareTo(pb);
          return a.lastUsed.compareTo(b.lastUsed);
        });
  var order = [...pinned, ...prefetched, ...others].map((r) => r.trackId).toList();
  if (exclude != null) {
    final rest = order.where((t) => t != exclude).toList();
    if (rest.isNotEmpty) order = rest;
  }
  return order;
}