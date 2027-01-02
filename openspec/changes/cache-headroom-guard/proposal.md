# Proposal

## Why

Cache eviction is byte-cap-only: it never looks at how much disk is actually free. The example deployment config ships `cache_max_mb = 20480` (20 GB), which production copied verbatim — but the server-local disk has ~24 GB free TOTAL, also shared with the SQLite database (WAL growth), backups, the imports spool, and transcode temp files. A warm set legitimately growing toward the cap could fill the disk before cap-eviction ever fires, taking the database and the whole server down with it. Today's usage (6.5 GB of a 20 GB cap) is comfortable, so this is latent — but the failure mode is a full-disk outage, the worst kind.

## What Changes

- A disk-free-space floor ("reserve") joins the pressure-eviction path: when the cache directory's filesystem free space drops below the configured reserve, eviction runs (ranked, with the existing LRU fallback) until projected free space is back above the reserve — best-effort against pinned/refcounted victims, retried on the next check.
- The reserve guard is not subject to the degraded-root freeze: a full disk kills SQLite and everything, which is worse than losing life-raft coverage. The byte-watermark ranked eviction keeps its freeze semantics unchanged.
- New config knob `[transcode] disk_reserve_mb` (default 2048); the example config's oversized `cache_max_mb` recommendation gets a headroom comment; production config resized as an ops task.
- The free-space probe is injectable so eviction behavior is unit-testable without a nearly-full disk.

## Capabilities

### New Capabilities

(none — this extends an existing capability)

### Modified Capabilities

- `library-cache`: cache growth must respect a disk free-space floor on the cache filesystem, independent of the byte cap.

## Impact

- **Code**: `src/stream.rs` (guard inside `enforce_pressure`, statvfs probe), `src/config.rs` (`disk_reserve_mb`), one small new dependency (`libc` for `statvfs`; transitive today, declared directly).
- **Config**: `locast.server.example.toml` comment + production `cache_max_mb` resize (ops).
- **Clients**: none. **Storage**: none new — the guard only reclaims earlier.
- **Independent** of the companion change `cue-segment-tracks` (either ships first); both touch `src/stream.rs` in different functions.