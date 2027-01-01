# Proposal

## Why

locast currently runs as a bare binary on the host (today: the dev Mac). The production target is a Linux server, and standing it up there means hand-assembling a Rust release build, the Node-built web bundles (`static/app.js` et al., gitignored build artifacts), and the ffmpeg/ffprobe dependency — fragile and unreproducible across host updates. A two-stage container image gives a reproducible build and a small runtime that carries no build tooling — and publishing that image from CI to GitHub's container registry lets the server pull it directly, so the server needs no build toolchain at all.

## What Changes

- New `Dockerfile`, two stages per user direction:
  - **Builder** (`rust:alpine`): `build-base` (bundled SQLite compiles C at build time), `nodejs`/`npm` for the esbuild + vendor step; `npm ci && npm run build`, then `cargo build --release` (musl-native, no cross-target).
  - **Runtime** (pinned `alpine`): `ffmpeg` (provides ffmpeg + ffprobe), `ca-certificates` (MusicBrainz over rustls), `tzdata`; non-root user; binary + the built `static/` tree at a fixed WORKDIR (assets are served CWD-relative); `HEALTHCHECK` on `/healthz` (liveness — deliberately not `/readyz`, which folds in root reachability and would mark the container unhealthy during a library outage, exactly when it must keep serving from cache).
- New `.dockerignore`: exclude `target/`, `node_modules/`, `.git`, runtime state (`locast.db*`, `backups/`, `imports-spool/`, `cache/`), and the gitignored prebuilt bundles (`static/app.js`, `static/enroll.js`, `static/htmx.min.js`) — stage 1 regenerates them.
- New `.github/workflows/docker.yml`: GitHub Actions builds and pushes to **GHCR** on `master` pushes and `v*` tags (plus `workflow_dispatch` for on-demand builds; PRs build without pushing) using the built-in `GITHUB_TOKEN` — tag scheme: master → `:edge` / `:latest` / short-sha, tags → semver + `:latest`; GHA layer caching keeps Rust rebuilds fast. Package published **public** (repo is already public; image carries no secrets) so the server pulls anonymously.
- New compose example wiring the server volume layout around the **published image** (`ghcr.io/savant2212/locast`): SQLite db and the warm cache on **server-local disk** (never the network mount), music root bind-mounted **read-only**, config file mounted via `LOCAST_CONFIG`.
- New README deployment section: server build/run instructions, volume layout, config sketch, and the bind-mount readability caveat (container user vs. mount uid/gid).
- No runtime code changes expected: the config surface already supports containers (`LOCAST_CONFIG`, `LOCAST_ADDR`, `LOCAST_DB` overrides).
- No breaking changes.

## Capabilities

### New Capabilities

None — this is infrastructure/tooling. No durable system behavior changes: the service's observable contract (streams, queue, degraded mode, readiness surfaces) is unchanged by how it is packaged. Deliberately spec-free; the archive flow's `--skip-specs` path covers it.

### Modified Capabilities

None.

## Impact

- Repository tooling only: `Dockerfile`, `.dockerignore`, `.github/workflows/docker.yml`, compose example, README section — plus one new public GHCR package. No source, config-schema, or spec changes.
- Verified build-time facts this design rests on: esbuild ships statically linked binaries and runs on musl/Alpine (checked for the pinned `^0.28.2`); sqlx `sqlite` feature bundles SQLite (C compile → needs `build-base` in the builder, nothing in the runtime); `package-lock.json` exists (deterministic `npm ci`).
- Image size estimate ~90–110 MB (ffmpeg dominates; binary ~15 MB stripped).
- Registry in scope: public GHCR package `ghcr.io/savant2212/locast`, `GITHUB_TOKEN` auth, **amd64-first** (server arch confirmed). Multi-arch extensible later: aarch64 is a one-line matrix addition; **riscv64** (user-flagged future) needs custom builder provisioning — no official Rust image exists for it — deferred until a riscv64 host is real.
- Deployment target: Linux server. Mac Docker Desktop is explicitly not a target.
