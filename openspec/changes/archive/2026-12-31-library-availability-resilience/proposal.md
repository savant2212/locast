# Proposal

## Why

The library lives on a desktop machine with no uptime SLA and is mounted remotely by the server, so mount dropouts are a routine event, not an exception. A real incident proved the current handling is catastrophic: at 2026-12-28T04:58Z a scheduled poll scan ran while the mount was offline; the directory walk produced an empty seen-set and `mark_missing_unavailable` flagged **all 1356 file sources unavailable**, taking every stream down (404 "no playable source"). Recovery is also broken: the unchanged-file fast path never resets `unavailable_at`, so when the mount returns, files re-discovered with identical size/mtime stay flagged **forever** — one transient hiccup bricks playback until manual SQL intervention. The code comment promises "temporarily unavailable mount: leave catalog entries alone"; the implementation does not deliver it.

## What Changes

- **Conservative marking rule**: a scan marks file sources unavailable only when its walk of the root completed without enumeration errors. If the root is unreachable (or any `read_dir` failed during the walk), all existing catalog entries for that root are left untouched — a failed walk proves nothing about file existence.
- **Recovery on re-discovery**: a file source marked unavailable that is re-discovered by a later scan has the flag cleared immediately, even when size/mtime are unchanged (no re-probe forced). Mount recovery restores the catalog automatically; the currently bricked real-instance catalog self-heals on the first healthy scan after deployment, with no manual database surgery.
- **Root health observability**: per-root ok/degraded state derived from scan outcomes, transitions logged, and surfaced in `locast status` (per-root: state, last successful scan).
- Explicitly **out of scope**: serving playback from cache during an outage and degraded-mode queue planning — those are the stacked follow-up change `degraded-mode-caching`, which consumes the root health state defined here.
- No breaking changes: healthy-scan behavior (including marking genuinely removed files) is unchanged.

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

- `library-indexing`: availability semantics gain three requirements — marking happens only on healthy walks, re-discovery clears unavailability without re-probing, and root health is tracked and observable.

## Impact

- `src/indexer.rs`: `scan_root` walk-error tracking and marking gate; `scan_file` unchanged path clears stale flags; root health state and transition logging.
- `src/main.rs` (CLI `status`): per-root health output; possibly `src/health.rs` if root state joins the startup/health surface.
- Tests: indexer unit tests for failed-walk marking skip, re-discovery flag reset, and preserved marking of genuinely removed files; e2e coverage for scan-against-missing-root.
- Downstream: `degraded-mode-caching` (stacked change) builds on the root health state and the corrected availability semantics; the real-instance catalog is currently bulk-flagged and recovers via the reset rule.