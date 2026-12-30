# Verification Notes — library-availability-resilience

## Task 1.1 — Walk-health gating of unavailability marking

Implementation: `scan_root` counts `read_dir` failures (`walk_errors`); `mark_missing_unavailable`
runs only on an error-free walk, otherwise a WARN names the root and the error count and all
sources stay untouched.

Tests (all passing):
- `failed_walk_of_missing_root_leaves_all_sources_unflagged` — root indexed healthy, root
  deleted (mount-offline simulation), rescan reports errors and flags **zero** sources.
- `partial_walk_error_skips_marking_for_the_whole_root` — a chmod-000 subdirectory makes the
  walk unhealthy even though the base enumerates; nothing of the root is marked.
- `healthy_walk_still_marks_removed_files` — error-free walk still flags the genuinely removed
  file and leaves the survivor available (pre-existing behavior preserved).

## Task 1.2 — Recovery flag reset on unchanged re-discovery

Implementation: `scan_file`'s existing-row lookup now selects `unavailable_at`; the unchanged
early-return branch clears a stale flag with a single indexed UPDATE (no probe, no fingerprint
rewrite) before returning `Outcome::Unchanged`. The no-re-probe property is structural:
`Outcome::Unchanged` is only returned from that early-return branch, above any `probe()` call —
the test's outcome accounting (`unchanged=1, added=0, updated=0`) proves the branch taken.

Tests (all passing):
- `rediscovered_unchanged_file_clears_unavailable_flag` — flagged row, file untouched on disk →
  rescan clears the flag; counters unchanged-only.
- `flagged_changed_file_takes_the_update_path` — flagged row, file rewritten (size differs) →
  normal re-probe/update path runs (`updated=1`) and the flag clears there.

Suite state after 1.x: new tests 5/5 passed; `cargo test indexer::` 16/16 passed (170 filtered
out). Full-suite quality gate runs at task 3.2.

## Task 2.1 — Per-root health state

Implementation: in-memory `ROOT_HEALTH` map (`LazyLock<Mutex<HashMap>>`, keyed by root path)
holding `{state: Unknown|Ok|Degraded, last_ok_at, last_scan_at}`; `record_root_health` runs at
the end of every `scan_root` (the choke point for startup scans, scheduler, watcher, and manual
CLI rescan), preserves `last_ok_at` across degraded scans, and logs transitions at INFO. Public
accessors `root_health(path)` / `all_root_health()` expose the snapshot (surface wiring is task
2.2). State machine is deliberately unpersisted per Decision 3.

Test (passing): `root_health_tracks_scan_outcomes` — Unknown before first scan; healthy scan →
Ok with timestamps; deleted root + rescan → Degraded with `last_ok_at` preserved and
`last_scan_at` refreshed; recreation + rescan → Ok again; `all_root_health()` lists the root.

Suite state after 2.1: `cargo test indexer::` 17/17 passed.

## Task 2.2 — Root health on the status surface (completed with a design revision)

Design issue surfaced during implementation: `locast status` is a separate-process CLI
(fresh DB connect + `health::Readiness::collect`), so it cannot see the server's in-memory
health state, and Decision 3 as originally written (in-memory only, "no schema changes")
left the CLI's "last successful scan time" without storage. The user chose the additive-
table variant (2026-12-28); design.md Decision 3, the Migration Plan, and the risk row were
revised to match.

Implementation:
- Migration `0004_root_scan_state` (additive): `root_scan_state(root_path PK, last_ok_at,
  last_scan_at)` — durable scan *facts*, not the state machine.
- `record_root_health` persists the facts via upsert on every scan completion (in-memory
  lock released before the await; persist failure logged, never fails the scan).
- `locast status` prints a per-root line: **current reachability live-probed** (off the
  async executor, like the readiness root check — a hung NAS stat cannot stall the CLI
  silently) merged with the persisted timestamps:
  `root <path>: ok|degraded (last ok <ts|never>, last scan <ts|never>)`. Readiness
  semantics/exit code unchanged.
- `all_root_health` (speculative surface view) was dropped; `root_health` carries an
  explicit `#[allow(dead_code)]` — consumed by tests here and by the stacked
  degraded-mode-caching change in production.

Verification (scripted CLI check, temp config with one healthy + one dead root):
- Before any scan: both roots listed, facts "never"; the dead root already showed
  `degraded` (live probe).
- `locast rescan`: transition logs visible (`from=Unknown to=Ok`, `from=Unknown to=Degraded`),
  the new marking-skip WARN fired for the dead root, per-root error counts reported.
- After scans: `good: ok (last ok 2026-12-28 10:28:02 UTC, …)` and
  `gone: degraded (last ok never, last scan 2026-12-28 10:28:02 UTC)` — facts persisted
  cross-process; exit 0 (readiness unchanged).
- Migration applies cleanly on a fresh DB (status reported "migrations applied" with 0004).

Warning gate: `cargo build` warnings back at the 7-warning pre-existing baseline after the
staged-API cleanup.

## Task 3.2 — Quality gate (completed 2026-12-28)

- `cargo test`: **186 passed, 0 failed, 1 ignored** (baseline was 180 passed + 1 ignored;
  +6 = the five availability tests plus `root_health_tracks_scan_outcomes`).
- `cargo build` warnings: **7** — exactly the pre-existing baseline (the two staged-API
  warnings were resolved: `all_root_health` dropped, `root_health` carries an explicit
  `allow(dead_code)` until the stacked change consumes it).
- Existing indexer tests pass unmodified — healthy-scan semantics unchanged (the healthy-walk
  marking test and the full indexer suite cover it).
- No TypeScript/client changes in this change; tsc/JS suites untouched.

## Task 3.1 — Real-instance deployment (degraded half verified 2026-12-28 ~10:29Z; recovery half PENDING desktop)

Mount status at deployment: **offline** (desktop unreachable), so the task's offline branch
applies: deployed the fixed binary and verified marking suppression live; recovery/self-heal
verification deferred until the mount returns.

Deploy: old server (pid 79760) stopped; new binary started with `server5.log`; pre-migration
snapshot `backups/locast-20261228-102918-589b.db`; migration 0004 applied on the real DB.

Degraded-path evidence (all on the real instance, mount offline):
- Startup scan: **`WARN root walk hit enumeration errors; unavailability marking skipped,
  catalog entries left untouched root=/Volumes/music`** + **`root health transition
  from=Unknown to=Degraded`** — the gate fired on the first scan after deploy; the 1356
  stale flags were left untouched (no new flags possible: marking never ran).
- `root_scan_state` row written: `last_ok=NULL, last_scan=1798453758974`.
- **Suppression demo**: unflagged one row (`Alice in Chains [restored]/1990 - Facelift/
  01. We Die Young.flac`), ran `locast rescan` against the degraded root (`errors=1`,
  added/updated/unchanged=0) → the row **stayed unflagged** (flagged count 1356→1355).
  Under the old code the empty seen-set would have re-flagged it within milliseconds —
  this is the incident scenario, now provably inert. The row remains unflagged (harmless
  false-available state during an outage per Decision 1; a healthy scan re-discovers it).
- `locast status` (real config): `root /Volumes/music: degraded (last ok never, last scan
  2026-12-28 10:29:31 UTC)` — "last ok never" is honest: no successful scan recorded since
  deployment (the desktop has been offline throughout; the CLI's last-success fact starts
  empty). Readiness semantics unchanged (not-ready while zero roots readable).
- Server healthy post-deploy: listening on 18099, DB-backed sessions survive restart,
  `/api/me/queue` → 200 (streams 404 during the outage — cache-first serving is the stacked
  change's scope).

RECOVERY HALF — verified 2026-12-28 ~10:35Z, desktop reconnected; **fully automatic**
(no manual rescan, no SQL — the server's own poll cycle caught the reconnection):
1. Transition log `from=Degraded to=Ok` at 10:34:31Z (first poll tick after reconnection,
   ~5 min after deploy); per-file `re-discovered unchanged; unavailable flag cleared` lines
   throughout the walk.
2. Self-heal: flagged-source count **1355 → 0**; `root_scan_state.last_ok = 1798454071757`
   (10:34:31Z) persisted.
3. `locast status`: `root /Volumes/music: ok (last ok 2026-12-28 10:34:31 UTC, last scan
   2026-12-28 10:34:31 UTC)`; `library_roots: ok (1/1 readable)`; `status: ready`.
4. Previously-404ing track streams: MONSTER MAGNET — Hallucination Bomb,
   `GET /api/stream/{id}?quality=64` → **HTTP 200, audio/ogg, 3,041,391 bytes** (delivery
   records no play history, per the verified stream-path behavior).

The full incident arc is now closed on the real instance: outage → marking suppressed +
health degraded (proven live with a single-row demo) → reconnection → automatic flag reset →
catalog and playback restored, unattended.