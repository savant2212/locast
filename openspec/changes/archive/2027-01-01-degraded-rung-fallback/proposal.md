# Proposal

## Why

During a library outage the cache lane fails to serve the real client: the PWA adaptively selects its quality rung from measured throughput and climbs to 256 kbps on fast links (`ts/quality.ts`), while the warm set only ever warms the default rung (192) — and strict rung semantics refuse substitution, so every degraded queue pick 503s even though a Ready artifact exists at 192 (task-5.2 drill evidence: 8/8 post-flip picks cached at 192, all 503'd at serve time). The archived degraded-mode-caching Decision 1 assumed "the normal client requests the default rung (192)"; the adaptive ladder breaks that assumption, and the outage contract ("cached playback continues") is violated for the actual client.

## What Changes

- **Spec (audio-delivery)**: modify the outage cache-serving requirement — when the chosen source is unreachable and no artifact exists for the requested rung, the system serves a Ready artifact at a **lower** rung (ladder scanned descending, first Ready wins) and **logs** the substitution (never silent); substituting **upward** stays forbidden, preserving the scarcity-stutter rationale (a client that measured scarcity must never receive a higher rung).
- **Serve path** (`src/stream.rs`): on cache-claim miss plus reachability failure, scan the configured ladder for rungs below the requested one; on a Ready artifact, serve it through the shared range-semantics path instead of the retryable 503.
- **Tests**: degraded fallback hit (256 requested, 192 cached → served, no source access); no upward substitution (64 requested, only 192 cached → retryable 503); reachable source unchanged (miss transcodes on demand at the requested rung — no fallback); range requests work on a fallback-served artifact.
- No client change (the adaptive ladder is a feature); no planning-side change (the playable-now set keeps guaranteeing default-rung artifacts — with the fallback those picks become playable for any client at or above the default rung).
- Cross-change: unblocks the docker-deployment task 5.2 cache-serve clause (drill re-verification is recorded in that change's verification notes).

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

- `audio-delivery`: the "Serving continues from cache during library outage" requirement gains a logged lower-rung fallback during an outage; the "Requested rung is not substituted" scenario is refined to the no-fallback-available case (only higher rungs cached).

## Impact

- Code: `src/stream.rs` serve path (fallback scan between the reachability failure and the 503); `cargo test` suite.
- Specs: `audio-delivery` (delta in this change). Refines the assumption behind the archived degraded-mode-caching Decision 1; the refinement and its drill evidence are recorded in this change's design.
- Out of scope (recorded elsewhere): the false-Ok guard for cache-served scans (same drill, separate finding — tracked in docker-deployment); warming rungs beyond the default; per-user rung affinity.