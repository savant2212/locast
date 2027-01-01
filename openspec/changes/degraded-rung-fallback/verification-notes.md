# Verification Notes — degraded-rung-fallback

## Task 1.1/1.2 — implementation + quality gate (2027-01-01)

Implementation: `src/stream.rs` `serve()` — on cache-claim miss for the
requested rung **and** reachability failure, the configured ladder is
scanned below the requested rung, descending; the first Ready artifact
wins (highest lower rung). It serves through the shared serve path
(Range semantics identical to a hit), calls `note_served`, and logs
`"stream served lower rung during outage"` with track, requested rung,
and served rung (the substitution is never silent — design Decision 3).
Upward substitution is impossible by construction (`rung >= quality`
skipped). The hit-path comment now names the fallback as the sole
exception to strict rung semantics.

### Quality gate

- `cargo test`: **228 passed / 0 failed** (225 baseline + 3 new), 1 ignored.
- `cargo build`: bin warnings at the recorded **6-baseline** — none new.

### New tests (spec scenario → test)

| Spec scenario | Test | Evidence |
|---|---|---|
| Outage serves a lower cached rung instead of failing | `outage_fallback_serves_lower_cached_rung` | 192 artifact warmed, mount cut, `?quality=256` → **200**, bytes identical to the 192 artifact, `jobs_started` unchanged (no source access, no transcode); Range request → **206** with exact `Content-Range: bytes 0-99/…` |
| Requested rung is not substituted during outage (refined: no lower rung cached) | `outage_fallback_never_substitutes_upward` | 192 artifact warmed, mount cut, `?quality=128` → **503** (192 is upward; nothing below 128 cached) |
| Normal operation is unchanged | `fallback_not_triggered_when_source_reachable` | 192 artifact exists, source reachable, `?quality=256` → **200** from a real on-demand transcode (`jobs_started == 2`, bytes differ from the 192 artifact) — the fallback never fires while the source is healthy |

### Preserved existing tests (unchanged, all pass)

- `outage_strict_rung_no_substitution` — 64 requested (lowest rung; no
  rung exists below it) + 192 cached + mount cut → still 503. The
  scarcity rationale survives the fallback.
- `cached_track_serves_while_source_unreachable` — default-rung hit path
  untouched.
- `outage_miss_is_retryable_not_absent` — no artifact at any rung → 503
  (fallback finds nothing).

### Pending (tasks 2.x)

Live drill re-verification on the VPS: cut → Degraded flip → degraded
picks (cached at 192) played by the adaptive 256 client from cache during
the outage, substitution visible in the server log; recovery leg; then
the docker-deployment 5.2 cache-serve clause closes on this evidence.