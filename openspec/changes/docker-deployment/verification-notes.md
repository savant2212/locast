# Verification notes

Session evidence for change: docker-deployment (2027-01-01).

## Environment constraint recorded up front

No container runtime exists on the dev Mac (no docker/colima/podman/OrbStack),
and the deployment target is a Linux server — image-build verification (1.1
build completion, 1.2, 2.1 compose validation, 3.1 publish) cannot run
locally. Those tasks stay unchecked until CI (after push) or the server
verifies them. Everything verifiable locally was verified.

## Task 2.2 — server config example (verified 2027-01-01)

Positive control: `locast.server.example.toml` with db_path redirected to a
temp file, run through `LOCAST_CONFIG=... locast status`:

- config parsed + validated against the current schema (no config error);
- full status surface consumed the example: db ok + migrations applied
  (temp file created), warm budget read as 20.0 GiB (`cache_max_mb = 20480`),
  fill defaults honored (1 worker, 256 KiB/s cap), `[backup]`/`[transcode]`
  paths picked up;
- expected local-only noise: `transcode_cache: FAILED` (/app/cache not
  creatable on macOS — read-only root fs; in the container the volume exists).

Negative-control attempt: a sed-mangled rp_id produced no config error before
the db-open error — validation checks rp_id/origins consistency (not hostname
charset) here; the positive control is the binding evidence.

Schema facts confirmed while writing the example: the imports spool lives
under the db dir (`<db_dir>/imports-spool`, src/imports.rs:32-38) — compose
needs no separate spool volume; default `cache_dir` is the relative
`cache/transcode` — the example sets it explicitly.

## Task 4.1 — README deployment section (reviewed 2027-01-01)

"### Deploying with Docker" inserted between "TLS termination" and
"Dependencies". Reviewed against design decisions: 4 (healthcheck =
/healthz liveness, never /readyz), 5 (WORKDIR/static CWD-relative), 6
(local-disk volumes, ro music bind, uid/gid caveat), 7 (non-root), 8 (CI
publishes, server pulls, local-build fallback), 9 (public GHCR package; tag
table matches the workflow's metadata-action tags), 10 (amd64-first;
aarch64/riscv64 note). Format consistent with neighboring ops sections.

## Task 5.3 — quality gate (run 2027-01-01)

- `cargo test`: first run hit the KNOWN FLAKE
  `queue::tests::stale_and_double_advance_are_rejected` (documented
  non-reproducible since earlier changes; this change touches no source).
  Standalone reproduction: 2 of 3 runs passed, 1 failed — same flake.
  Full-suite re-run: **222 passed / 0 failed / 1 ignored** (green).
- `cargo build` warnings: **7** = pre-existing baseline.
- `npm test`: all 3 suites pass (quality selection, IndexedDB cache,
  stream-failure skip-and-advance).

## Static checks (supporting 1.1/2.1/3.1)

- `.github/workflows/docker.yml` + `compose.example.yml`: YAML parse clean
  (ruby psych). actionlint/hadolint not installed on the dev machine; the
  workflow uses standard docker/* actions and documented metadata-action tag
  syntax. Real verification = CI run (needs push).
- `.dockerignore` vs the actual repo root: every runtime-state dir/file
  present at the repo root (`locast.db*`, `backups/`, `cache/`,
  `imports-spool/`, `.data`, `node_modules/`, `target/`) and the gitignored
  bundles (`static/app.js`, `static/enroll.js`, `static/htmx.min.js`) are
  excluded; what remains in context is source (src/ts/scripts/templates/
  migrations), manifests, and checked-in static assets. `migrations/` must
  stay in context (compile-time embed) — it does.
- Base-image pins verified against Docker Hub: alpine 3.25 = current stable;
  `rust:1.101-alpine3.25` tag exists.
