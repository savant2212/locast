# Design

## Context

See proposal.md — Why for the incident (2026-12-28T04:58Z mass-flagging) and topology (desktop library mounted remotely by the server; dropouts are routine). Current-state facts that shape the approach:

- `scan_root` walks the root; a `read_dir` failure pushes to `report.errors` and `continue`s. The walk then ends with whatever `seen` set it collected, and `mark_missing_unavailable` flags every previously-available source under the root that is **not** in `seen`. A base-directory failure therefore yields `seen = {}` → the whole root is flagged.
- `scan_file`'s unchanged path (size+mtime match, display fields present) returns early — the `unavailable_at = NULL` reset exists only in the changed/re-probed UPDATE path, so flagged-but-unchanged files never recover on their own.
- `preferred_source` filters `!s.unavailable` (`unavailable_at IS NOT NULL`), so a flagged source is never chosen; a fully flagged catalog 404s every stream.
- The poll watcher re-scans on an interval (300 s on the real instance), so a mount outage is *repeatedly* re-proved broken and, worse, re-proves every file "missing" on the first failed scan.
- `RootConfig` carries path/kind/watcher/poll_interval; a CLI `status` command exists.

## Goals / Non-Goals

**Goals:**

- Availability flags reflect reality: only a *completed, error-free enumeration* of a root proves that a file is gone.
- Recovery is automatic: when a mount returns, the catalog is restored without touching files and without manual database surgery (the bulk-flagged real-instance catalog must self-heal on the first healthy scan).
- Operators can see root health (ok/degraded, last successful scan) without grepping logs.

**Non-Goals:**

- Serving playback from cache during an outage, degraded queue planning, or any cache-policy work — that is the stacked change `degraded-mode-caching`, which consumes the root health state defined here.
- Persisting root health across restarts (in-memory + transition logs suffice for v1).
- Per-subdirectory walk health or marking precision finer than "whole root skipped".
- Audit history of availability transitions beyond existing columns/logs.

## Decisions

### 1) Marking gate: any enumeration error ⇒ skip marking for that root, that scan

`scan_root` tracks walk health (a simple flag set when any `read_dir` fails, including the base). `mark_missing_unavailable` runs **only** when the walk was error-free; otherwise the scan leaves every source of that root untouched and the existing `report.errors` logging stands as the signal.

- **Why:** a failed enumeration proves nothing about file existence. The asymmetry of errors decides it: falsely marking files unavailable bricks the *entire catalog* (incident proven), while falsely leaving a genuinely-removed file marked available degrades one track's stream to a per-request "source file missing" error until the next healthy scan marks it correctly.
- **Alternative considered:** per-subdirectory health — mark only files under directories that enumerated successfully. More precise, more state and complexity; the whole-root gate is strictly safer and the residual false-available window is self-healing. Deferred as a possible refinement, not needed for the fix.
- **Alternative rejected:** error-ratio thresholds (e.g., mark if <50% of the walk failed). Heuristic, untestable edge cases, and no benefit over the binary rule.

### 2) Re-discovery clears the flag in the unchanged path, without re-probing

The existing-row lookup in `scan_file` gains `unavailable_at`; when a re-discovered file matches size+mtime (the unchanged fast path) but the row is flagged, a single light `UPDATE … SET unavailable_at = NULL` clears it — no ffprobe re-run, no fingerprint rewrite. Flagged-and-changed files keep the existing update path (which already resets the flag).

- **Why:** recovery must not depend on files changing or on the metadata-healing re-probe trigger. Re-probing every flagged file would mean ~1356 ffprobe runs over the WAN link on recovery — precisely the bandwidth storm the deployment cannot afford; the reset is one indexed UPDATE per flagged row, a one-time burst of milliseconds after an outage.
- **Alternative rejected:** force full re-probe of flagged files on recovery. Wasteful and slow; buys nothing since size+mtime equality already re-validates the row.

### 3) Root health: in-memory state machine + persisted scan facts, status surface

Per-root state `{Unknown, Ok, Degraded}` + last-success timestamp, updated when a scan completes (startup scan, poll scans, manual rescan): Degraded when the walk had enumeration errors, Ok when clean, Unknown before the first scan ever completes. Transitions are logged at INFO. The state machine lives in memory (a restart re-learns within one poll interval, and Unknown is honest); the scan *facts* (`last_ok_at`, `last_scan_at` per root) are persisted in a small additive table `root_scan_state`, because `locast status` is a separate-process CLI that cannot see server memory. The CLI live-probes current reachability itself and merges it with the persisted facts: per-root line = state + last successful scan.

- **Why:** the state is the single signal the stacked caching change needs to freeze warming and switch queue planning; deriving it from the same walk outcome that gates marking keeps one source of truth. Persisting facts — not the state machine — avoids the stale-state-after-crash risk while preserving the operator workflow that motivated this change: SSH into the server during an outage, `locast status` answers "degraded, last ok <timestamp>". *(Revised during task 2.2 implementation: the cross-process status requirement is unsatisfiable with in-memory-only state; the user approved this additive-table variant on 2026-12-28.)*
- **Alternative rejected:** persisting the health enum itself (stale state after crashes, no benefit — it re-forms within minutes). Status CLI showing probe results only, without timestamps (loses the "degraded since X" information during an outage).

## Risks / Trade-offs

- [Genuinely removed files stay "available" until the next healthy scan] → their streams fail per-request with "source file missing" (404), never catalog-wide; the next error-free walk marks them. Accepted asymmetry: false-available degrades one track, false-unavailable bricks all.
- [A long outage masks real deletions] → `locast status` shows the root Degraded, so the operator knows marking is paused and why.
- [Health state lost on restart] → first scan re-establishes the state machine; status shows Unknown until then, while the persisted timestamps survive the restart.
- [Reset UPDATE burst after a long outage] → one small indexed UPDATE per flagged row (≤ catalog size), milliseconds; steady state unaffected (flag unset ⇒ no write).

## Migration Plan

One additive migration (`root_scan_state`); deploy the new binary. The real instance's 1356 bulk-flagged rows clear automatically on the first healthy scan via Decision 2 — no manual SQL, no data migration. Rollback is the previous binary: it simply ignores the table (old binaries neither read nor write it, and the readiness migration check only flags *pending* versions, so 0004 does not block); rollback re-exposes the bug but breaks nothing.

## Open Questions

- (none blocking) If false-available sources ever matter in practice, per-subdirectory walk health is the refinement path (Decision 1 alternative).