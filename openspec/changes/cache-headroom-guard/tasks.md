# Tasks — cache-headroom-guard

## 1. Config & probe

- [x] 1.1 Declare `libc = "0.2"`; add `[transcode] disk_reserve_mb` to `CacheConfig`/`TranscodeConfig` (default 2048, `deny_unknown_fields` respected); free-space probe via `statvfs(cache_dir)` wrapped in an injectable closure (probe failure = skip guard this round, logged). Gate: `cargo test` green; unit test drives the probe with injected values.

## 2. Eviction guard

- [x] 2.1 `enforce_pressure`: evaluate the disk guard independent of the degraded freeze — when free < reserve, evict via the existing ranked (or LRU fallback) victim ordering until projected free ≥ reserve; best-effort under pins, retried on next check. Byte-watermark path and its freeze semantics unchanged; startup adoption cleanup honors the guard too. Gate: unit tests with fake free-space values — guard fires below cap, guard fires while degraded, pins bound the guard, guard idle when free ≥ reserve; existing ranked/watermark tests unmodified.

## 3. Docs & example config

- [x] 3.1 `locast.server.example.toml`: headroom comment on `cache_max_mb` (cap + reserve + DB/backup headroom ≤ disk) and a `disk_reserve_mb` line. Gate: example config parses under the server's config validation.

## 4. Production ops

- [ ] 4.1 Deploy; resize production `cache_max_mb` (≤ ~12 GB on the 50G/~24G-free disk) and set `disk_reserve_mb` explicitly; verify guard idle at current usage (6.5 GB) and record `df -h` before/after. Gate: production config diff + observation noted in verification-notes.md; analyze/tests green.

## Workflow follow-up

- Record drill evidence in the change's verification-notes.md as tasks complete.
- Archive via openspec (sync the `library-cache` delta into the main spec) once 4.1 is witnessed.