# Review 1 — Ambiguous / underspecified items for implementation

Review of `personal-music-radio` change artifacts (`proposal.md`, `design.md` Decisions 1–13, `tasks.md`, all 7 spec deltas). Overall the change is coherent and `openspec validate --strict` passes, but implementation would stall on a handful of unspecified contracts. Items are numbered for discussion/answers.

## A. Would block or significantly shape implementation

1. **No API contract anywhere.** Only two endpoints are named (`GET /api/stream/{trackId}`, `POST /api/me/imports/listenbrainz`). Missing: feedback events (shape, how listened position is reported), queue fetch/advance, WebAuthn ceremony endpoints, enrollment-token redemption, import status, admin endpoints. `proposal.md` even says "Server APIs (to be designed)". → Decide: specify a minimal API section in `design.md`, or explicitly delegate to implementation?
2. **Queue depth `N` is never given.** "Materialized (N upcoming)" and "refilled" appear repeatedly; only prefetch (=5) is numeric. Is N ≥ 5? Exact value or config default?
3. **Transcode + Range/seek strategy undecided** (Decision 4: "chosen at implementation"). This drives cache keys, prefetch-as-file, concurrent-transcode cost. Options: temp-file transcode, CBR fixed-bitrate seekable encode, precomputed-duration chunking. This is the single riskiest technical choice.
4. **Client audio storage: "Cache Storage (or IndexedDB blobs)"** — must pick one; they behave differently for eviction, pinning metadata, and SW interaction.
5. **Sequencer sampling mechanics underspecified** (Decision 6):
   - Discovery slot: is `E=0.20` a per-pick Bernoulli draw, or a quota/counter? "Never 0" + "max 2 consecutive" needs a precise algorithm to be testable deterministically.
   - Weighted-random over top ~30: weight function undefined (scores can be ≤0; softmax? linear? clamped?).
   - `exploration_noise(0..0.5)`: distribution and per-pick reseeding undefined.
6. **Discovery × genre-stage interaction.** Does a discovery pick still run Stage-1 genre-bucket selection first, then draw novelty within that genre? What if the chosen genre has no unexplored artists (fallback order)?
7. **`pick_reason` enum mixes dimensions.** `familiar | discovery | new-addition | floor | context-shift` — a single pick can be discovery *and* floor-driven *and* during a context shift. Single-valued with precedence rule, or multi-valued?
8. **Skip-streak definition gaps.** What breaks a streak besides completed play/like — a late (neutral) skip? An offline-synced skip (event time vs sync time ordering)? Are "consecutive" adjacent *picks* or adjacent *skips* ignoring intervening completions? Also "retroactively neutral" needs a concrete selection-time rule (scan last K events, zero out streak-skipped ones?).
9. **MB fuzzy-matching acceptance criteria undefined.** Task 8.3 says ws/2 fallback for "normalized (artist, title, duration) search" — no query construction, score threshold, candidate count, or skip rule. For a library without Picard tags this could be the bulk of enrichment work.
10. **Import job sync vs async undefined.** Sample export is small (416 KB), but real exports can be 100k+ listens. Task 1.4 has "import job state" but there's no status endpoint or progress contract; 9.3 says PWA shows progress — implies async. Decide.
11. **Multi-device behavior unspecified.** Server-owned per-user queue + two devices: same queue, conflicting skips/likes, session count, offline cache divergence. Nothing in `user-auth` or `offline-playback` covers it. Even a "MVP: last-session-wins / shared queue, no sync" statement would unblock.

## B. Should be pinned during the relevant task (medium)

12. **Stale internal numbers:** "last 50 picks", "last 3 picks" cooldown, "last 8" — picks vs *plays* vs *queued entries*? With a materialized queue + stable head, cooldowns computed over queued picks can conflict with head-stability on tail recompute. Define the window basis.
13. **Affinity "≥3 positive signals" gate:** what counts (like? completion? both?), and does the affinity sum include negative signals or only positives? Sign semantics of `Σ(signal of tracks having f)` unclear.
14. **Recent-repeat window "~10 tracks / 3 days":** whichever binds first? Hard exclusion or score decay? Do offline-reported plays count?
15. **Artist share cap basis:** "10% of last 50 picks" = 5 tracks/artist — counted over played or queued picks? And multi-artist tracks (featurings, classical): which artist counts for caps/cooldowns/inclination?
16. **Genre source precedence:** file tags vs MB-enriched genres — which wins when both exist? Is a track with no file tags but MB genres still "unknown" for floor purposes?
17. **`added_at` per source vs per logical track:** a re-encoded copy added later would make an old track count as a "new addition" for discovery. Clarify.
18. **Discovery retry semantics:** a skipped unexplored artist gains feedback history → no longer "unexplored". Does the artist leave the novelty bucket after one skip, or is there a retry window?
19. **Adaptive-E intermediate cases:** only "all 5 early-skipped" and "liked/completed" are defined; mixed outcomes have no rule, and no hysteresis/debounce spec.
20. **Context-shift mechanics:** "~5 picks" — counted per pick or per refill? Applied to queue tail only? "Dominant artist/genre cluster" weighting for the union fallback unspecified.
21. **Enrollment tokens:** lifetime default, entropy, delivery mechanism (link printed by CLI?), account binding.
22. **Session semantics:** cookie lifetime/sliding expiry, immediate revocation on disable vs next login (spec only says "cannot establish a *new* session"), concurrent sessions per user.
23. **Import limit defaults:** size/entry/uncompressed/line-length are "configurable" with no defaults; also rate-limit values for the upload endpoint.
24. **Dedup normalization rules:** case/diacritics/punctuation/"(Acoustic)"-style suffixes; which duration is compared (file vs tag); preferred-source ordering ("highest quality/available" → concrete rule, e.g. lossless-first?).
25. **Admin merge semantics:** what happens to feedback/history/sources of the merged-away track ID (remap vs orphan)?
26. **Fingerprint definition** for file identity (full content hash? head+size?) and when it's computed (cost on NAS).
27. **Cache Storage/IndexedDB mirror scope:** which fields exactly (queue order? cached metadata? pending feedback?) — needed for offline selection to reproduce "liked / not-recently-played".
28. **Deferred feedback ordering:** events recorded offline get synced later — server orders by client timestamp or receipt time? Dedupe by event ID?

## C. Minor / polish

29. **No git repo or CI exists** yet, but task 7.1 says "CI/local test run" and 7.3 says "PR description". Add a `git init`/CI setup task or soften the wording.
30. **Config format/location** unspecified (env vs TOML, file path).
31. **Concurrency/limits values** unspecified: max concurrent transcodes, transcode cache dir/size/eviction (interaction with in-flight streams).
32. **Direct-serve vs transcode decision rule** (browser codec/container support matrix) undefined.
33. **Negative caching for MB lookups:** MBID not found in LB/MB — cache the miss to avoid re-requesting (observed empty responses during exploration).
34. **LB export with `recording_msid` only (no `mbid_mapping`)** — 327/2,627 in the sample. These can't use the MBID enrichment queue; LB has a messybrainz mapping API (`/1/metadata/listens/list`) not mentioned. Decide: fuzzy-match only, or add msid mapping lookup?
35. **`listened_at` is a float epoch** — dedupe key `(listened_at, recording_msid)` needs float rounding/precision rule.
36. **Queue management UX:** can a user view/remove/reorder upcoming queue entries? Nothing specifies; PWA "queue status" implies at least read.
37. **License attribution:** CC BY-NC-SA tags — no surface (CLI/web) specified for attribution if derived data is ever shared; at minimum document it.
38. **Retention/pruning:** events table and `mb_metadata` grow unbounded; no retention policy (also affects "rediscovered >60d" which needs old history).
39. **Scale targets absent** (tracks, users, latency, transcode throughput) — informs indexing/query design even for MVP.

## D. Internal inconsistencies spotted

40. `design.md` Open Questions lists three items; `tasks.md` follow-up mirrors them — consistent — but **Decision 6's "recompute only the tail" vs cooldown/cap windows over "picks"** (item 12) is an unresolved tension inside Decision 6 itself.
41. `proposal.md` says "Admin user-management surface remains an open design choice" — but Decision 10 **already decided** it (CLI + minimal admin web view). Stale sentence.
42. `offline-playback` spec hardcodes "next 5 tracks" and "250 MB" in a scenario while calling them configurable — fine, but queue `N` (item 2) is missing from the same area.

## Already-tracked Open Questions (for completeness)

Directory-watch mechanism; cache key across qualities ("best available" dedupe); future iOS AAC ladder — all still open in `design.md`.

---

**Suggested resolution order:** resolve A1–A11 first (they change specs/tasks, not just code); B/C items can be recorded as "tunable defaults confirmed during implementation" or folded into `design.md` as config defaults.