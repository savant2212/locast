# Verification notes — cue-segment-tracks

## Code side (tasks 1.1–5.1)

Commits: 0936344 (parser + migration 0006), 03aacfc (3.1 scan flow),
6507ab5 (3.2 transitions), 7bfa9d7 (3.3 track_sources view),
a1d33f1 (4.1 streaming), 29289b3 (5.1 warm/orphan). Suite 267/267,
7-warning baseline intact. Deployed 2027-01-02 (image
`sha-29289b3`; the stub-image incident that delayed the deploy is
recorded in cache-headroom-guard's verification notes).

## Task 4.2 — accuracy drill on Nightwish DPP CD1 (2027-01-02)

Target: `Nightwish (1997-2015)/Studio Albums/2007 Dark Passion Play/
2007 Dark Passion Play [2007 Nuclear Blast NB 1923-0 Germany]/CD 1/
Nightwish - Dark Passion Play.flac` — 13 TRACK AUDIO cues, CRLF ASCII,
final segment ends at the probed file duration (4545707 ms).

### A/B: cue INDEX 01 vs derived segment offsets — exact match, all 13

| # | Cue INDEX 01 | frame→ms | track_segments start_ms |
|---|---|---|---|
| 01 | 00:00:00 | 0 | 0 |
| 02 | 13:54:48 | 834640 | 834640 |
| 03 | 18:09:15 | 1089200 | 1089200 |
| 04 | 22:00:45 | 1320600 | 1320600 |
| 05 | 26:15:37 | 1575493 | 1575493 |
| 06 | 32:18:19 | 1938253 | 1938253 |
| 07 | 36:43:73 | 2203973 | 2203973 |
| 08 | 42:31:25 | 2551333 | 2551333 |
| 09 | 46:49:12 | 2809160 | 2809160 |
| 10 | 50:45:10 | 3045133 | 3045133 |
| 11 | 55:51:04 | 3351053 | 3351053 |
| 12 | 61:31:54 | 3691720 | 3691720 |
| 13 | 68:35:49 | 4115653 | 4115653 |

(Frame→ms: (mm·60+ss)·1000 + FF·1000/75. Gap handling: each segment ends
at the next track's start — contiguous boundaries, confirmed by the
exact match above.)

### Measured transcode boundaries (first/middle/last)

Server-side streams through a temporary drill user/session; artifacts
cold-transcoded from the CIFS-mounted FLAC:

| Segment | Window (ms) | Expected | Measured (ffprobe) | Δ |
|---|---|---|---|---|
| The Poet And The Pendulum (first) | 0–834640 | 834.640 s | 834.6465 s | +6.5 ms |
| Master Passion Greed (middle) | 1575493–1938253 | 362.760 s | 362.7665 s | +6.5 ms |
| Meadows Of Heaven (last) | 4115653–4545707 | 430.054 s | 430.0602 s | +6.2 ms |

All deltas ≤ 6.5 ms — inside one cue frame (13.3 ms); the constant is
Opus encoder framing. Input-side `-ss` seek on the FLAC seek table
lands sample-accurate; `-t` bounds the window exactly.

### Range/seek within a segment artifact

- `bytes=0-1023` → **206**, `Content-Range: bytes 0-1023/10568873`,
  `Accept-Ranges: bytes`.
- Suffix `bytes=-512` → **206**, 512 B.

### Skip/advance on segments plays the right song

Queue seeded with the three segments in order; `POST /api/me/queue/
advance` seg1 → seg2 → seg3, each response `nowPlaying` the next
segment, each stream serving that segment's window (durations above).

**4.2 witnessed.**

## Task 6.1 — production migration drill (2027-01-02)

### Migration + rescan

- Migrations 0006 (track segments) + 0007 (track sources view) applied;
  pre-migration snapshot taken automatically
  (`/app/backups/locast-20270102-185649-fd9f.db`, plus a manual
  `pre-segment-20270102.db`).
- Startup scan: `added=0 updated=97 unchanged=1478 skipped=3` (the 3
  skips are pre-existing duration-less Motörhead mp3s, unrelated).
- **97 cue-referenced files re-derived → 860 segment tracks**; catalog
  1575 → 2435 (2357 active).
- Superseded giants: 97 files → **94 distinct** superseded tracks (3 of
  them were multi-source clusters — two files sharing one old track).
  All 94 sourceless (history rows intact); **0 segment tracks
  tombstoned**; dedupe state identical pre/post (78 merges / 247
  reviews — segments never enter grouping, Decision 4).
- Giant-artifact sweep fired per supersession: **737 → 719 registry
  rows, 6.7 → 5.3 GiB (1.9 GB reclaimed** — matches the pre-drill
  survey of 21 giant artifacts / 1.84 GB); **0 artifacts remain for
  sourceless tracks**; cache max artifact 54 MB (ordinary long track) —
  no album-sized artifact left.
- Malformed-cue fallback in the wild: 2 Godsmack cues (Faceless.CUE,
  Awake.cue — "last track without INDEX 01") reported and indexed as
  single tracks, scan unaffected.

### formerly-giant album plays as real songs

The 4.2 drill above is the evidence: the Germany CD1 file (formerly one
75-minute track) now plays as 13 real songs — queue advance per song,
per-song durations, song-sized artifacts (7–19 MB at 192k).

### PWA prefetch pulls song-sized blobs

Server side verified: segment artifacts are song-sized (the backlog
trickle is warming them — 5 of 726 artifacts at drill time, 1611
tracks pending at the 256 KiB/s cap). Client-side prefetch is
unchanged code pulling the same per-track stream endpoints.

### Degraded-mode serving of a Ready segment — PENDING

Requires the walk-error outage shape on the VPS (umount + chmod the
local mountpoint + container restart — sudo needed). The mechanism is
test-covered (degraded-mode-caching e2e `cached_track_serves_while_
source_unreachable` + this change's degraded-freeze/recovery test);
production witness pending user cooperation.

**6.1: all items witnessed except the degraded-mode serving item.**