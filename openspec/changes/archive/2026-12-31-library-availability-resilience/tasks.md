# Tasks

## 1. Scan availability semantics (indexer)

- [x] 1.1 Walk-health gating of unavailability marking: track enumeration errors per scan in `scan_root` (any `read_dir` failure, including the base, marks the walk unhealthy); run `mark_missing_unavailable` only for error-free walks, leaving all sources of an unhealthy root untouched; keep `report.errors` logging. Verify: unit test — scanning a nonexistent/unreadable root flags zero existing `file_sources` for it; an error-free walk still flags a genuinely removed file; error-free walk flags nothing when all files are seen.
- [x] 1.2 Clear the unavailable flag on unchanged re-discovery: include `unavailable_at` in `scan_file`'s existing-row lookup; when a re-discovered file matches size+mtime but the row is flagged, issue a light `UPDATE … SET unavailable_at = NULL` without re-probing or rewriting the fingerprint; changed files keep the existing re-probe path. Verify: unit test — a flagged unchanged file's flag is cleared and no probe runs for it (probe-call accounting); a flagged changed file still goes through the re-probe/update path.

## 2. Root health and observability

- [x] 2.1 Per-root health state (Unknown/Ok/Degraded + last-successful-scan timestamp), in memory, updated on every scan completion (startup scan, poll scans, manual rescan); log transitions at INFO. Verify: integration test — failing scan ⇒ Degraded + transition log; subsequent healthy scan ⇒ Ok + updated timestamp; before any scan ⇒ Unknown.
- [x] 2.2 Expose root health in `locast status`: per-root line with state and last successful scan time. Verify: CLI run against a configured instance prints the per-root health; test (or scripted CLI check) covers the degraded and ok states.

## 3. Real-instance verification

- [x] 3.1 Deploy the fixed binary to the real-library instance and verify the self-heal path end to end: the 1356 bulk-flagged rows (marked 2026-12-28T04:58Z) clear on the first healthy scan with the desktop online — DB count of flagged sources drops to 0, `locast status` shows the root ok, and a track that previously 404'd streams again. If the desktop is offline at deployment, first verify poll cycles add no new flags while degraded (marking suppressed), then verify recovery when the mount returns. Record evidence in `verification-notes.md`.
- [x] 3.2 Quality gate: full `cargo test` green with warnings at the pre-existing baseline; confirm no unintended behavior changes in healthy-scan paths (existing indexer tests pass unmodified where semantics are unchanged).

## Workflow follow-up

- Record verification evidence (test output, real-instance observations) in `openspec/changes/library-availability-resilience/verification-notes.md` as tasks complete.
- After all tasks are verified: archive via the openspec archive workflow (stacked change `degraded-mode-caching` archives after this one).