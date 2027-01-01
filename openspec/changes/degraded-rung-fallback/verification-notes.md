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

### Task 2.1 — push + redeploy (2027-01-01)

Pushed `9d315a1` (`7394282..9d315a1`, explicit user authorization); CI
run 53162278814 success; image `sha256:51a68837`. Redeployed with the
recorded container spec: healthy, healthz 4 ms, 0 restarts. Clean
startup scan: **16:01:33 `Unknown→Ok`** (scan_all_roots, `scan complete
added=0`), tunnel up (18 ms RTT).

### Task 2.2 — outage drill re-run, cache-serve clause (2027-01-01, ~16:02–16:05 UTC)

- Cut → **flip 16:02:10 `Ok→Degraded`** (prewarm signal, seconds).
- In-flight drain: 4 retryable 503s, all inside 16:02:10–21 (the cut
  instant); **zero afterwards** — vs the 44-503 storm pre-fix.
- Replans flowing: 12+ post-flip selections 16:03:00→16:04:19 (the 6.9
  variety relaxation keeps picks coming — no dead-end).
- Queue during outage: 1 playing + 11 upcoming — full, all degraded
  replans.
- **Cache-serve clause, live**: 12 substitutions logged
  `stream served lower rung during outage`, every one
  `requested_rung=256 → served_rung=192` — the adaptive client played
  warm-set tracks from cache with the library dead.
- Containment: healthz 1.4 ms, 0 restarts, workers idle.
- User-confirmed: "skip works correctly" — skip → degraded replan →
  cached pick → fallback serves → playback continues.

### Task 2.3 — recovery leg (2027-01-01, ~16:04–16:13 UTC)

- Tunnel restored ~16:04; the **16:04:10 poll tick forced a rescan**
  (degraded → scan regardless of snapshot — the 6.8 fix).
- **16:06:59.870 `Degraded→Ok`** — recovery without content change; the
  deadlock that blocked the earlier recovery attempt is gone. (Poll-path
  scans log the health transition but not `scan complete` — that line
  belongs to `scan_all_roots`, the startup/CLI path; a watcher waiting
  on `scan complete` misses poll-path recoveries. Tooling note.)
- Post-recovery: root ok (`last ok 16:06:59` in the DB), queue refilled
  to depth (1 playing + 12 upcoming), warm set 93 artifacts (fill
  resumed), **zero 503s since 16:07**.
- Normal operation: user-confirmed playback — 256 request → source
  reachable → on-demand transcode, no fallback.
- Surface note (recorded split, extended): `locast status` runs in its
  own process — its `root …: ok / degraded mode: no` line reflects DB
  timestamps and the CLI process's own state, NOT the server's
  in-memory health (it showed `ok`/`no` while the server was Degraded).
  The server's truth lives in the transition logs.