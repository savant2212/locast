# Design

## Context

See proposal.md — Why. Current state that shapes the approach (from the task-5.2 drill, docker-deployment verification notes):

- The serve path (`src/stream.rs` `serve`) is cache-first on the key `(track, rung, source_version)`; a cached artifact at a *different* rung never substitutes (archived degraded-mode-caching Decision 1). On a miss, a bounded reachability stat (5 s) decides: failure → degraded marking + retryable 503; success → on-demand transcode at the requested rung.
- The PWA ladder (`ts/quality.ts`) is adaptive: `[64, 128, 192, 256]`, default 192, highest rung fitting 80% of measured throughput; 256 is the archive-parity rung. On a fast link the client requests 256 — evidenced by 256-kbps artifacts appearing on-demand right after playback sessions, while the warm set only ever warms 192.
- Drill evidence: 8/8 post-flip degraded picks were cached at 192 (warmed before the cut) and all 503'd at serve time on 256 requests; the three original-queue picks that served without 503 all had 256 artifacts.
- Same-drill adjacent finding (out of scope here, tracked in docker-deployment): a cache-served scan flipped the root to `Ok` while the mount was dead (false recovery, mass `unavailable` marking). This finding motivates Decision 1 below.

## Goals / Non-Goals

**Goals:**

- During an outage, degraded queue picks actually play for adaptive clients (requested rung ≥ default rung) from the cached artifact.
- Preserve the scarcity contract exactly: never substitute upward.
- Normal operation bit-identical: the fallback triggers only where a 503 was about to be returned.

**Non-Goals:**

- Warming rungs beyond the default; per-user rung affinity; client-visible downgrade signaling (response header / UI note); the false-Ok guard for cache-served scans (docker-deployment follow-up); planning-side rung awareness.

## Decisions

1. **Trigger: source unreachability at serve time (the reachability-stat failure itself), not the root health flag.** The miss path already computes reachability; the fallback slots in exactly where the retryable 503 was about to be returned — no change to hit paths, no new mount I/O. Alternative considered: check root health before the cache claim — rejected: the health flag is a state-machine signal that can diverge from reality (the false-Ok finding from the same drill), and the direct stat failure is the authoritative per-track evidence. Property: the fallback works even while the root falsely reports `Ok`, because it keys off the stat failure, not the flag.
2. **Rung order: scan the configured ladder below the requested rung, descending; first Ready artifact wins (highest lower rung).** Rationale: playability beats fidelity during an outage, while the upward ban keeps the archived stutter rationale (a client that measured scarcity must never receive a higher rung). A scarcity client at 128 gets a 64 artifact instead of a 503. In practice the warm set guarantees only the default rung, so the common case is 256→192. Alternative considered: default-rung-only — simpler, but strands scarcity clients whenever a lower cached artifact exists; the ladder scan costs registry lookups only on the outage-miss path.
3. **Observability: the substitution is logged (requested rung, served rung, track) — no client-visible marker in MVP.** "Never silent" is satisfied by the log; a response header (e.g. `X-Locast-Served-Rung`) for a player-side "lower quality during outage" note is future work. Alternative: header now — deferred: no client consumer yet, wire semantics stay unchanged.
4. **The fallback artifact serves through the existing shared serve path** (range semantics identical to a hit); no new response construction. The cache key keeps `source_version`: an artifact for a stale source fingerprint never substitutes (consistent with the streaming version-drift decision).
5. **Planning side unchanged.** `playable_now_set` keeps guaranteeing default-rung artifacts (the rung the warm set guarantees); with the fallback, those picks become playable for any client requesting ≥ the default rung. Residual gap (recorded, accepted): a scarcity client (< default rung) can still 503 on a degraded pick whose only artifact is at the default rung — correct under the upward ban; closing it would need per-user rung knowledge in planning.

## Risks / Trade-offs

- A 256-requesting client receives 192 audio during an outage: fidelity drops, stutter risk does not (measured throughput already fit 256 with headroom). Playability beats fidelity during an outage; the log records every substitution for audit.
- The fallback cannot mask rung-mismatch misconfiguration during normal operation: with a reachable source, a rung miss still transcodes on demand at the requested rung (the misrung shows up as on-demand latency, not silent lower quality).
- Scarcity clients remain stranded on degraded picks (Decision 5 residual gap) — accepted, documented.
- Multi-rung artifacts for one track make the outage-miss path do up to `ladder_length` registry lookups before the 503 — bounded, outage-only, registry-local (no mount I/O).