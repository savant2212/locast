# Proposal

## Why

A personal music collection stored as local files is not easy to listen to on a phone as a continuous, personalized "radio" experience. This change defines an MVP service that turns a local audio library into a per-user, always-playing stream of tracks shaped by each listener's feedback, playable from a phone PWA (including with intermittent connectivity).

## What Changes

- Introduce a local-file music library service that scans multiple configured roots (local disks / NAS) using ffmpeg decoders, with scheduled and directory-change-triggered rescans, extracting tags (artist/album/title/genre/year/duration) and grouping differently encoded copies of the same song as one logical track with multiple file sources; ambiguous duplicates are left separate for manual admin resolution.
- Introduce multi-user support from the start: admin-managed accounts with login sessions; regular users authenticate with passkeys only (WebAuthn, via admin-issued enrollment tokens), while the admin account uses passkey + password + TOTP; each user has isolated preferences, feedback, playback history, and their own generated queue.
- Introduce a feedback-driven personal radio sequencer (MVP strategy "A"): a continuous, auto-refilled per-user queue that selects next tracks using likes/dislikes/skips, file-tag signals, and per-genre inclination (favorite genres favored with a guaranteed non-zero probability floor for every genre), plus discovery slots and artist share caps that surface new/underexplored bands and prevent convergence to a closed group. Rule-based (B) and seed/similarity (C) sequencing are explicitly deferred as future strategies behind the same seam.
- Enrich catalog and imported listens with canonical MusicBrainz-derived MBIDs, genres/tags, and optional similar-artist hints via batched, unknown-only, interval-throttled API calls cached in SQLite (no full dump import or Postgres replica); playback and sequencing read only the local cache.
- Allow each authenticated user to import their own ListenBrainz listening-history export ZIP from the PWA (per-user, idempotent, privacy-scoped) to seed genre inclination and discovery on day one, including taste signals from listens with no local file match.
- Introduce audio delivery as discrete tracks (HTTP audio with Range/seek) with on-the-fly transcoding (ffmpeg-class) and per-track adaptive quality selected from measured client throughput (strategy "A"). MVP targets Android (Chrome PWA) with an Opus quality ladder (64/128/192/256 kbps, default 192); iOS/AAC ladder and mid-track ABR (HLS/DASH, "B") are deferred.
- Introduce a phone PWA client that plays the continuous queue, exposes play/skip/like controls and Media Session integration, measures throughput to request appropriate quality, and supports offline playback by auto-prefetching upcoming tracks plus user pin/download. When the server/next track is unavailable, the PWA fills the queue from local cache.
- Client roadmap (decided): the PWA is the MVP client; once the initial implementation is feature-complete it will be **replaced by a Flutter native application** (first-class Android Auto/CarPlay, native passkeys, background playback) consuming the same server API — planned as a separate follow-up change.
- Out of scope (MVP): Funkwhale or other remote catalog sources; rule-based/seed-similarity sequencing; mid-track HLS/DASH ABR; native mobile apps; third-party Subsonic-client compatibility; open self-registration/SSO; password login for regular users.

## Capabilities

### New Capabilities
- `library-indexing`: Scan multiple configured local/NAS audio roots, extract ffmpeg-decodable metadata/tags, group duplicate encodings into logical tracks with multiple sources, and expose manual resolution of ambiguous duplicates; maintain the shared catalog used for playback and sequencing.
- `user-auth`: Admin-managed multi-user accounts, passkey-only listener authentication, three-factor admin authentication (passkey + password + TOTP), and authenticated sessions with per-user isolation of preferences and playback state.
- `personal-sequencing`: Per-user feedback capture (like/dislike/skip/play history) and a continuous auto-refilled "personal radio" queue using feedback + tag signals, per-genre inclination with a non-zero floor, discovery slots, and anti-monopoly caps (strategy A), with a seam for future strategies.
- `audio-delivery`: Serve discrete tracks over HTTP with Range/seek, on-the-fly transcoding, and per-track adaptive quality selection based on measured throughput.
- `offline-playback`: PWA playback experience with Media Session controls, auto-prefetch and user pin/download caching, and offline queue fallback from local cache when the server is unreachable.
- `musicbrainz-enrichment`: Canonical MusicBrainz identifiers, genres/tags, and similar-artist hints enriched in batched, unknown-only, interval-throttled requests and cached locally in SQLite for shared sequencing use.
- `listen-history-import`: Per-user PWA import of ListenBrainz export ZIPs, privacy-scoped and idempotent, converting historical listens into decayed implicit positive signals that seed personal sequencing.

### Modified Capabilities
<!-- None: greenfield project with no existing specs. -->

## Impact

- New Rust backend service (Axum/Tokio + SQLite in WAL mode) serving server-rendered HTML + htmx views with small TypeScript modules and a Service Worker for the PWA; no existing codebase to modify.
- External dependency: ffmpeg (or equivalent) for on-the-fly transcoding.
- Optional external metadata dependencies: ListenBrainz metadata API (batched, interval-throttled, primary), MusicBrainz ws/2 API (fallback) and ListenBrainz similar-artists (optional), all cached in SQLite; core MB data CC0, tags/genres/ratings/annotations CC BY-NC-SA 3.0.
- Persistent storage: SQLite (WAL) for shared library catalog, MusicBrainz metadata cache, and per-user state (accounts, feedback, history, import jobs, queue state); audio stays on configured filesystem roots and transcoded artifacts are cached separately on disk.
- Server APIs (MVP surface specified in `design.md` Decision 14): auth/session, library/admin, feedback events, next/queue, track streaming/transcode, and per-user ListenBrainz import (PWA upload).
- Device/browser constraints: PWA storage quota/eviction for cached audio; Media Session and Range-request support; offline/service-worker behavior on target phones (Android Chrome MVP; iOS later).
- Operational/security: exposed on public internet behind a TLS-terminating reverse proxy (nginx/Cloudflare or similar); app enforces secure cookie/origin/rate-limit defaults and trusts forwarded headers only from configured proxy IPs. Admin operations are split per `design.md` Decision 10: server-local CLI for account/ops tasks plus an authenticated minimal admin web view for dedupe review and catalog browse.
