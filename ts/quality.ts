// Per-track quality selection from measured throughput (design.md
// Decision 5; task 6.3).
//
// The PWA measures observed download throughput (bytes/time of recent
// track fetches) and requests a quality for the **next** track — no
// mid-track bitrate switching in MVP. The ladder mirrors the server
// config defaults (`[quality] levels` in locast.toml); the server clamps
// unknown rungs and falls back to its default (Decision 5 / spec
// "unknown quality falls back safely"), so a stale client ladder can
// never break playback.

/// Config-default Opus ladder, ascending (kbps).
export const LADDER_KBPS = [64, 128, 192, 256] as const;

/// Default selection when throughput has not been measured yet.
export const DEFAULT_KBPS = 192;

/// A rung must fit within this fraction of measured throughput
/// (headroom for bursts/handover).
const SAFETY = 0.8;

/// Selects the ladder rung for the next download from the latest
/// measured throughput in bytes/sec. `null`/invalid → the default rung
/// (192). The 128/64 rungs are used only under measured throughput
/// scarcity; 256 is the archive-parity rung (Decision 5).
export function selectQuality(bps: number | null): number {
  if (bps == null || !Number.isFinite(bps) || bps <= 0) return DEFAULT_KBPS;
  const targetBps = bps * SAFETY;
  // Ladder is ascending: the last fitting rung wins; with nothing
  // fitting, the lowest rung is the scarcity floor.
  let selected: number = LADDER_KBPS[0];
  for (const kbps of LADDER_KBPS) {
    if ((kbps * 1000) / 8 <= targetBps) selected = kbps;
  }
  return selected;
}

/// Exponentially weighted moving average of recent-fetch throughput
/// samples (bytes/sec); the latest sample leads. Invalid samples are
/// ignored so a failed probe never corrupts the estimate.
export function updateMeasured(
  current: number | null,
  sample: number,
  alpha = 0.4,
): number | null {
  if (!Number.isFinite(sample) || sample <= 0) return current;
  if (current == null || !Number.isFinite(current)) return sample;
  return (1 - alpha) * current + alpha * sample;
}