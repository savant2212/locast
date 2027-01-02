# Verification notes — cache-headroom-guard

## Code side (tasks 1.1–3.1, commit e3e4f2e)

- `libc::statvfs` free-space probe behind an injectable closure
  (`with_free_space_probe`), fail-open on probe error;
  `enforce_pressure` = `enforce_disk_guard` + `enforce_watermark`
  composition over the shared `evict_ranked` machinery. The guard fires
  even while roots are Degraded (a full disk kills SQLite — outranks
  the life-raft). `disk_reserve_mb` default 2048 in `[transcode]`.
- 7 guard tests (fire/hold/disable/composition/ranking), suite green.
- Example config carries the headroom rule + a 20 GB recommendation
  with the small-disk caveat.

## Task 4.1 — production deploy + observation (2027-01-02)

### Deploy incident (context for the deploy record)

The first deploy attempt of the day (CI run 53340693334) published a
**435 KB `fn main() {}` stub** as `:latest`: the dependency layer re-ran
(Cargo.toml gained `libc`), so the dummy-build artifacts were newer than
the checked-out sources and cargo considered the stub fresh. The
Dockerfile's `cargo clean -p locast` turned out to delete nothing in
this toolchain ("Removed 0 files", binary kept) — previous source-only
builds had recompiled purely by mtime accident. Fixed in e4b8bc5:
explicit stub fingerprint/binary removal + a post-strip size tripwire
(<1 MB fails the build). The VPS ran the last good image
(tagged `rollback-c6e1e1a`) in the meantime; the fixed image
(run 53342292625, `Compiling locast` 56s + tripwire passed) deployed
clean — 18.7 MB binary, healthz/readyz green.

### Config diff (recorded; backup at /opt/locast/locast.toml.bak-headroom)

```diff
 [transcode]
 cache_dir = "/app/cache"
-cache_max_mb = 20480
+cache_max_mb = 12288
+# Disk free-space floor (change: cache-headroom-guard): pressure eviction
+# also runs below this reserve regardless of the byte cap.
+disk_reserve_mb = 2048
```

Sizing: 50G disk, 25G free at deploy time; 12 GiB cap + 2 GiB reserve +
DB/backup/spool growth fits with headroom to spare (the example-config
small-disk rule).

### df -h before/after

- Before deploy: `/dev/vda1 50G 25G 23G 52% /` (cache 6.7 GiB / 733 files).
- After deploy + supersession sweep + restart: `/dev/vda1 50G 23G 25G 48% /`
  (the cue-segment-tracks sweep reclaimed 1.9 GB of giant artifacts).

### Guard observation

- Post-restart status: **5.0 GiB of 12.0 GiB budget** (726 artifacts) —
  the new cap is live.
- No eviction activity in container logs at this usage level; the guard
  is idle exactly as expected (usage « cap, free 25G » 2G reserve).
- The guard's fire path stays unit-tested (7 tests); production sees it
  only under genuine pressure.

Gate status: config diff + observation recorded; analyze/tests green
(267/267 at deploy time). **4.1 witnessed.**