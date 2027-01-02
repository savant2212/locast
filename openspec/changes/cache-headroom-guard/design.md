# Design — cache-headroom-guard

## Context

See proposal.md — Why. Current state that shapes the design:

- Pressure eviction (`StreamCache::enforce_pressure`, change degraded-mode-caching task 4.2) triggers on **job completion** (stream.rs fill/transcode finish) and at constructor adoption; ranked by retention score with LRU fallback, per-track granularity, hard pins (queue membership, live refcount, in-flight), freeze while any root is Degraded.
- Threshold is purely `max_bytes * watermark_pct` — no filesystem knowledge. No disk-space code or dependency exists anywhere (`libc`/`nix` absent; `libc` is transitive today via sqlx/etc.).
- Production: `cache_max_mb = 20480` copied from the example config; disk 50G total / ~24G free, shared with DB (+WAL), backups, spool, temp files. Usage today 6.5 GB.

## Goals / Non-Goals

**Goals**

- Eviction that can never let the cache filesystem go below a configured free-space floor, regardless of the byte cap.
- Zero behavior change for deployments whose cap already fits their disk (guard idle).
- Unit-testable without a nearly-full disk.

**Non-Goals**

- Not a disk-usage forecaster or quota system; no per-track size accounting changes.
- No change to ranked/LRU ordering, pin semantics, or the degraded freeze for byte-watermark eviction.
- No periodic timer: growth only happens through transcodes/fills, and every completion already triggers a check — on-completion checking is sufficient.
- Production config resize is an ops task, tracked in tasks.md, not code.

## Decisions

### 1. Reserve floor as a second trigger inside `enforce_pressure`, not a smarter cap

Two candidate shapes: (a) compute an effective cap from filesystem stats (`min(configured, fs_total − reserve − non_cache_usage)`) and feed it to the existing threshold math; (b) keep the byte threshold untouched and add a guard: at each check, probe free space; if `free < reserve`, evict (same ranked/LRU victim ordering) until projected free ≥ reserve, i.e. until cache bytes have dropped by at least `reserve − free`. Chose (b): it never mutates the existing threshold semantics (all ranked-eviction tests stay valid), the guard is additive and independently testable, and "projected free" needs no knowledge of what else lives on the disk (DB growth between checks just retriggers). Alternative (a) rejected: it would need to estimate non-cache usage (impossible reliably) and would silently shrink the cap, changing existing test expectations.

### 2. `libc::statvfs` via a small declared dependency, behind an injectable probe

`std` has no free-space API. `df` output parsing is fragile across images; the `libc` crate is already in the tree transitively (sqlx, tokio stacks) and `statvfs` works on both Linux (production container) and macOS (dev). Declare `libc = "0.2"` directly; wrap in a `fn() -> io::Result<u64>` free-bytes closure stored on the cache struct so tests inject fake free-space values (and probe failure = skip the guard this round — fail-open, because a failing probe must not wedge eviction entirely; byte-watermark eviction still applies).

### 3. Guard fires even while roots are degraded (documented override)

The degraded freeze protects the life raft from byte-watermark eviction. The disk guard must not honor it: a full disk makes SQLite unwritable and kills every surface, degraded-mode included. The freeze check stays exactly where it is for the watermark path; the guard is evaluated before/regardless of that early return. Trade-off accepted: during an outage with a full disk, some cached coverage may be evicted — but the alternative is a dead server.

### 4. Default `disk_reserve_mb = 2048`, best-effort against pins

2 GB covers WAL growth + a backup + spool burst on the known deployment shape; configurable per site. Eviction is best-effort like the existing path: if pins block reaching the projection, evict what's unpinned and retry on the next completion (the spec scenario states this; no request ever fails because of the guard). The startup adoption cleanup also honors the guard.

### 5. Example-config fix rides along

`locast.server.example.toml` ships the 20 GB value verbatim and that is where production got it — comment it with the headroom rule (cap + reserve + DB/backup headroom ≤ disk) and keep the numeric default in code (`default_cache_max_mb = 10_240`) untouched so existing deployments don't shift silently.

## Risks / Trade-offs

- **Guard thrash near the floor**: evict-to-projection then regrow next fill → churn. Mitigation: the projection target is `reserve − free` at check time and fill is rate-capped; acceptable for a guard whose job is preventing a full disk. (Watermark hysteresis stays on the byte path only.)
- **Probe failure fail-open**: a broken statvfs silently disables the guard until it recovers; logged, and the byte cap still applies. Chosen over fail-closed (which would block all eviction on a probe hiccup).
- **New direct dependency**: `libc` declared directly — small, ubiquitous, no build-weight change (already compiled transitively).

## Migration Plan

1. Code + config knob land; default reserve 2048 MB, guard idle on any disk with real headroom.
2. Ops task: resize production `cache_max_mb` (≤ ~12 GB on the 50G/24G-free disk) and set `disk_reserve_mb` explicitly; record `df -h` before/after.
3. No data migration, no client change.

## Open Questions

None — guard shape, freeze override, and default chosen per the discussion (cap-vs-disk sizing named as a real risk independent of cue handling).