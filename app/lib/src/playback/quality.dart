// Per-track quality selection from measured throughput (android-app
// task 3.1; mirrors ts/quality.ts — design Decision 5). The client
// measures observed download throughput (bytes/time of recent track
// fetches) and requests a quality for the **next** track; no mid-track
// bitrate switching in MVP. The ladder mirrors the server config
// defaults (`[quality] levels` in locast.toml); the server clamps
// unknown rungs and falls back to its default, so a stale client ladder
// can never break playback.

/// Config-default Opus ladder, ascending (kbps).
const List<int> ladderKbps = [64, 128, 192, 256];

/// Default selection when throughput has not been measured yet.
const int defaultKbps = 192;

/// A rung must fit within this fraction of measured throughput (headroom
/// for bursts/handover).
const double safetyFactor = 0.8;

/// Selects the ladder rung for the next download from the latest
/// measured throughput in bytes/sec. `null`/invalid → the default rung
/// (192). The 128/64 rungs are used only under measured throughput
/// scarcity; 256 is the archive-parity rung (Decision 5).
int selectQuality(double? bps) {
  if (bps == null || !bps.isFinite || bps <= 0) return defaultKbps;
  final targetBps = bps * safetyFactor;
  // Ladder is ascending: the last fitting rung wins; with nothing
  // fitting, the lowest rung is the scarcity floor.
  var selected = ladderKbps.first;
  for (final kbps in ladderKbps) {
    if (kbps * 1000 / 8 <= targetBps) selected = kbps;
  }
  return selected;
}

/// Exponentially weighted moving average of recent-fetch throughput
/// samples (bytes/sec); the latest sample leads. Invalid samples are
/// ignored so a failed probe never corrupts the estimate.
double? updateMeasured(double? current, double sample, [double alpha = 0.4]) {
  if (!sample.isFinite || sample <= 0) return current;
  if (current == null || !current.isFinite) return sample;
  return (1 - alpha) * current + alpha * sample;
}