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

## Scan-starvation bug found during library-mount verification (2027-01-01)

Symptom once the SMB library mount went live: the web interface stopped
responding entirely (https timeouts; healthz/readyz 000 even from the VPS
loopback), so the login page — and therefore the passkey prompt — never
loaded on any device. Container: running, restarts=0, no OOM, listener
socket LISTEN with connections queueing unaccepted (Recv-Q 2), zero log
output after "listening".

Root cause (evidence: `ps -L` thread dump — two threads in D state on
`wait_for_response` + `folio_wait_bit_common`, i.e. uninterruptible CIFS
waits): the VPS has 2 CPUs → tokio runs 2 workers, and the indexer's
library I/O ran synchronously ON the runtime — scan_root's readdir walk,
scan_file's stat + ffprobe (`std::process::Command::output`, a blocking
subprocess that itself reads over SMB) + whole-file `sampled_fingerprint`
read, plus `dir_snapshot`'s full tree walk at spawn time AND every 300 s
poll tick (root is kind=nas, watcher=poll). On a local disk none of this
was visible; on a 200-460 ms lossy SMB path both workers parked in D-state
CIFS waits → accept() never called → server dead for the whole scan. This
violates the degraded-mode contract this project exists for: a slow or
unavailable library must degrade the LIBRARY, never the HTTP server.

Fix (src/indexer.rs, src/warmset.rs): every blocking library-I/O call moved
onto tokio's blocking pool via a `run_blocking` (spawn_blocking) helper —
scan_root directory enumeration, scan_file stat/probe/fingerprint (update
and insert paths), dir_snapshot (renamed `dir_snapshot_blocking` + async
wrapper; both poll call sites incl. the spawn-time first snapshot), and
the warmset fill reachability stat (tokio::fs). Scan semantics preserved
exactly: same traversal order, same read_dir error → walk_errors handling,
same fingerprint values (algorithm untouched). The blocking pool defaults
to 512 threads and scans are SCAN_GUARD-serialized → pool usage stays at
one task at a time. Fill/stream paths audited safe: fill_warm →
tokio::process ffmpeg (separate process), direct serve → tokio::fs,
health/reachability checks already spawn_blocking.

Verification: `cargo test` 222 passed / 0 failed / 1 ignored; bin build
warnings 6 (baseline 7 — none new). Deployment acceptance check **PASSED**
after redeploy (commit f0b268c, CI run 53140449143 success 2m36s, image
digest sha256:fd65b9d8…): while the startup scan runs against the mounted
share — /healthz 200 in 1.9 ms, /readyz 200, / 200 from the VPS loopback;
externally https://locast.savant.so/ 200 (4706 B shell), login page 200,
API auth wall 401. `ps -L` shows the tokio workers S (do_epoll_wait /
futex) with the D-state CIFS waits (`wait_for_response`) now on
blocking-pool threads — the exact inversion of the pre-fix failure.
Catalog continuity across the container replace: previously indexed
sources preserved (warm set grew 2 → 5 tracks across the restart;
unchanged files skip re-probe).

Follow-on finding (not this change): the mount path itself is slow —
~50 s/track indexing pace at best, fill ~0 artifacts warmed in minutes.
Pending a bulk-read throughput measurement (`dd` over the mount) to decide
path-fix vs sync-strategy before judging listen quality.

## A1 — WireGuard tunnel to the home share (resolved 2027-01-01)

The slow-path follow-up resolved via option A1: a WireGuard peer on the
VPS's existing wg0 (10.0.0.1/24, UDP 51820), desktop dialing out behind
NAT (10.0.0.2/32, PersistentKeepalive 25 — no router port-forwarding).
The direct IPv6 path had degraded to 888-1921 ms RTT / 33% loss riding
the VPS's ygg overlay (TUN, yggdrasil-style — TCP-mesh routing is the
worst carrier for SMB bulk); the tunnel takes the direct internet path.

Bring-up evidence chain: desktop initiations confirmed at the VPS NIC
(tcpdump: 148-byte initiations from the home router WAN 95.55.102.45 at
WireGuard retry cadence) but no handshake — root cause: VPS host firewall
(iptables-nft) had a catch-all input reject and no accept for udp/51820
(wg0 never had a peer; inbound was never opened). Fix: iptables INPUT
accept for udp/51820 (persistence on the VPS side is the user's infra
step). Post-fix: tunnel ping 20 ms / 0% loss; bulk read 7.4 MB/s (19 MB
FLAC in 2.6 s vs a 17-minute tree enumeration on the old path).

Cutover (container stopped -> lazy umount of the old mount, a stuck
D-state find held it -> fstab //10.0.0.2/music -> mount -> start)
verified: HTTP responsive during scan (healthz 200/7 ms — the starvation
fix holding), scan resumed with catalog preserved, fill warmed 5
artifacts / 9 pending — first-ever warm artifacts on the VPS.

## Task 5.1 — server smoke + playback (verified 2027-01-01)

On the VPS (image pulled from GHCR; container healthy; non-root):

- All original smoke items hold through the A1 cutover: /healthz 200,
  /readyz reflects real state, library root readable by the container
  user (the scan indexes it), outbound HTTPS ok.
- Isolation acceptance (task 6.1) re-verified in the same window: HTTP
  responsive (healthz 200/1.9 ms) while scans run against the mounted
  share.
- Playback: user logged in via passkey ("passkey login established a
  session" in the logs) and played a track through the web UI over
  https://locast.savant.so — user-confirmed.
- Transcode pipeline proven end-to-end over the tunnel: fill warmed 45
  artifacts (0.3 GiB) — each an ffmpeg transcode reading the source over
  the WireGuard tunnel at the 256 KiB/s pace cap (~1 track/30 s). This
  is the cache-lane transcode path on-demand serving shares.
- Note: locast does not log per-request stream serving at INFO, so the
  user-side confirmation is the primary evidence for the HTTP serve
  path; the fill artifacts + session log corroborate the pipeline.

Finding (data, not deployment): 3 files under "Motörhead (mp3)" are
skipped — "ffprobe missing duration" (no duration field in ffprobe's
format output for those files). They stay unindexed until a duration
fallback exists (candidate future change: derive duration from stream
codec + size, or parse ffprobe stream-level fields). Scan otherwise
healthy: 997+ tracks indexed and climbing at ~20/min over the tunnel.

Follow-up notes (deliberately not in this change): `sampled_fingerprint`
reads the whole file but hashes only head + last 1 MiB — a seek-based read
would cut scan bytes ~3.5x on slow mounts with byte-identical fingerprint
values; stream.rs cache-dir maintenance and the imports spool use std::fs
on local disk (fast, not a starvation risk).

## Task 5.2 — outage drill, first pass (2027-01-01): found a second starvation site

Drill: Windows WireGuard tunnel toggled OFF mid-scan (1022 tracks indexed,
baseline captured first: healthz/readyz 200, 0 restarts, root ok).

**Finding — the outage contract failed on the serve path.** The server went
fully unresponsive (healthz/readyz 000; the user's skip attempt surfaced as
an nginx 504). `ps -L` showed both tokio workers (early TIDs, created with
the runtime) in D state on CIFS waits (`wait_for_response`) — the blocking
pool held the scan/fill I/O correctly, but a second synchronous library
stat was running on a worker: `stream.rs`'s cache-miss reachability check
(`source.abs_path.is_file()`) in the on-demand serve path. The player's
next-track request (plus its prefetch) triggered it — exactly the scenario
the path's retryable-503 contract exists for. The skip path itself is
clean: `on_skip` → `refill` is a pure DB read (audited).

**Fix**: the reachability stat now runs via `tokio::fs::metadata`
(blocking pool) — same pattern as the warmset fill check. `cargo test`:
222 passed / 0 failed. Audit closed the remaining request-path surfaces:
queue/advance/refill/feedback = DB-only; `prewarm_head` catalog-only +
fire-and-forget; `check_roots` (readyz) and the status CLI probe both run
inside `spawn_blocking`; imports spool is `<db_dir>/imports-spool` (local
disk). No other sync mount I/O on a worker.

**Self-recovery observed** (soft-mount behavior, worth keeping): after the
CIFS soft/reconnect timeout expired (~6–8 min), the parked threads moved
D → S (`cifs_wait_for_server_reconnect`), file ops began failing fast, and
HTTP recovered on its own (healthz 200, ttfb ~2 s under scan-error load;
`stream source unreachable` 503 logged — the contract firing correctly).
The interrupted scan completed at 14:05:19 with the mount dead: catalog
intact (1025 tracks), per-file failures logged as skips (no catalog
loss), `walk_errors > 0` → server-side root marked Degraded (persisted
`last_ok_at` stayed NULL → CLI "last ok never").

**Surface-semantics note (not a bug, recorded for the 5.2 re-drill)**: the
status CLI's per-root line and readyz probe `read_dir` live — CIFS kept
serving cached directory listings during the outage, so the CLI said
`root ok` while the server's state machine said Degraded (file-level ops
failing). Degraded marking keys on enumeration errors; a pure file-op
outage with cached listings keeps those surfaces green while streams
503. Re-drill acceptance should therefore check the server-side signals
(walk-error log + degraded mode in the web UI / warm-set lines), not only
the CLI root line.

Residual (accepted, follow-up candidate): during an outage a cache-miss
stream request now parks on a blocking-pool thread until the mount's soft
timeout errors it (~minutes) before the 503 — the server stays responsive
(that was the invariant), but an app-level stat timeout could return the
retryable 503 faster.

**Status**: 5.2 stays open — the drill must be re-run against the fixed
image (needs push authorization → CI → redeploy) for clean evidence.

### Drill round 2 (fixed serve-path image): third starvation site found

Redeployed the round-1 fix (image `d156c357`, CI 53149621965); baseline
green (healthz 3.4 ms, root ok, scan re-discovering the outage-skipped
Godsmack files). Tunnel toggled off again: HTTP stayed fast for ~2 min
(workers idle, D-state waits isolated on the blocking pool) — then the
user's reload + skip froze it again (both workers D on `wait_for_response`;
"skip won't work, reloading blocks login on passkey request").

**Root cause — third instance**: `warmset::resolve_source`'s synchronous
`abs_path.is_file()`, called from `prewarm_head` — which every queue GET
(the player's constant polling), advance, and skip/dislike feedback
**await**. One player poll against the dead mount parked both workers.
(The round-1 serve-path fix was working; this is the queue-side twin.)

**Fix (`6f6ed92`)**: (a) `resolve_source` reachability via
`tokio::fs::metadata` (blocking pool); (b) `prewarm_head` detached —
spawned, never awaited — its doc always said fire-and-forget, but all
four call sites awaited it, so even with (a) the *response* would wait
on blocking-pool CIFS timeouts (nginx 504 persists). Audit closure:
`refill`/`playable_now_set`/`resolve_choice` DB-only; stream.rs cache-dir
scans local disk; readyz + status probes `spawn_blocking`. `cargo test`
222/0, 6-warning baseline unchanged.

**Recovery note**: while the mount is dead, container recreate is
impossible — Docker's bind preflight stats the source path and a dead
CIFS mountpoint answers "Host is down" → "source path does not exist".
Recovery paths: CIFS soft-timeout clears the park (~6–8 min), or the
tunnel comes back and the parked waits complete.

### Drill round 3 (round-2 fix image `bed6af09`): containment held, latency did not

Tunnel off again on the redeployed image. This time the server held:
healthz 1.4–2 ms throughout, workers idle (`do_epoll_wait`), restarts 0,
passkey login + UI session live, skip responded. All D-state I/O stayed
isolated on the blocking pool + spawned processes (peak: 18 parked
threads; a fill `ffmpeg` and a stray diagnostic `find` absorbed the
mount waits; load 10.4 = blocked-I/O count, not CPU pressure).

**Residual confirmed**: skipping to an unwarmed track left the player
"stuck" — the serve request's reachability stat (now async, but
unbounded) parked on the CIFS reconnect wait until the soft timeout
(minutes) before the 503 fired. Containment without a latency bound is
indistinguishable from a hang to the player.

**Fix (`3af7584`)**: `REACHABILITY_STAT_TIMEOUT` (5 s) bounds both
reachability stats — serve-path miss check and `resolve_source` (the
bound also stops the pool accumulating one parked stat per queue poll).
Timeout/error → unreachable → the same retryable 503, in seconds.
`cargo test` 222/0, baseline unchanged.

**Still open for 5.2**: degraded marking (the outage scan was still
crawling through CIFS timeouts at round's end), the fast-fail playback
re-test on the redeployed image, and the tunnel-on recovery check.

### Drill round 4 (latency-bound image `0be9cbea`): fast-fail confirmed, detection-latency gap found

Tunnel off again. Containment held from the first probe (healthz 1.1–1.5
ms ×3, workers idle, 0 restarts), and the **fast-fail cap verified
live**: five `stream source unreachable` 503s at 14:38:35–45 spaced by
the user's skip cadence (0.6–4.8 s apart), and the user confirmed
"skipping itself takes [the] expected several seconds" — the 5 s bound,
not the minutes-long park of round 3.

**User-reported gap**: skipping an unavailable track led to another
unavailable one — expected: the queue should lead to a *cached* track.
Mechanism: degraded marking is scan-end-driven, and the outage walk
crawls through CIFS timeouts for minutes; until it flips,
`any_root_degraded()` is false → planning offers full-catalog picks →
every skip 503s. The cached-set machinery (`replace_unplayable_upcoming`
+ `restrict_playable_now`) was ready; the *signal* arrived too late.

**Fix (`6e9746a`)**: `mark_root_degraded_now()` — the walk flips the
in-memory state on its **first** enumeration error (one warn log;
timestamps/persistence/recovery stay owned by the walk-end
`record_root_health`). Planning switches to the cached set within ~one
mount timeout instead of minutes. Test: flip without side facts;
`cargo test` 223/0, baseline unchanged.

**Remaining for 5.2**: re-verify on the redeployed image with the
tunnel still down (early marking fires within ~1 min → skip lands on a
cached track → cached playback serves), then tunnel-on recovery (Ok
transition + scan/fill resume) — then close.

### Drill round 4b (same image): enumeration-only marking lags; the 503s are the better signal

Re-verification exposed the limit of the walk-enumeration trigger: ~2
min after the cut, **no enumeration error had occurred** — the clean
scan minutes earlier had repopulated the CIFS attribute/directory
cache, and directory ops kept succeeding from it while data ops were
dead. Root stayed Unknown → planning unrestricted → the user kept
skipping through unplayable picks (containment itself stayed perfect:
healthz 1.6 ms, workers idle, 0 restarts).

**Fix (`2e84bff`)** — the reachability failures themselves are the
fast, reliable signal:
- Serve path + `resolve_source` mark the root degraded when the bounded
  stat **times out or IO-errors** (mount pathology). Discriminator:
  ENOENT (genuinely deleted file) = plain 503, no marking — the test
  suite caught the first version of this getting it wrong (deleted
  files would have degraded whole roots; `degraded_root_plans_from_the_
  cached_set` failed on exactly that). Prewarm runs on every queue GET,
  so the first poll after an outage marks without waiting for playback.
- `on_skip` ordering: degraded roots replan **before** the head is
  promoted — the old order carried a stale unplayable upcoming into
  now-playing even though the refill was about to evict it.
- `mark_root_degraded_now` logs the transition only on an actual flip
  (no spam under skip storms); walk-end `record_root_health` still owns
  persistence, timestamps, and recovery.

`cargo test` 223/0. Re-verification on the redeployed image (`c13e5402`):
cut → **marking fired from the prewarm signal at 14:59:02** (`Unknown →
Degraded, reason=prewarm source unreachable`, seconds after the cut —
the designed fast trigger), the player's in-flight stream + prefetch
requests drained as retryable 503s (14:59:02–08), containment perfect
throughout (healthz 1.3–1.8 ms, workers idle, 0 restarts), no hangs.

### Finding (follow-up candidate, out of this change's scope): degraded-empty dead end

After the flip the user's queue went **empty and the UI dead-ended**:
nothing playing, Skip disabled, "advance or skip the current track to
draw more picks" with no track to advance, and "the catalog may need
more tracks" while 1147 tracks were indexed. Mechanism: degraded
planning restricts candidates to the playable-now (cached) set — 66
artifacts, taste-concentrated (fill warms frequent artists first); the
strategy's tight exclusion windows (`recent_repeat_picks=10`, artist
cooldowns 3/max 1 and 8/max 2), fed by the drill's skip storm, excluded
the entire restricted set → 0 picks → the *designed* explicit
degraded-empty state ("an empty cached set yields the explicit degraded
state instead of retry loops", degraded-mode-caching task 5.1). It
self-heals on recovery: Ok transition → unrestricted planning → refill
on the next queue GET.

Follow-up candidates for the degraded-mode-caching change (not
docker-deployment): (1) relax the exclusion windows while degraded when
the restricted set is exhausted — playability beats variety during an
outage; (2) an actionable UI state for degraded-empty (the current
dead-end messaging is misleading); (3) the recorded surface split —
CLI root line / readyz say "readable" during cache-served outages
(CIFS attribute cache keeps `read_dir` succeeding) while the server's
state machine says Degraded.

### Recovery leg (drill 4b): recovery deadlock found, fixed, re-verification pending

Tunnel restored, but the queue stayed empty: the post-cut scan completed
silently at 15:04:53 (`Degraded→Degraded` — no transition log), and then
**no scan ran for 15+ minutes** despite three poll intervals. Cause: the
poll watcher is strictly snapshot-diff driven (`now != prev` → scan), and
a static library behind the CIFS attribute cache keeps serving an
identical listing — recovery depended on content changing, and the only
other scan path is the hourly scheduled rescan (default `schedule_secs
= 3600`). `locast rescan` (CLI) scans in its own process and cannot flip
the server's in-memory health, so it does not unstick the queue.

Fix (`f666e2f`): the poll loop forces a scan while the root is Degraded —
clean scan → Ok within one poll interval; still failing → retries next
tick. Change-driven detection unchanged for healthy roots. Test:
degraded + unchanged snapshot recovers to Ok (224/0).

Interim relief while awaiting the redeploy: container restart (startup
scan) — the redeploy's own restart subsumes it. Re-verification on the
redeployed image: cut → marking → skip-to-cached → restore → **Ok
transition within one poll interval without content change** → queue
refills → playback. Then 5.2 closes.

### Micro-drill (cache-serve clause): dead-end confirmed live, fixed

Redeployed (`6de6d388`), startup scan clean (`Unknown→Ok` at 15:26:46),
queue refilled, playback confirmed (first-play latency = the designed
on-demand transcode; artifact cached afterwards). Micro-drill for the
cache-serve clause: cut → flip fired at 15:32:44 (`Ok→Degraded`,
prewarm signal) → but 503s continued **after** the flip (23 total, same
track retried 3× in 7 s) and the user confirmed: "queue was several
times rearranged, but now is empty". Dead-end mechanism confirmed
live: replans restricted to the cached set ran, the variety windows
(recent-repeat picks, played-within-D-days, artist cooldowns) fed by
normal usage of the taste-concentrated warmed tracks exhausted the
restricted set → 0 picks → empty queue → player retrying stale picks.

Fix (`1da8432`): `SelectionContext.degraded` relaxes the three variety
gates in `eligible()` while degraded — playability and dislikes still
apply. Test: exhaustion history over the whole cached set still yields
picks (225/0). Re-verification on the next redeploy: cut → flip →
queue re-plans from the cached set with nonzero picks → **a track
plays from cache during the outage** → cache-serve clause evidenced
live, 5.2 closes.

### Task 5.2 closure (2027-01-01): outage contract verified end-to-end

Final verification drill on image `51a68837` (carrying the 6.8 recovery
rescan, the 6.9 variety relaxation, and the degraded-rung-fallback
change), 16:01–16:13 UTC:

- **healthz clause**: green through every outage (1.4 ms in the final
  drill), 0 healthcheck-driven restarts, workers never starved — across
  all four rounds, both micro-drills, and this drill.
- **Cached-stream clause, live**: cut ~16:02 → flip **16:02:10**
  (prewarm signal, seconds) → 4 retryable 503s drained the in-flight
  requests at the cut instant (none after — vs the 44-503 storm
  pre-fix) → 12+ replan picks 16:03:00–16:04:19 (6.9 relaxation; no
  dead-end) → queue full (1 playing + 11 upcoming) → **12 logged
  substitutions `256→192`**: the adaptive client played warm-set tracks
  from cache with the library dead (degraded-rung-fallback). User:
  "skip works correctly."
- **Recovery clause**: tunnel restored ~16:04 → the 16:04:10 poll tick
  forced a rescan (6.8: recovery must not depend on content change) →
  **16:06:59 `Degraded→Ok`** → queue refilled to depth (1+12), fill
  resumed (93 artifacts), zero 503s since 16:07 → user-confirmed
  normal 256 playback (on-demand transcode, no fallback).
- **readyz clause, as recorded**: the readyz/CLI display answered
  "readable" from the CIFS attribute cache during cache-served outages
  while the state machine enforced Degraded — the surface split is
  follow-up #3; the contract's behavior held at the state-machine level
  (marking, restricted planning, replans). Extended in this drill:
  `locast status` runs in its own process — its root/degraded line
  reflects DB timestamps, not the server's in-memory health.
- **Observations/follow-ups recorded from this drill**: (1) false-Ok
  recovery — a cache-served scan at 15:37:26 marked 1357 sources
  unavailable and still flipped `Degraded→Ok` (mass unavailable-marking
  must not flip the root to Ok — guard candidate); (2) poll-path scans
  log the health transition but not `scan complete` (that line belongs
  to `scan_all_roots`, the startup/CLI path — watchers must key off the
  transition, not the completion line); (3) poll-path scans skip the
  dedupe/enrichment passes (pre-existing: those run only via
  `scan_all_roots`).
