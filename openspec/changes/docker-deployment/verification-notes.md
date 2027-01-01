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

## CI bring-up and first publish (2027-01-01, runs on GitHub)

- **SHA-256 checkout blocker**: this repo uses SHA-256 object IDs
  (`extensions.objectFormat=sha256`). `actions/checkout@v4` inits the
  runner repo SHA-1 — runs 53061687121 (both attempts) and 53062918155
  died at Checkout (`couldn't find remote ref <sha>`, then
  `mismatched algorithms: client sha1; server sha256`). The format-detect
  fix shipped in checkout v6.0.3 (actions/checkout#2439); v4/v5 latest
  lack it. Bumped to **checkout@v7** (commit 50a9813) — run 53063135605
  succeeded end-to-end.
- **Dummy-binary catch**: the first published image (digest
  `e04fbf8a…`) shipped a **434 KB stripped `fn main() {}` stub** — context
  source mtimes predate the dummy-build artifacts, so cargo considered the
  locast crate fresh and never recompiled it. Fixed with
  `cargo clean -p locast` before the real build (commit c3a138a); rebuild
  run 53064248778 succeeded (~3 min — GHA layer cache working). The
  published binary is a **17.4 MB ELF musl** executable.
- **Tags**: first publish showed `edge`, `latest`, `sha-50a9813` — the
  designed scheme (master → edge/latest/short-sha). Current latest =
  digest `sha256:02d60f7c…`, matching the VPS pull exactly (task 3.2).
- **Image**: 149 MB total; pulls fine on the VPS's **Docker 18.06.1-ce**
  (no upgrade needed — buildx output is 18.06-compatible). Runtime image
  contains no node/npm/cargo/rustc/gcc/cc/ld (checked in-container,
  exit 127 on all).

## VPS deployment — infra-first (2027-01-01, savant@vps.savant.so)

Server facts: Debian 13 x86_64, Docker 18.06 (no compose plugin — the
documented `docker run` path is the operative one), nginx 1.26.3 on
80/443, 31G free, `savant` uid 1000 = the image's `locast` uid 1000
(no chown needed for the bind volumes).

- `/opt/locast/{data,cache,backups,library,nginx}` created; `locast.toml`
  written (placeholder root `/library`, webauthn/origins for
  locast.savant.so, loopback trusted-proxy CIDRs).
- Container: `docker run -d --name locast --restart unless-stopped
  -p 127.0.0.1:8080:8080 -e LOCAST_CONFIG=… + 5 volume mounts` — **Up,
  healthcheck healthy, 0 restarts**, running as `locast` (uid 1000).
  Host bind is loopback-only (nginx is the sole entry point).
- Smoke (host loopback): `/healthz` 200 `{"status":"ok"}`; `/readyz`
  all checks ok (migrations applied, ffmpeg/ffprobe, root readable,
  cache writable); index 200 (4706 B); `/static/app.js` 200 (45260 B —
  byte-identical size to the local esbuild build); in-container
  `locast status`: **ready**, warm 0/0 (empty catalog), degraded: no;
  container egress HTTPS ok (wget example.com); db files created in
  `/opt/locast/data` (owner matches container uid).
- Two operational missteps caught and fixed en route (both mine, both
  now documented by their failure modes): first `docker run` omitted
  `-e LOCAST_CONFIG` (defaults → relative db in the root-owned /app →
  SQLITE_CANTOPEN crash loop; the compose.example.yml run-fallback
  carries the flag correctly); `trusted_proxy_cidrs` needs CIDR
  notation (`127.0.0.1/32`, `::1/128`) — validation rejected bare IPs.

## nginx handoff (staged, needs sudo)

`/opt/locast/nginx/locast.savant.so.conf` staged (HTTP vhost, proxy to
127.0.0.1:8080, `client_max_body_size 55m` > the 50 MiB import cap).
DNS `locast.savant.so → 194.67.223.64` already resolves (this VPS);
the existing letsencrypt cert is NOT a wildcard (SAN: vps.savant.so
only), so locast.savant.so needs its own certbot run. Install commands
handed to the user (sudo password required — not runnable by the agent).

## Still open (library-dependent)

- 2.1 — `docker compose config` validation: no compose binary exists in
  any available environment (VPS is 18.06 without the plugin; dev Mac has
  no runtime). YAML parses, structure manually reviewed, and the
  docker-run fallback derived from the same example is proven working on
  the server. Left unchecked pending a compose-capable host or user
  acceptance of the equivalent evidence.
- 5.1 (stream serving) / 5.2 (outage contract) — need the library mount
  (user: "library will be mounted later"). Everything else in 5.1 is
  verified (start non-root, healthz/readyz, root readable, egress HTTPS).

## nginx + TLS completion (2027-01-01)

- First attempt (`certbot --nginx` plugin) 404'd the challenge: the
  plugin's temporary config wasn't in effect; the request fell through
  `location /` to the locast proxy (which 404s unknown routes — its
  `not found` text/plain matches the CA's report).
- Switched to **webroot — the house pattern** (all 12 other savant.so
  renewals use `authenticator = webroot`). Staged vhost updated with a
  permanent `location /.well-known/acme-challenge/ { root
  /opt/locast/acme; }` — `root`+URI semantics matches certbot's
  `<webroot>/.well-known/acme-challenge/<token>` placement exactly.
- Second attempt (webroot) also 404'd: nginx was still running the old
  vhost when certbot ran (the reload landed after it). After the reload,
  verified piece by piece: local v4/v6 loopback 200 on the nested path;
  external IPv4 200 (`curl -v`: connects 194.67.223.64, directly
  assigned on ens3/20 — no NAT); hairpin via public IP 200; AAAA
  2a0a:9300:d2::4c is the VPS's own address (`ip -6 addr`); `[::]:80`
  listener; v6 loopback 200. (An intermediate "external 404" was a test
  race — the probe fired before the file existed.)
- User ran `certonly --webroot` + `certbot --nginx` (443 + redirect) +
  reload. Final state verified: `https://locast.savant.so/` 200 (4706 B
  shell), cert CN=locast.savant.so (Let's Encrypt, expires 2027-04-01),
  http 301 → https, renewal recorded `authenticator = webroot`
  (deterministic; challenge location survives the --nginx rewrite),
  container healthy, `/healthz` 200 behind TLS.
- DNS: locast.savant.so has A 194.67.223.64 + AAAA 2a0a:9300:d2::4c —
  both this VPS.
