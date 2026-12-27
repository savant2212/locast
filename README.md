# Locast

Self-hosted personal music radio: a local audio library becomes a continuous,
per-user preference-driven queue, streamed to a phone PWA with offline caching.

See `openspec/changes/personal-music-radio/` for the planning artifacts
(proposal, design, specs, tasks) that govern this implementation.

## Requirements

- Rust (stable, 1.95+) with `cargo`
- Node.js (18+) with `npm` (for the esbuild/htmx web build)
- `ffmpeg` / `ffprobe` on `PATH` (needed from the audio-delivery tasks onward)
- `sqlite3` CLI optional (for inspecting `locast.db`)

## Build the web assets

```sh
npm install
npm run build
```

Bundles `ts/main.ts` into `static/app.js` (ESM) and vendors `htmx.min.js`
into `static/`. Re-run after editing anything under `ts/`.

## Run locally

```sh
cargo run
```

The service listens on `http://127.0.0.1:8080` by default. Override with:

- `LOCAST_ADDR` — bind address, e.g. `0.0.0.0:8080`
- `LOCAST_DB` — SQLite file path, default `locast.db` (WAL mode; created on
  first run with migrations applied)

Open `http://127.0.0.1:8080` in a browser. The shell is server-rendered
(Askama) with htmx partial updates and minimal TS modules; the service worker
caches only the static app shell.

## Quality ladder (transcode rungs)

Audio is transcoded on the fly into a configurable ladder of bitrate steps
(design.md Decision 5). MVP default: **Opus (Ogg/Opus)** at
`64 / 128 / 192 / 256` kbps with **192 kbps** as the default rung
(Android Chrome target); the `128`/`64` rungs exist for measured throughput
scarcity and `256` is the archive-parity rung (also the libopus encoder
ceiling).

```toml
[quality]
codec = "opus"        # ffmpeg encoder name (future: "aac" for iOS)
container = "ogg"     # output container (future: "mp4" for AAC)
levels = [64, 128, 192, 256]  # strictly ascending, positive
default_level = 192   # must be one of the rungs
```

Default selection rule: a requested quality that is a known rung is served
at that rung; anything else falls back to `default_level`. Validation
rejects empty/unsorted/duplicate/zero rungs, a default outside the ladder,
and empty codec/container. An AAC ladder (e.g. 96/160/256) validates the
same way — codec/ladder are config-driven for the deferred iOS work.

Note: libopus streams cap at 256 kbps, matching the top default rung; a
config-level clamp keeps operator-configured rungs at the encoder maximum.

The PWA picks each track's rung client-side (design.md Decision 5): it
measures download throughput while a track loads and requests the
highest rung that fits 80% of the measurement — `128`/`64` under measured
scarcity, `256` when bandwidth allows, and the `192` default until the
first measurement. The server stays stateless: unknown rungs still fall
back to `default_level`, so a stale client ladder can't break playback.

## Streaming and Range/seek

`GET /api/stream/{trackId}?quality=...` serves the transcoded artifact with
exact `Content-Length`, `Accept-Ranges: bytes`, and `no-store`. Single
`bytes=` range requests are served as `206 Partial Content` with exact
`Content-Range` (open-ended `bytes=N-`, suffix `bytes=-N`, and past-EOF
clamping supported; multi-range/malformed headers fall back to the full
`200`; unsatisfiable ranges get `416`). A range request that arrives while
the artifact is still being transcoded waits on the same in-flight job
(single-flight per cache key), so seeking works even on a cold cache.

**Reverse-proxy notes:** audio responses are `no-store` to keep proxies/CDNs
from caching personal streams. The proxy must pass `Range`/`206` through
unmodified and must not buffer or rewrite the audio body:

- **nginx**: `proxy_pass` forwards Range headers and 206 responses by
  default; do not add `proxy_cache` rules for `/api/stream/`, and avoid
  `proxy_buffering on` with large bodies if latency matters (buffering is
  safe but adds disk I/O).
- **Cloudflare**: proxying is fine (Range passthrough is default); keep
  cache rules off `/api/stream/*` — the `no-store` header already prevents
  caching, but an explicit "Bypass cache" rule is belt-and-braces.
- Any proxy that strips `Range`, rewrites `Content-Range`, or coalesces
  responses breaks seek/resume; verify with
  `curl -H 'Range: bytes=0-1023' -D - <stream-url>` (expect `206`).

Transcode robustness: `transcode.concurrency` (default 2) bounds parallel
ffmpeg jobs, and `transcode.timeout_secs` (default 600) kills a hung
encoder so it can never leak a concurrency permit. Transcode failures
return a clear `502` (source, rung, and bounded ffmpeg stderr) and are
**not** cached — the next request retries. `StreamCache::prewarm` is the
cache hook point for Decision 4's head pre-warm (start/join a transcode
job without serving); wiring it to the queue's upcoming #1/#2 lands with
the PWA queue work.

## Authentication (WebAuthn passkeys)

Regular users authenticate with **passkeys only** (no passwords, no
self-registration): an admin creates the account and issues a single-use,
24h enrollment token; the token URL (`/enroll?token=…`) opens the
redemption page, which consumes the token in the first ceremony and ends
**in an established session**. Later logins are zero-typing assertions
scoped to the user's credentials (`allowCredentials`); the device
remembers its login. Unknown logins, disabled accounts, and bad
assertions all fail with the same indistinguishable error under the auth
rate limit (10/min per IP+account).

The **admin** additionally uses password + TOTP + passkey: the admin web
view login submits all three factors in one step and a session is
established only after all three verify. Admin web access is enabled only
after all three factors are enrolled (bootstrap prints the TOTP secret/QR
and the passkey enrollment URL).

API surface (all `no-store`, session-cookie authenticated):

- `POST /api/auth/webauthn/register/options` + `/verify` (enrollment token)
- `POST /api/auth/webauthn/login/options` + `/verify` (assertion login)
- `POST /api/auth/admin/login/options` + `/verify` (three-factor admin)
- `POST /api/auth/logout`, `GET /api/me`

Sessions are opaque server-side rows behind an `HttpOnly` + `Secure` +
`SameSite=Lax` cookie (30d sliding, max 5 concurrent per user, oldest
evicted); disabling a user or revoking passkeys revokes their sessions
immediately. State-changing requests are origin-checked against the pinned
hostnames (config `webauthn.origins` + `security.origin_allowlist`).

Personal radio API (session-user scoped; payloads pinned per design.md
Decision 14):

- `POST /api/me/feedback` — `{ eventId, clientTimestamp, trackId,
  type: like|dislike|like_removed|dislike_removed|skip|partial,
  listenedPositionMs?, durationMs?, pickReason? }`; UUID-deduped, scoped
  to the acting user. Skips/partials also record playback outcomes
  (`play_history`); partials carry no preference signal. Skip/dislike
  mutate the queue (evict affected entries, keep the head stable,
  recompute only the tail).
- `GET /api/me/queue` — `{ nowPlaying: { trackId }, upcoming: [ {
  trackId, pickReason, quality } ], queueDepth }`; materializes the
  per-user queue (12 upcoming + now playing) on first read.
- `POST /api/me/queue/advance` — `{ eventId, clientTimestamp, trackId }`;
  `trackId` must be the current now-playing track (stale advance → `409`,
  client refetches). Records the completed play and refills the tail.

Queue picks come from the pure `FeedbackRadioStrategy` (design.md
Decision 6): signals recomputed at selection time from raw events,
genre-balanced two-stage selection with a non-zero floor, discovery
slots with counter guards, and pick-based windows over the
append-only selection log. All tuning lives in the `[sequencer]`
config section.

The PWA lives at `/` (task 6.1): a static, service-worker-cached app shell
with the passkey login view, now-playing view, playback controls, the
server-rendered upcoming-queue partial (`/ui/queue`, htmx swaps) and a cache
status line. For testing without a browser, operators can still create
sessions server-local:

```sh
cargo run -- session create <login>
```

## Admin web view (dedupe review + catalog + bad metadata)

The authenticated minimal admin web view (design.md Decision 10) lives at
`/admin`:

- **Dedupe review** (`/admin`): ambiguous duplicates the scanner could not
  auto-group (missing tags, duration/album conflicts) are listed as review
  cards with side-by-side metadata and file sources, suggested groups by
  normalized artist+title, and per-track actions:
  - **merge others into this** — remaps every user's feedback/selection/
    history/queue/imported-listen references to the target track, attaches
    the merged-away track's file sources, and tombstones the old ID so stale
    references never dangle;
  - **split selected into new track** — moves the chosen file sources into a
    new logical track (optionally with overridden artist/album/title);
    references stay with the original track;
  - **never auto-group** — excludes the track from automatic grouping.
- **Catalog** (`/admin/catalog`): browse/search the catalog with per-track
  detail pages (metadata, MBIDs, file sources).
- **Bad metadata** (`/admin/metadata`): tracks still missing artist/album/
  title after path & filename derivation. Each row is previewable in place
  (lowest-quality stream; delivery never records play history) and editable
  inline. Saved values survive rescans — derivation and tags never
  overwrite a stored value; empty submissions are rejected (edits set
  fields, they never clear them).

Manual decisions persist across rescans: tombstoned IDs and tracks in
`manual`/`never_auto_group` dedupe state are never re-processed by the
automatic dedupe pass. Account management stays CLI-only (`locast user …`,
`locast token …`, `locast passkey …`).

Admin web access is enabled only after all three admin factors are enrolled
(password + TOTP at bootstrap, passkey via the printed enrollment URL);
accounts missing any factor are rejected with 403.

The server-local session bridge remains available for debugging/CLI work:

```sh
cargo run -- session create admin
# → prints a session id; set it as the locast_session cookie
#   (DevTools → Application → Cookies, or document.cookie locally)
```

JSON API surfaces (all `no-store`, session-authenticated):
`GET /api/catalog/tracks[?q=&limit=&offset=]`, `GET
/api/catalog/tracks/{trackId}`, `GET /api/admin/dedupe/review`, and
`POST /api/admin/dedupe/{merge|split|override}` (form or JSON bodies; htmx
requests get re-rendered review fragments).

## Deployment & operations

### Configuration

The service reads `locast.toml` from the working directory, or the file named
by `LOCAST_CONFIG`. `LOCAST_ADDR` / `LOCAST_DB` env vars override the
config's `listen_addr` / `db_path` as a local-run convenience. The file is
validated at startup (quality ladder ordering, https-only pinned origins,
valid CIDRs, etc.) — a bad config fails fast with a named error.

A deployment-shaped example:

```toml
listen_addr = "127.0.0.1:8080"     # bind; keep loopback behind a TLS proxy
db_path = "locast.db"              # SQLite (WAL); created with migrations

[[library_roots]]
path = "/srv/music"
kind = "local"                     # "local" | "nas"
watcher = "native"                 # "native" | "poll" | "off"
poll_interval_secs = 300           # used when watcher = "poll"

[rescan]
schedule_secs = 3600               # background rescan interval

[webauthn]
rp_id = "radio.example.com"        # public hostname (passkey scope)
origins = ["https://radio.example.com"]  # https required (http allowed only for localhost dev)

[session]
cookie_secure = true               # Secure flag: needs HTTPS end-to-end
same_site = "Lax"
max_concurrent = 5
lifetime_days = 30

[security]
trusted_proxy_cidrs = ["10.0.0.0/8"]   # X-Forwarded-For trusted only here
origin_allowlist = ["https://radio.example.com"]
auth_rate_per_min = 10
stream_rate_per_min = 60

[quality]
codec = "opus"
container = "ogg"
levels = [64, 128, 192, 256]
default_level = 192

[transcode]
concurrency = 2
cache_dir = "cache/transcode"      # disposable transcode cache
cache_max_mb = 10240
timeout_secs = 600

[backup]
dir = "backups"                    # validated: outside every library root
schedule_secs = 86400              # daily VACUUM INTO snapshots
keep = 7

[enrichment]
api_base = "https://api.listenbrainz.org"
min_request_interval_ms = 1000     # validated >= 1000 (mandatory minimum)
batch_size = 200
cache_ttl_days = 90
miss_ttl_days = 30
daily_sweep = false                # optional expired-MBID sweep, off by default
similar_artists = false            # optional similar-artist hint caching, off by default
similar_api_base = "https://labs.api.listenbrainz.org"

[imports]
max_upload_mb = 50                 # streaming upload cap per archive
max_entries = 2000                 # max ZIP entries
max_uncompressed_mb = 250          # max uncompressed bytes streamed
max_line_bytes = 65536             # max single JSONL line (64 KB)
rate_per_hour = 5                  # imports per user per hour
```

`[sequencer]` tuning lives in its own section (see `src/config.rs` for the
full list and defaults).

### Library roots

Configure every music directory under `[[library_roots]]` (`path` is
required; `kind` distinguishes local disks from NAS mounts for retry
behavior; `watcher` picks inotify/FSEvents, polling, or off). The scanner
runs at startup and on the `[rescan]` schedule; changes are also picked up
by the watcher. Files whose tags lack artist/album/title get those fields
completed from the directory structure and filename (tags always win;
unconfident derivations stay empty and surface on the admin
[bad metadata](#admin-web-view-dedupe-review--catalog--bad-metadata) page).
A manual pass:

```sh
cargo run -- rescan        # prints added/updated/unchanged/skipped/errors
```

### Bootstrap the admin

```sh
cargo run -- admin bootstrap
# prompts for the admin password twice (or: --password-stdin with both
# lines piped in), then prints:
#   - the TOTP secret + otpauth URI (scan the QR with an authenticator app)
#   - the admin passkey enrollment URL (/enroll?token=…)
```

Admin web access activates only after all three factors exist
(password + TOTP now; passkey once the enrollment URL is opened in a
browser over HTTPS).

### Users, enrollment tokens, passkeys

```sh
cargo run -- user create <login>        # creates the user, prints a
                                        # single-use 24h enrollment URL
cargo run -- token issue <login>        # re-issue an enrollment URL
cargo run -- user disable <login>       # disable (sessions revoked at once)
cargo run -- user enable <login>
cargo run -- passkey revoke <login> <credential-hex>
```

The enrollment URL opens `/enroll?token=…` on the public origin; the first
ceremony consumes the token and ends in an established session.

### TLS termination (nginx / Cloudflare)

The service speaks plain HTTP; terminate TLS at a reverse proxy:

- **WebAuthn origin pinning**: `webauthn.rp_id` must equal the public
  hostname users actually visit, and `webauthn.origins` /
  `security.origin_allowlist` must contain the full `https://…` origins
  (config validation rejects anything else). Passkeys and the origin check
  on state-changing requests are both bound to these values — a mismatched
  hostname breaks login even if the proxy works.
- **Client IPs**: the service sees the proxy's address; rate limiting
  trusts `X-Forwarded-For` only from `security.trusted_proxy_cidrs`, so
  pin the proxy subnet there (or leave it empty to rate-limit per
  connection address).
- **Secure cookies**: `session.cookie_secure = true` (default) requires
  users to reach the app over HTTPS; with plain-HTTP access the session
  cookie is dropped by browsers.
- **Audio**: keep cache rules off `/api/stream/*` and pass `Range`/`206`
  through unmodified — see [Streaming and Range/seek](#streaming-and-rangesseek)
  for the nginx/Cloudflare specifics. Auth responses are `no-store`
  everywhere; do not add proxy caching for `/api/` or `/ui/`.

Example nginx upstream (TLS terminating, audio passthrough):

```nginx
server {
    listen 443 ssl;
    server_name radio.example.com;
    # ssl_certificate … ; ssl_certificate_key … ;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        # no proxy_cache for /api/ or /ui/ — everything is no-store
    }
}
```

Verify Range passthrough through the proxy:
`curl -H 'Range: bytes=0-1023' -D - https://radio.example.com/api/stream/<id>`
expect `206` with an exact `Content-Range`.

### Dependencies

- `ffmpeg` / `ffprobe` must be on `PATH` for the account running the
  service — transcoding fails loudly (named `502`) without them; the
  indexer degrades gracefully but audio delivery does not start.
- SQLite is embedded (WAL); no server process. The DB file plus its
  `-wal`/`-shm` siblings are the whole state.

### Health and status

- `GET /healthz` — liveness: `200 {"status":"ok"}` whenever the process
  serves; `no-store`.
- `GET /readyz` — readiness, each dependency reported distinctly: DB
  reachable + migrations applied, `ffmpeg`/`ffprobe` present, ≥1
  configured root readable, transcode cache dir writable. `200` with a
  `checks` map when ready; `503` with named per-dependency `errors`
  otherwise. Both endpoints are `no-store` and carry no secrets.
- `locast status` — server-local equivalent (same checks as `/readyz`),
  prints one line per dependency and exits non-zero when not ready —
  usable directly from monitoring/cron:

  ```text
  database: ok (reachable, migrations applied)
  ffmpeg: ok (ffmpeg version 9.1 …)
  ffprobe: ok (ffprobe version 9.1 …)
  library_roots: ok (1/1 configured root(s) readable)
  transcode_cache: ok (cache/transcode writable)
  status: ready
  ```

### Metadata enrichment (ListenBrainz-derived)

A background worker enriches the catalog with canonical MusicBrainz
metadata (genres/tags with counts, artist credits, release year, ISRCs,
CAA id) from the ListenBrainz metadata API (design.md Decision 12). It
fetches **only unknown or TTL-expired recording MBIDs** — never cached
ones, never on the playback/sequencing path (an API outage can't affect
the radio).

- **Triggers:** after each completed library index (and ListenBrainz
  import), the `locast enrich` CLI (enqueue + drain in-process), and an
  optional daily sweep (`enrichment.daily_sweep`, off by default).
- **Throttling:** a mandatory minimum interval (validated ≥ 1s) between
  any API calls, ~200 MBIDs per batch, UUIDs pre-validated client-side,
  identifying User-Agent, hybrid backoff (rate-limit hints capped 1h;
  bare 429/transport/5xx exponential from 1s capped 15 min).
- **Miss vs failure:** only well-formed 200 JSON absences are
  negative-cached (~30-day TTL); HTML verification pages, 429s and 5xx
  never are; a 400 quarantines the MBID without a retry storm.
- **msid-only resolution:** imported listens carrying only a
  `recording_msid` (no MBID) are resolved through batched
  `POST /1/metadata/lookup/` in the same worker under the same
  interval/backoff rules, with the per-item name char cap applied
  client-side; resolved MBIDs feed the normal match/enrich flow,
  unresolved ones remain taste-only signals.
- **Similar-artist hints** (optional, `similar_artists = true`): the
  worker also caches similar-artists per catalog artist MBID under the
  same interval rules; the queue's discovery selection reads the cache
  (pure DB read — never an external call on the sequencing path).
- Progress is persisted in SQLite (`enrichment_queue`) and resumable
  across restarts.

### ListenBrainz history import

Authenticated users import their own listening history from the PWA:
`POST /api/me/imports/listenbrainz` (multipart ZIP) spools the upload
under strict streaming limits — upload size, ZIP entry count, total
uncompressed bytes, and per-line length are all configurable
(`[imports]`) — creates a per-user import job, and answers
`202 { job_id }`. `GET /api/me/imports/{job_id}` reports
`queued | processing | done | failed` with counts and error details;
oversized or malformed archives fail the job with a clear error
without affecting existing history. Identity comes exclusively from
the authenticated session (the archive's `user.json` is informational),
jobs are private to their owner (foreign job ids 404), uploads are
rate-limited (default 5/hour/user), and all responses are `no-store`.
Jobs interrupted by a restart are marked failed at startup and stale
spool files are pruned.

Imported listens are **idempotent**: deduped by
`(user, round(listened_at), recording_msid)` — float epochs rounded to
integer seconds — so re-uploads add no duplicates. The PWA shows
upload progress and, once the job finishes, a summary
(`imported` / `matched to library` / `used for taste only`) streamed
in via htmx partial swaps. Each new listen is
recorded as an **imported completed-play implicit positive**
(`+0.2 * 2^(-age/30d)`, decayed like native completed plays — never a
like or a skip) with import provenance (`source='import'` + job id).
Matching order: `recording_mbid` (from the listen or a previously
resolved msid mapping), then normalized `(artist, title[, duration])`.
Unmatched listens stay **taste-only signals**: their genres (from
cached metadata) still seed per-genre inclination and discovery
grounding, and their unknown msids/MBIDs queue for the batched
enrichment path. Explicit feedback always wins (a dislike excludes a
track despite imported history). `DELETE /api/me/imports` clears the
user's imported history (native history is untouched); "replace" is
clear + re-upload.

### MusicBrainz ws/2 fallback (manual mapping)

Tracks without a recording MBID can be resolved against MusicBrainz
`ws/2` (rate-limited 1 req/s). Decision 12 acceptance criteria: at most
5 candidates, auto-bind only on a single strong candidate (normalized
artist+title match **and** duration within ±5s); ambiguous matches are
left unbound for manual mapping. Bound MBIDs are cached in the shared
metadata cache (provenance `musicbrainz-ws2`).

```sh
locast match <track-id>
# → "bound <track-id> -> <mbid>" | "no candidate met the acceptance
#    criteria — left unbound" | "ambiguous (N strong candidates) —
#    manual mapping needed: …"
```

### Backup

Snapshot backup runs by default (design.md Migration Plan): online
`VACUUM INTO` snapshots — no downtime — plus an **automatic
pre-migration snapshot at every startup**, so a bad migration stays
recoverable by restore.

```toml
[backup]
dir = "backups"        # validated: must be outside every library root
schedule_secs = 86400  # default: daily
keep = 7               # newest snapshots retained; older ones pruned
```

- Each snapshot is `locast-<UTC timestamp>.db` with a copy of the config
  file (`locast.toml`) alongside.
- On demand: `locast backup` prints the snapshot path (same retention).
- **Restore drill** (an acceptance step, not just documentation —
  exercised automatically by the test suite): stop the service →
  replace the DB from a snapshot, dropping stale sidecars:

  ```sh
  rm -f locast.db-wal locast.db-shm
  cp backups/locast-<ts>.db locast.db
  ```

  → start → `locast status` verifies readiness (DB reachable,
  migrations applied).
- **Never backed up**: the transcode `cache_dir` (regenerated on
  demand) or client-side caches — disposable by design. The database
  file plus its `-wal`/`-shm` siblings are the whole state; a hot
  manual snapshot is `sqlite3 locast.db "VACUUM INTO 'snap.db'"`.

## Layout

- `src/main.rs` — Axum server, routes, Askama shell, server-local CLI
- `src/db.rs` — SQLite (WAL) storage entry point / repository boundary
- `src/session.rs` — session lifecycle + request auth extractors (login
  ceremonies land with task 3.2)
- `src/indexer.rs`, `src/dedupe.rs` — library scanning and dedupe passes
- `src/catalog.rs` — catalog listing/read endpoints for authenticated users
- `src/admin.rs` — admin web view: dedupe review, merge/split/override,
  catalog browse
- `migrations/` — sqlx embedded migrations
- `templates/` — Askama templates
- `ts/`, `static/`, `scripts/` — PWA client sources, built assets, vendoring
- `openspec/` — planning artifacts
