# Design

## Context

See proposal.md — Why. State the design rests on (all verified against the repo, not assumed):

- **Runtime deps are real**: `health.rs` probes `ffmpeg` and `ffprobe` for readiness; transcoding spawns `ffmpeg`. The runtime image cannot be scratch/distroless as-is.
- **Static assets are CWD-relative**: `ServeFile::new("static/sw.js")`, `ServeDir` on `/static`. `static/app.js`, `static/enroll.js`, `static/htmx.min.js` are gitignored build outputs (`npm run build`: esbuild + `scripts/vendor.mjs`); the rest of `static/` (css, icons, `sw.js`, `manifest.json`) is checked in.
- **All Rust deps are pure-Rust** except bundled SQLite: sqlx's `sqlite` feature pulls `sqlite-bundled` → `libsqlite3-sys/bundled` (verified in sqlx-sqlite 0.9.1 features) — a C compile at build time, nothing at runtime. reqwest uses rustls (needs the system CA store).
- **Config surface is container-ready**: `LOCAST_CONFIG` selects the config file; `LOCAST_ADDR` and `LOCAST_DB` env overrides exist. Defaults: `127.0.0.1:8080`, relative `locast.db`, relative `backups/`.
- **Liveness vs readiness is already split in code**: `/healthz` is liveness (test pins `router_healthz_is_liveness_and_no_store`); `/readyz` folds in DB, migrations, ffmpeg, root reachability, cache dir.
- `package-lock.json` exists → deterministic `npm ci`.
- Target host: Linux server. Mac Docker Desktop is explicitly out of scope.

## Goals / Non-Goals

**Goals**

- Reproducible two-stage image: builder carries rust + node toolchains; runtime carries only the binary, the static tree, and ffmpeg-family tools.
- Deployment contract that survives a library outage: healthcheck must not flap when a root degrades.
- Volume layout that protects the two things the degraded-mode work exists for: SQLite (+WAL) and the warm cache stay on server-local disk.

**Non-Goals**

- No registry/publishing pipeline (local build on the server); no multi-arch matrix (building on the target host is arch-neutral by definition).
- No embedding of static assets into the binary (would change runtime code — out of scope).
- No orchestration beyond a compose example (no k8s manifests, no systemd unit).
- No spec changes (infra/tooling change; archive via `--skip-specs`).

## Decisions

### 1) Two stages, both Alpine; builder is `rust:alpine` (musl-native)

`rust:alpine`'s default host target is `x86_64-unknown-linux-musl` (aarch64 equivalent on arm servers), so `cargo build --release` yields a musl binary that runs on the Alpine runtime with no cross-target setup and no glibc compatibility layer.

*Alternative considered*: debian builder cross-compiling to musl (`musl-tools`) — works but adds toolchain friction for zero benefit. *Rejected*: gnu binary on Alpine — musl/glibc mismatch at runtime.

Key enabler, verified: **esbuild runs on musl**. esbuild ships statically linked Go binaries; the pinned `^0.28.2` installs prebuilt and runs on Alpine (checked against current platform-support data). So the Node step lives in the same Alpine builder — no heterogeneous builder stages needed.

### 2) Builder system packages: `build-base`, `nodejs`, `npm`

`build-base` (gcc + musl dev) is required because bundled SQLite compiles C during `cargo build`. `nodejs`/`npm` run `npm ci` + `npm run build`. One builder stage keeps the Dockerfile simple; a separate `node:alpine` stage was considered and rejected as unnecessary once esbuild-on-musl was verified.

### 3) Runtime: pinned `alpine`, `apk add --no-cache ffmpeg ca-certificates tzdata`

- `ffmpeg` package provides both `ffmpeg` and `ffprobe` (readiness probes both).
- `ca-certificates` is mandatory, not optional: rustls reads the system root store for MusicBrainz (reqwest).
- `tzdata` is cheap insurance for timestamp rendering.

*Alternatives considered*: debian-slim (user preference: Alpine; size comparable anyway — ffmpeg dominates both). distroless/scratch (rejected: ffmpeg dependency; also loses busybox `wget`, which the healthcheck uses — no extra package needed).

Pinning the Alpine base image version (not `alpine:latest`) keeps the ffmpeg/openssl/libc stack reproducible.

### 4) Healthcheck uses `/healthz` (liveness), never `/readyz`

During a library outage `/readyz` correctly reports failure (roots unreachable). A Docker/compose healthcheck on it would mark the container unhealthy and invite restarts at exactly the moment the warm cache must be left alone to serve. `/healthz` (liveness) stays green through outages; `/readyz` remains the surface for humans/orchestrators that care about root health. `HEALTHCHECK CMD wget -qO- http://127.0.0.1:8080/healthz` — busybox wget is built in, no package added.

### 5) Fixed WORKDIR with the full `static/` tree

Assets are served CWD-relative, so the runtime uses a fixed `WORKDIR /app`: binary at `/app/locast`, built+vendored+checked-in assets at `/app/static`. Stage 1 copies the built bundle outputs over the checked-in tree; `.dockerignore` excludes the gitignored bundles from the build context so stage 1 always regenerates them fresh.

### 6) Volume layout: local disk for state, read-only bind for the library

- **Server-local disk** (never the network mount): SQLite db dir (WAL on network filesystems is a known hazard), warm cache dir (host-local disk is the entire point of the degraded-mode design), `backups/`, `imports-spool/`.
- **Music root**: bind-mounted **read-only** (`:ro`) — locast never writes to library roots; `:ro` is free hardening.
- **Config**: file mounted and pointed at via `LOCAST_CONFIG` — library roots are a TOML array with no env equivalent; env stays for `LOCAST_ADDR`/`LOCAST_DB` overrides. Default container bind address `0.0.0.0:8080` via `ENV LOCAST_ADDR`.

### 7) Non-root runtime user

Busybox `adduser` creates a dedicated `locast` user; image chowns `/app` state paths. Documented caveat: the bind-mounted music must be *readable* by that user — governed by the server's mount options (e.g. cifs `uid=`/`gid=`/`file_mode=`), called out in the README section.

### 8) Distribution: CI publishes to GHCR; the server pulls; local build is the fallback

GitHub Actions builds and pushes `ghcr.io/savant2212/locast` on `master` pushes and `v*` tags; the Linux server pulls the published image (public package → anonymous pull, no credentials, and **no rust/node toolchain on the server at all**). `docker build` on the server remains the documented fallback and dev-iteration path. Optional size trim: strip the release binary in the builder (default release profile does not).

### 9) Registry: public GHCR package, `GITHUB_TOKEN` auth, tag scheme

- **Public package** — the repo is already public and the image carries no secrets; a public package means the server pulls anonymously (no `docker login`, no fine-grained PAT on the server, no bandwidth accounting).
- **Auth**: the workflow's built-in `GITHUB_TOKEN` with `permissions: { contents: read, packages: write }` — no PAT/secrets to manage. (The local `gh` token's scopes are irrelevant to this path; they only matter for managing packages from a laptop.)
- **Tags** (docker/metadata-action): push to `master` → `:edge`, `:latest`, short-sha; `v*` tags → exact semver (`1.2.3`) + `:latest`. `workflow_dispatch` trigger for on-demand builds (first publish before the server is wired).
- PRs build **without pushing** — Dockerfile breakage caught pre-merge; free on a public repo.

### 10) CI build strategy: buildx + GHA layer cache; amd64 now, matrix seam open

`docker/build-push-action` with `cache-from/to: type=gha,mode=max` — the ~140-crate Rust release build (~10 min cold) collapses to near-instant on cache hits. Single-arch **amd64** now (server arch confirmed); `platforms:` stays a one-line seam for later:

- **aarch64**: trivial matrix addition — official `rust:alpine` has a linux/arm64 variant.
- **riscv64** (user-flagged future): *not* a matrix addition — no official Rust image exists for riscv64; it needs custom builder provisioning (alpine riscv64 base + rustup tier-2 target) and QEMU emulation makes builds very slow. Deferred; revisit with a dedicated spike when a riscv64 host is real.

## Risks / Trade-offs

- [Alpine apk drift changes the ffmpeg/libc stack between base-image bumps] → pin the Alpine base version; bumps are deliberate, reviewed events.
- [Bind-mounted music unreadable by the non-root container user] → README documents the mount uid/gid options; smoke verification includes a read of the library root as the container user.
- [musl DNS/resolver differences vs glibc could affect MusicBrainz calls] → reqwest/rustls is well-behaved on musl; smoke step exercises an outbound HTTPS call (enrichment or reachability probe) before declaring the image good.
- [Image size dominated by ffmpeg (~90–110 MB total)] → accepted; the alternative (a custom base) adds maintenance for little gain.
- [Checked-in vs built static assets could drift if the build step changes] → `.dockerignore` forces regeneration in stage 1; the vendor step is a plain file copy, low drift risk.
- [Server Docker engine age unknown] → compose example sticks to stable, widely-supported options; fallback is plain `docker run` documented alongside.
- [GHA cache eviction (10 GiB LRU) forces a cold Rust rebuild] → acceptable (~10 min); only dependency-layer churn triggers it.
- [aarch64/riscv64 paths unproven] → deliberately deferred; amd64-only ships first; the matrix seam and the riscv64 provisioning caveat are recorded in design decision 10 so a future change starts from known ground.

## Migration Plan

1. Land the workflow; the first `master` push (or a `workflow_dispatch`) publishes the image — verify the package and tags appear on `ghcr.io/savant2212/locast`.
2. On the server: `docker pull ghcr.io/savant2212/locast:<tag>` (anonymous, public package).
3. Create/point the volume layout (local-disk dirs for db/cache/backups/spool; music mount available to the container).
4. Write the server `locast.toml` (listen/bind via `LOCAST_ADDR`, `db_path` under the data volume, `[[library_roots]]` at the read-only bind path, `[transcode]` cache_dir under the cache volume + budget) and mount it via `LOCAST_CONFIG`.
5. Start via compose example (or documented `docker run`); smoke: `/healthz` green, `/readyz` reflects real state, one cached stream serves, one outage simulation leaves `/healthz` green.
6. Rollback = pin a previous tag (or fall back to a local build) and restart — no schema or state migration is introduced by this change.
