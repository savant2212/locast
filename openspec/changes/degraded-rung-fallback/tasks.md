# Tasks

## 1. Serve-path fallback implementation

- [x] 1.1 Implement the outage rung fallback in `src/stream.rs` `serve`: on cache-claim miss for the requested rung **and** reachability failure (before the retryable 503), scan the configured quality ladder below the requested rung in descending order; build each key with the same `source_version`; on the first Ready artifact, serve it through the existing shared serve path and log the substitution (track, requested rung, served rung). Tests: (a) 256 requested + 192 artifact cached + source unreachable → 200 from the artifact, no source access/transcode, substitution logged; (b) 64 requested + only-192 artifact + unreachable → retryable 503 (no upward substitution); (c) source reachable + 256 miss → on-demand transcode at 256, fallback not triggered even though lower-rung artifacts exist; (d) range request on a fallback-served artifact → 206 with correct byte range. (Evidence: verification-notes — tests (a)+(d) in `outage_fallback_serves_lower_cached_rung`, (b) as `outage_fallback_never_substitutes_upward` at 128 plus the preserved 64-case `outage_strict_rung_no_substitution`, (c) in `fallback_not_triggered_when_source_reachable`; the substitution log line is verified live in task 2.2 — the suite has no tracing-capture harness.)
- [x] 1.2 Quality gate: `cargo test` green; bin warnings at the recorded baseline. Record suite output in the change's verification notes. (228 passed / 0 failed — 225 baseline + 3 new; bin warnings at the 6-baseline; recorded in verification-notes.)

## 2. Deployment and drill re-verification

- [ ] 2.1 Push (only on explicit user authorization) → CI image → redeploy on the VPS with the recorded container spec; verify healthz/readyz and a clean startup scan (tunnel up).
- [ ] 2.2 Outage drill re-run (cache-serve clause): cut the tunnel → Degraded flip fires → skip to degraded picks (cached at the default rung) → the adaptive client (256 requests) plays them from cache at 192 during the outage — no 503, substitution visible in logs. Record evidence in this change's verification notes and in docker-deployment's verification notes (task 5.2 cache-serve clause).
- [ ] 2.3 Recovery leg: restore the tunnel → root returns to Ok without content change (6.8 forced rescan) → queue refills → normal 256 playback resumes (on-demand transcode, fallback not triggered). Record evidence.

## 3. Closeout

- [ ] 3.1 With 5.2's cache-serve clause evidenced: sync the `audio-delivery` delta into the main spec and archive this change (openspec-archive-change flow), then close docker-deployment task 5.2 with the full four-round + micro-drill evidence set.