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
- Deployment contract that survives a library outage: healthcheck must not flap when a root degrades, and the request path stays responsive when the library is slow — not merely unavailable (decision 11).
- Volume layout that protects the two things the degraded-mode work exists for: SQLite (+WAL) and the warm cache stay on server-local disk.

**Non-Goals**

- No registry/publishing pipeline (local build on the server); no multi-arch matrix (building on the target host is arch-neutral by definition).
- No embedding of static assets into the binary (would change runtime code — out of scope).
- No orchestration beyond a compose example (no k8s manifests, no systemd unit).
- No spec changes for the packaging/CI work itself (infra/tooling); the verification-driven library I/O isolation fix adds one requirement to `library-indexing` (decision 11) — the archive syncs specs rather than skipping them.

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

### 11) Library I/O isolation (fix discovered during server verification)

The first live scan on the VPS exposed a latent invariant violation: the indexer's synchronous library I/O ran directly on the tokio runtime — readdir walks, per-file `stat`, blocking ffprobe subprocesses, whole-file fingerprint reads, the 300 s poll snapshot, and the fill reachability stat. On a local disk this is invisible; on the home share's degraded path (200–460 ms RTT, 33% loss) both workers of the 2-CPU server parked in uninterruptible CIFS waits (`ps -L`: D state on `wait_for_response` / `folio_wait_bit_common`) and the HTTP server stopped accepting connections entirely — the opposite of the degraded-mode contract this project exists for.

*Fix* (`f0b268c`): every blocking library-I/O call runs on tokio's blocking pool — a `run_blocking` (spawn_blocking) helper around the scan walk, per-file stat/probe/fingerprint, the poll `dir_snapshot` (both call sites), and the fill reachability stat (tokio::fs). Scans are SCAN_GUARD-serialized, so pool usage stays at one task at a time (pool default: 512 threads). Semantics preserved exactly (traversal order, error/walk handling, fingerprint values).

*Invariant*: library access never blocks the request path. A slow or unavailable library degrades the library surface (root health, degraded mode, cache-served playback) — never request handling. Acceptance evidence: HTTP 200 during scans on the mounted share; workers idle (`do_epoll_wait`) while D-state CIFS waits live on blocking-pool threads. Specced as the `library-indexing` delta requirement.

*Second instance, found by the task-5.2 outage drill (2027-01-01)*: the serve path's cache-miss reachability check (`stream.rs`, `abs_path.is_file()`) was still a synchronous stat on a worker — with the tunnel down, the player's next-track request parked both workers on the dead mount and the server went fully unresponsive (the user's skip attempt surfaced as an nginx 504; the skip path itself is pure DB). Fixed the same way: `tokio::fs::metadata` on the blocking pool. A full request-path audit found no other sync mount I/O (queue/refill/feedback DB-only; prewarm catalog-only; readyz + status probes already `spawn_blocking`). The drill also confirmed self-recovery semantics: CIFS soft/reconnect timeout parks threads in interruptible waits, after which file ops fail fast and HTTP recovers without intervention; the interrupted scan completed with the catalog intact and `walk_errors > 0` marking the root Degraded.

*Third instance, drill round 2 (same day)*: `warmset::resolve_source`'s synchronous `is_file()` ran from `prewarm_head` — awaited by every queue GET (the player polls constantly), advance, and skip/dislike. One player poll against the dead mount re-froze both workers (reload + skip hung behind them). Fixed twice over: the stat moved to the blocking pool, **and** `prewarm_head` became detached (spawned, never awaited) — a best-effort warm must never gate a response, or an outage turns every queue call into a gateway timeout even when workers are free. Round 2 closed the audit for real: `refill`/`playable_now_set`/`resolve_choice` DB-only; cache-dir scans local disk; readyz/status probes `spawn_blocking`. Lesson recorded: the invariant needs *both* halves — no sync mount I/O on workers, and no request response awaiting mount I/O (blocking pool included).

*Latency bound, drill round 3 (same day)*: with the workers protected, containment still left the *request* parked — an unbounded async reachability stat on a dead mount waits out the CIFS soft timeout (minutes) before the retryable 503 fires; to the player that is indistinguishable from a hang ("skipping to non-cached track seems stuck"). `REACHABILITY_STAT_TIMEOUT` (5 s) now bounds both reachability stats (serve-path miss check, `resolve_source`): timeout/error → unreachable → the same 503, in seconds. The invariant's final form: **no worker touches the mount, no response awaits the mount unbounded, and every outage path fails fast and retryably.**

*Detection latency, drill round 4 (same day)*: fast-fail confirmed live (503s seconds apart, user-verified), but the user reported the next gap: skipping an unavailable track led to another unavailable one. Degraded marking was scan-end-driven, and the outage walk crawls through mount timeouts for minutes — until it flips, planning keeps offering full-catalog picks. Fix: the walk flips the in-memory state on its **first** enumeration error (`mark_root_degraded_now`; persisted facts and recovery stay walk-end-owned). The degraded-mode switch must react faster than the slowest possible scan — planning reads the state on every refill, so detection latency is user-visible skip behavior. The invariant gains a clause: **the degraded signal arrives within one mount timeout of the first enumeration error, not at scan end.**

*Detection signal hierarchy, drill round 4b (same day)*: the enumeration trigger proved unreliable on its own — a freshly repopulated CIFS attribute cache keeps directory ops succeeding after a cut, so enumeration can lag the outage by minutes. The reliable trigger is the **reachability failures themselves**: a bounded stat that times out or IO-errors (excluding ENOENT — a genuinely gone file is a plain 503, never a marking) marks the root degraded from the serve path and the prewarm resolver (every queue GET). Signal order: stream/prewarm pathology (seconds) → walk enumeration error (minutes, backup) → scan end (persists facts, owns recovery). Plus head-repair ordering: a degraded `on_skip` replans before promoting, so a stale unplayable upcoming never becomes now-playing.

### 12) Library transport: WireGuard tunnel to the home share (A1)

The share desktop sits behind home NAT; the direct IPv6 path rode the VPS's `ygg` overlay (TUN, yggdrasil-style — TCP-mesh routing, the worst carrier for SMB bulk) and degraded to 888–1921 ms RTT / 33% loss (~25–50 KB/s effective: a tree enumeration alone took 17 minutes). Settled on a WireGuard peer on the VPS's existing `wg0` (10.0.0.1/24, UDP 51820): the desktop (10.0.0.2/32) dials out behind NAT with `PersistentKeepalive = 25` — no router port-forwarding. Measurements after bring-up: 20 ms / 0% loss, 7.4 MB/s bulk (~75× the old path's scan rate).

Deployment prerequisites recorded for reproducibility: the VPS firewall must accept udp/51820 (an iptables-nft catch-all reject otherwise eats initiations before WireGuard sees them — the bring-up's actual failure; the accept is persisted in the server config); the fstab server becomes `//10.0.0.2/music` (same mount options — `soft` keeps the degraded-mode contract on tunnel flaps). Full procedure: `/opt/locast/mount-smb.md`.

### 13) Mount robustness across reboots

Two gaps identified for the boot path: (1) the fstab mount is best-effort (`_netdev,nofail`, 30 s timeout) — if the desktop/tunnel isn't up yet, the attempt fails and nothing retries; (2) Docker binds are rprivate by default — a mount appearing on the host path later is invisible to the running container (the cutover hit this).

*Fixes*: a retry timer (`locast-library-retry.service/.timer`, staged `/opt/locast/`) retries the generated `opt-locast-library.mount` every 60 s (no-op once mounted); the container was recreated with the library bind as `--mount type=bind,...,bind-propagation=rslave` (host `/` is `shared:1`, Docker 18.06) so late host mounts propagate live into the running container — the 300 s poll watcher picks up content, no container restart. Verified: container mountinfo shows `master:486` on `/library`. With the desktop off, locast degrades gracefully (warm cache serves) — the designed behavior.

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
