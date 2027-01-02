# syntax=docker/dockerfile:1
#
# locast two-stage image (change: docker-deployment).
#   Stage 1 (builder): rust:alpine — musl-native cargo build — plus node for
#     the esbuild/vendor web-bundle step. Everything a build needs, nothing
#     the service runs on.
#   Stage 2 (runtime): pinned alpine + the ffmpeg family + CA store; the
#     binary and the static tree only. No build tooling (design decisions
#     1-3, 8).

# ---------- Stage 1: builder ----------
FROM rust:1.101-alpine3.25 AS builder

# build-base: C toolchain — sqlx's "sqlite" feature bundles SQLite
# (libsqlite3-sys/bundled compiles it; design decision 2).
# nodejs/npm: esbuild bundles + htmx vendor copy (npm run build).
RUN apk add --no-cache build-base nodejs npm

WORKDIR /build

# Dependency layers first (design decision 10): Rust deps compile behind a
# dummy crate, JS deps behind the lockfile — source-only changes reuse both.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo 'fn main() {}' > src/main.rs \
    && cargo build --release \
    && rm -rf src

COPY package.json package-lock.json ./
RUN npm ci

COPY . .
# Regenerate the gitignored bundles (static/app.js, static/enroll.js,
# static/htmx.min.js) — .dockerignore keeps stale copies out of the context.
RUN npm run build

# Real build: deps are already compiled; only the locast crate rebuilds.
# The dummy build above leaves a stub `target/release/locast` + fingerprint.
# Cargo decides freshness by mtime: whenever the dependency layer re-ran
# (Cargo.toml/lock changed), the dummy artifacts are NEWER than the
# checked-out sources and cargo ships the stub (caught in run 53340693334:
# a 435 KB `fn main() {}` published as :latest). `cargo clean -p locast`
# turned out to be a no-op in this toolchain ("Removed 0 files", binary
# kept), so the stub's fingerprint and binary are removed explicitly —
# dependency artifacts stay cached, the real crate must recompile.
RUN rm -f target/release/locast \
    && rm -rf target/release/.fingerprint/locast-* \
    && cargo build --release
# Size trim (design decision 8): the default release profile does not strip.
RUN strip target/release/locast
# Tripwire: the stripped binary is ~18 MB; anything under 1 MB means the
# dummy stub shipped — fail the build loudly instead of publishing it
# (run 53340693334 published a 435 KB stub as :latest).
RUN test "$(stat -c%s target/release/locast)" -gt 1000000

# ---------- Stage 2: runtime ----------
FROM alpine:3.25

# ffmpeg provides both ffmpeg and ffprobe (readiness probes both, and the
# transcode path spawns ffmpeg). ca-certificates: rustls root store for
# MusicBrainz (reqwest). tzdata: cheap insurance for timestamps.
RUN apk add --no-cache ffmpeg ca-certificates tzdata \
    && adduser -D locast

WORKDIR /app

COPY --from=builder /build/target/release/locast /app/locast
# Assets are served CWD-relative (ServeFile/ServeDir on "static/..."):
# checked-in tree plus the regenerated bundles must land together
# (design decision 5).
COPY --from=builder /build/static /app/static

ENV LOCAST_ADDR=0.0.0.0:8080
EXPOSE 8080

# Liveness, never /readyz (design decision 4): during a library outage
# /readyz correctly fails, and a healthcheck on it would invite restarts
# exactly when the warm cache must keep serving. /healthz stays green.
# busybox wget is built in; assumes the default port — keep it in sync if
# LOCAST_ADDR is overridden.
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD wget -qO- http://127.0.0.1:8080/healthz >/dev/null 2>&1 || exit 1

USER locast
CMD ["/app/locast"]
