# Tasks

## 1. Image build files

- [ ] 1.1 Add `.dockerignore` excluding `target/`, `node_modules/`, `.git`, `.data/`, runtime state (`locast.db*`, `backups/`, `imports-spool/`, `cache/`), and the gitignored prebuilt bundles (`static/app.js`, `static/enroll.js`, `static/htmx.min.js`) so stage 1 regenerates them. Verify: build context is slim; a full `docker build` completes without these paths present.
- [ ] 1.2 Add the two-stage `Dockerfile`: builder `rust:alpine` with `apk add build-base nodejs npm`, `npm ci`, `npm run build`, `cargo build --release` (musl-native; build-base covers the bundled-SQLite C compile; optional binary strip); runtime pinned `alpine` with `apk add --no-cache ffmpeg ca-certificates tzdata`, non-root `locast` user, `WORKDIR /app`, binary + full `static/` tree copied in, `ENV LOCAST_ADDR=0.0.0.0:8080`, `EXPOSE 8080`, `HEALTHCHECK` via busybox `wget -qO- .../healthz` (liveness — never `/readyz`), `USER locast`. Verify: build succeeds on a Linux host; `file`/`ldd` on the binary confirms musl/static; runtime image contains no node/cargo/rust toolchain.

## 2. Deployment wiring

- [ ] 2.1 Add a compose example wiring the volume layout around the **published image** (`ghcr.io/savant2212/locast`): server-local-disk dirs for the db, warm cache, `backups/`, `imports-spool/`; music root bind-mounted read-only; config file mounted and selected via `LOCAST_CONFIG`; port publish. Include a plain `docker run` equivalent (pulling the published image) for engines without compose. Verify: `docker compose config` validates the example; the `docker run` form is documented alongside.
- [x] 2.2 Add a server `locast.toml` example (listen/bind address, `db_path` under the data volume, `[[library_roots]]` at the read-only bind path, `[transcode]` `cache_dir` under the cache volume + 20 GiB budget). Verify: the example parses and validates against the current config schema.

## 3. Registry and CI

- [ ] 3.1 Add `.github/workflows/docker.yml`: triggers `push` on `master` + tags `v*`, plus `workflow_dispatch`; PRs build without pushing. `permissions: { contents: read, packages: write }`; `docker/login-action` with the built-in `GITHUB_TOKEN`, `docker/metadata-action` tag scheme (master → `:edge`/`:latest`/short-sha; `v*` → semver + `:latest`), `docker/build-push-action` with amd64 and `cache-from/to: type=gha,mode=max`. Verify: workflow is valid (actionlint or equivalent); a `master` push (or dispatch) publishes the image and the designed tags appear on `ghcr.io/savant2212/locast`.
- [ ] 3.2 Verify the publish path end-to-end: the package is public, an **anonymous** pull works from a clean host with no `docker login`, and the pulled digest matches the workflow run. Verify: evidence recorded (pull + run smoke; on the Linux server or any clean host).

## 4. Documentation

- [x] 4.1 Add the README deployment section: pulling the published image from GHCR (primary) + local-build fallback; volume layout (db + warm cache on server-local disk, never the network mount; music bind read-only); the bind-mount readability caveat (container user vs mount uid/gid options); healthcheck semantics (`/healthz` liveness stays green during outages; `/readyz` is the root-aware readiness surface); config mounting via `LOCAST_CONFIG` with the `LOCAST_ADDR`/`LOCAST_DB` overrides; the tag scheme. Verify: section reviewed against design.md decisions 4/6/7/8/9; consistent with existing README ops sections.

## 5. Linux-server verification

- [ ] 5.1 Pull the published image on the target Linux server and smoke-test: container starts as non-root, `/healthz` returns 200, `/readyz` reflects real state, the music root is readable by the container user, one track stream serves (cached and on-demand), an outbound HTTPS call succeeds (MusicBrainz reachability / enrichment probe). Verify: evidence recorded (commands + outputs) — runs on the server; agent-assisted or user-run, whichever access exists.
- [ ] 5.2 Outage contract check on the server: with the music mount unavailable, `/healthz` stays green (no healthcheck-driven restart), `/readyz` reports the degraded root, a cached stream still serves. Verify: evidence recorded; confirms design decision 4 end-to-end.
- [x] 5.3 Quality gate unchanged: `cargo test` green at the 7-warning baseline and `npm test` suites green (no source changes expected from this change — Dockerfile/workflow/docs only). Verify: suite output recorded in verification notes.
