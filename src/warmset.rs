//! Warm-set fill service (change: degraded-mode-caching, design Decision 4).
//!
//! Fill is a throttled, event-driven background queue that grows the
//! host-local warm set:
//!
//! ```text
//!   scan discovers new/changed file ──┐
//!   (optional) startup backlog ───────┼──> fill queue ──> worker(s):
//!   queue-head pre-warm (task 3.2,    ─┘                  concurrency = fill_concurrency,
//!   the fast lane) bypasses this queue                    rate-capped, resumable
//!                                                         v
//!                                       artifact + registry row (fill lane)
//!   streaming transcodes: separate lane — fill NEVER delays a playback request
//! ```
//!
//! - **Event-driven, not batch:** the indexer reports exactly what is new
//!   (`ScanReport::discovered`); warming follows library change at trickle
//!   pace — no whole-library burst.
//! - **Separate lane:** fill jobs run on the cache's dedicated fill
//!   semaphore ([`crate::stream::StreamCache::fill_warm`]); playback
//!   transcodes never queue behind fill.
//! - **Resumable backlog:** the queue itself is in-memory, but the backlog
//!   is re-derived after every restart from registry + catalog state
//!   (active tracks minus tracks already warm at the default rung), so a
//!   restart resumes the remaining trickle instead of restarting it.
//! - **Rate cap:** job starts are paced against a shared gate at
//!   `fill_rate_limit` source bytes/second (0 = uncapped), protecting the
//!   link serving the library mount.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use tokio::sync::Notify;

/// Worker yield between freeze attempts (task 5.2): a fully-degraded
/// queue re-queues every track, and this bounds the spin to one cycle
/// per track per second. Recovery drains at normal pace — the yield
/// only applies while a source root is Degraded.
const FREEZE_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Fill policy, mapped from the `[cache]` config section (Decision 8) plus
/// the configured default quality rung.
#[derive(Debug, Clone)]
pub struct FillConfig {
    /// Master switch: warm-set maintenance off ⇒ enqueues are no-ops.
    pub warm_enabled: bool,
    /// Trickle the not-yet-warm catalog on startup.
    pub backlog_enabled: bool,
    /// Fill workers; each handles one track at a time (the cap).
    pub fill_concurrency: usize,
    /// Source bytes per second summed across workers; 0 disables pacing.
    pub fill_rate_limit: u64,
    /// The quality rung the warm set holds (client default).
    pub default_rung: u32,
}

/// Counters for in-process fill observability. Consumed by tests
/// (tasks 3.1, 5.2); the operator-facing status surface (`locast
/// status`, task 6.2) reads **persisted** registry state instead —
/// the CLI is a separate process and cannot see these (Decision 9
/// boundary), with per-event journal logging covering live progress.
#[derive(Debug, Clone, Copy, Default)]
#[allow(dead_code)]
pub struct FillStats {
    pub enqueued: u64,
    pub started: u64,
    pub completed: u64,
    pub failed: u64,
    pub skipped: u64,
    /// Freeze-yields on degraded roots (task 5.2): attempts that
    /// re-queued instead of processing.
    pub frozen: u64,
    pub in_flight: usize,
    pub max_in_flight: usize,
    pub queue_len: usize,
}

pub struct FillService {
    pool: SqlitePool,
    cache: Arc<crate::stream::StreamCache>,
    cfg: FillConfig,
    local_roots: Vec<String>,
    queue: Mutex<VecDeque<String>>,
    /// Enqueued-but-not-yet-processed track ids: the dedupe set. A track
    /// re-discovered while already queued is folded into the existing
    /// entry; while being processed it queues again (the change may have
    /// landed mid-job).
    pending: Mutex<HashSet<String>>,
    notify: Notify,
    /// Shared pacing gate: the earliest allowed start of the next fill job.
    pacing: Mutex<Instant>,
    enqueued: AtomicU64,
    started: AtomicU64,
    completed: AtomicU64,
    failed: AtomicU64,
    skipped: AtomicU64,
    frozen: AtomicU64,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl FillService {
    pub fn new(
        pool: SqlitePool,
        cache: Arc<crate::stream::StreamCache>,
        cfg: FillConfig,
        local_roots: Vec<String>,
    ) -> Self {
        Self {
            pool,
            cache,
            cfg,
            local_roots,
            queue: Mutex::new(VecDeque::new()),
            pending: Mutex::new(HashSet::new()),
            notify: Notify::new(),
            pacing: Mutex::new(Instant::now()),
            enqueued: AtomicU64::new(0),
            started: AtomicU64::new(0),
            completed: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            frozen: AtomicU64::new(0),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
        }
    }

    /// Spawn the worker pool (`fill_concurrency` tasks). Workers live for
    /// the process lifetime; each pops one track at a time, so the pool
    /// size **is** the concurrency cap.
    pub fn spawn(self: &Arc<Self>) {
        let n = self.cfg.fill_concurrency.max(1);
        for _ in 0..n {
            let this = Arc::clone(self);
            tokio::spawn(async move { this.worker().await });
        }
    }

    /// Indexer hook (Decision 4 trigger 1): new/changed discoveries
    /// enqueue for fill. Cheap and non-blocking; deduped against the
    /// pending set. No-op when warming is disabled.
    pub fn enqueue_discovered(&self, track_ids: &[String]) {
        if !self.cfg.warm_enabled {
            return;
        }
        let mut queue = self.queue.lock().unwrap();
        let mut pending = self.pending.lock().unwrap();
        for id in track_ids {
            if pending.insert(id.clone()) {
                queue.push_back(id.clone());
                self.enqueued.fetch_add(1, Ordering::Relaxed);
            }
        }
        drop(pending);
        drop(queue);
        self.notify.notify_one();
    }

    /// Startup backlog (Decision 4 trigger 3): enqueue every active track
    /// with an available source that is **not** already warm at the default
    /// rung (registry state), newest additions first. Resumable by
    /// construction: after a restart the remainder is re-derived from
    /// registry + catalog. Returns the number enqueued.
    pub async fn enqueue_backlog(&self) -> usize {
        if !self.cfg.warm_enabled || !self.cfg.backlog_enabled {
            return 0;
        }
        let catalog: Vec<(String,)> = match sqlx::query_as(
            "SELECT t.id FROM logical_tracks t \
             WHERE t.merged_into_id IS NULL \
               AND EXISTS (SELECT 1 FROM track_sources s \
                           WHERE s.track_id = t.id AND s.unavailable_at IS NULL) \
             ORDER BY t.created_at DESC",
        )
        .fetch_all(&self.pool)
        .await
        {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "fill backlog: catalog query failed");
                return 0;
            }
        };
        let warm: HashSet<String> = match crate::warmcache::registry_by_track(
            &self.pool,
            self.cfg.default_rung as i64,
        )
        .await
        {
            Ok(m) => m.into_keys().collect(),
            Err(e) => {
                tracing::warn!(error = %e, "fill backlog: registry query failed");
                return 0;
            }
        };
        let remaining: Vec<String> = catalog
            .into_iter()
            .map(|(id,)| id)
            .filter(|id| !warm.contains(id))
            .collect();
        let count = remaining.len();
        self.enqueue_discovered(&remaining);
        if count > 0 {
            tracing::info!(
                enqueued = count,
                warm = warm.len(),
                rung = self.cfg.default_rung,
                "fill backlog enqueued (resumable trickle)"
            );
        }
        count
    }

    /// Worker loop: pop → process → repeat. The `Notify` permit semantics
    /// make check-then-wait race-free (`notify_one` stores a permit).
    async fn worker(self: Arc<Self>) {
        loop {
            let track_id = loop {
                {
                    let mut queue = self.queue.lock().unwrap();
                    if let Some(id) = queue.pop_front() {
                        break id;
                    }
                }
                self.notify.notified().await;
            };
            // Clear the dedupe slot *before* processing: a re-discovery
            // during the job must queue again (the file may have changed
            // mid-transcode; the rerun warms the new version).
            self.pending.lock().unwrap().remove(&track_id);
            if !self.process(&track_id).await {
                // Frozen (task 5.2): the source root is degraded and the
                // track was re-queued. Yield before the next attempt so
                // a fully-degraded queue cannot hot-spin.
                tokio::time::sleep(FREEZE_RETRY_DELAY).await;
            }
        }
    }

    /// One fill attempt: resolve the preferred source from catalog
    /// state, freeze-yield on a degraded root, pace against the rate
    /// cap, run the cache-lane job. Returns `false` only when the track
    /// was **frozen** (re-queued, not consumed — task 5.2).
    async fn process(&self, track_id: &str) -> bool {
        // Catalog resolution only (Decision 3 order); no source access yet.
        let Some(source) = resolve_choice(&self.pool, &self.local_roots, track_id).await else {
            // No playable source per catalog state: nothing to warm.
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return true;
        };
        // Freeze (task 5.2, design Decision 6): the source's root is
        // degraded — fill has nothing to read and must not consume the
        // track. Re-queue (dedupe slot restored) so recovery resumes it
        // in place; the worker yields between attempts.
        if crate::indexer::root_health(std::path::Path::new(&source.info.root_path)).state
            == crate::indexer::RootHealth::Degraded
        {
            self.frozen.fetch_add(1, Ordering::Relaxed);
            let mut queue = self.queue.lock().unwrap();
            let mut pending = self.pending.lock().unwrap();
            queue.push_back(track_id.to_string());
            pending.insert(track_id.to_string());
            return false;
        }
        // Reachability stat via tokio::fs (blocking pool): a slow mount
        // must never park a runtime worker — same contract as the indexer
        // scan path.
        let reachable = tokio::fs::metadata(&source.abs_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false);
        if !reachable {
            // Root healthy but the file unreachable right now: the
            // discovery trigger or the restart backlog re-offers the
            // track; fill never stalls the queue on it.
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        let key =
            crate::stream::StreamCache::key(track_id, self.cfg.default_rung, &source.source_version);

        self.pace(source.info.size_bytes).await;
        let src_bytes = source.info.size_bytes;
        self.started.fetch_add(1, Ordering::Relaxed);
        let n = self.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
        self.max_in_flight.fetch_max(n, Ordering::Relaxed);
        let result = self
            .cache
            .fill_warm(key, source, self.cfg.default_rung)
            .await;
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
        match result {
            crate::stream::FillOutcome::Warmed => {
                self.completed.fetch_add(1, Ordering::Relaxed);
                // Journal-visible fill activity (task 6.2, Decision 9):
                // the status CLI runs in a separate process and reads
                // persisted state, so per-event logging is the operator
                // surface for live fill progress.
                tracing::info!(
                    track_id,
                    bytes = src_bytes,
                    "fill: track warmed"
                );
            }
            crate::stream::FillOutcome::Failed(msg) => {
                self.failed.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(track_id, error = %msg, "fill job failed");
            }
            crate::stream::FillOutcome::AlreadyPresent => {
                // Playback/prefetch warmed this key first: nothing to do.
                self.skipped.fetch_add(1, Ordering::Relaxed);
            }
        }
        true
    }

    /// Rate cap (Decision 4): advance the shared gate by
    /// `est_bytes / fill_rate_limit` and sleep until this job's slot.
    /// Job starts stay spaced even with concurrency > 1.
    async fn pace(&self, est_source_bytes: i64) {
        if self.cfg.fill_rate_limit == 0 {
            return;
        }
        let est = (est_source_bytes.max(0) as u64).max(1);
        let gap = Duration::from_secs_f64(est as f64 / self.cfg.fill_rate_limit as f64);
        let start = {
            let mut next = self.pacing.lock().unwrap();
            let now = Instant::now();
            let slot = if *next > now { *next } else { now };
            *next = slot + gap;
            slot
        };
        let now = Instant::now();
        if start > now {
            tokio::time::sleep(start - now).await;
        }
    }

    /// Counters (status surface, Decision 9; task-3.1 assertions).
    // Staged API: task 6.2 wires the status surface; tests assert here.
    #[allow(dead_code)]
    pub fn stats(&self) -> FillStats {
        FillStats {
            enqueued: self.enqueued.load(Ordering::Relaxed),
            started: self.started.load(Ordering::Relaxed),
            completed: self.completed.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            skipped: self.skipped.load(Ordering::Relaxed),
            frozen: self.frozen.load(Ordering::Relaxed),
            in_flight: self.in_flight.load(Ordering::Relaxed),
            max_in_flight: self.max_in_flight.load(Ordering::Relaxed),
            queue_len: self.queue.lock().unwrap().len(),
        }
    }

    /// Current queue contents: tests assert here (tasks 3.1, 5.2); the
    /// operator-facing surface reads persisted state instead (Decision
    /// 9 boundary — see [`FillStats`]).
    #[allow(dead_code)]
    pub fn queued(&self) -> Vec<String> {
        self.queue.lock().unwrap().iter().cloned().collect()
    }
}

/// Resolve the preferred source for `track_id` from **catalog state
/// alone** — no filesystem access. `None` when the track has no
/// available source. Segment-aware (change: cue-segment-tracks):
/// segment tracks resolve to their shared album file with the cue
/// offsets attached. Reachability is the callers' business: fill checks
/// root health + file presence itself (task 5.2 freeze); the queue-head
/// pre-warm hook checks file presence via [`resolve_source`].
pub async fn resolve_choice(
    pool: &SqlitePool,
    local_roots: &[String],
    track_id: &str,
) -> Option<crate::stream::SourceChoice> {
    crate::stream::resolve_playback_choice(pool, local_roots, track_id).await
}

/// [`resolve_choice`] plus the reachability check: `None` when the file
/// is not on disk right now (root degraded/offline, or the file is
/// gone) — callers re-offer the track later (fill re-queues on
/// discovery/restart; the queue-head hook retries on the next refill).
/// Shared by the queue-head pre-warm (task 3.2) so both resolve
/// sources identically.
pub async fn resolve_source(
    pool: &SqlitePool,
    local_roots: &[String],
    track_id: &str,
) -> Option<crate::stream::SourceChoice> {
    let source = resolve_choice(pool, local_roots, track_id).await?;
    // The reachability stat runs via tokio::fs (blocking pool), bounded by
    // REACHABILITY_STAT_TIMEOUT: a synchronous is_file() here parked runtime
    // workers on a dead mount — this resolution runs on every queue GET (the
    // pre-warm hook), so one player poll during an outage could take the
    // whole server down (task-5.2 drill, round 2). The bound also keeps the
    // blocking pool from accumulating one parked stat per poll (round 3).
    let reachable = match tokio::time::timeout(
        crate::stream::REACHABILITY_STAT_TIMEOUT,
        tokio::fs::metadata(&source.abs_path),
    )
    .await
    {
        Ok(Ok(meta)) => meta.is_file(),
        // Genuinely gone (ENOENT): no marking.
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => false,
        // Timeout/other IO error = mount pathology (task-5.2 drill round
        // 4): feed the degraded signal — prewarm runs on every queue GET,
        // so the first poll after an outage marks the root without
        // waiting for a playback attempt or a walk enumeration error (the
        // attribute cache can keep directory ops succeeding for minutes).
        _ => {
            crate::indexer::mark_root_degraded_now(
                std::path::Path::new(&source.info.root_path),
                "prewarm source unreachable",
            );
            false
        }
    };
    if !reachable {
        return None;
    }
    Some(source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Row;

    struct Fixture {
        dir: std::path::PathBuf,
        root: std::path::PathBuf,
        cache_dir: std::path::PathBuf,
        pool: SqlitePool,
        cache: Arc<crate::stream::StreamCache>,
    }

    async fn fixture(concurrency: usize, rate: u64) -> (Fixture, Arc<FillService>) {
        let dir = std::env::temp_dir().join(format!("locast-warmset-{}", uuid::Uuid::new_v4()));
        let root = dir.join("music");
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(&root).unwrap();
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cache = Arc::new(
            crate::stream::StreamCache::new(&cache_dir, 64 * 1024 * 1024, 2, "opus", "ogg", 600)
                .unwrap()
                .with_fill_lane(concurrency)
                .with_registry(pool.clone()),
        );
        let local_roots = vec![root.to_string_lossy().to_string()];
        let f = Fixture {
            dir: dir.clone(),
            root: root.clone(),
            cache_dir,
            pool: pool.clone(),
            cache: Arc::clone(&cache),
        };
        let fill = Arc::new(FillService::new(
            pool,
            cache,
            FillConfig {
                warm_enabled: true,
                backlog_enabled: true,
                fill_concurrency: concurrency,
                fill_rate_limit: rate,
                default_rung: 192,
            },
            local_roots,
        ));
        (f, fill)
    }

    async fn wait_until(cond: impl Fn() -> bool, what: &str) {
        let start = std::time::Instant::now();
        while !cond() {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "timeout waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn source_size(pool: &SqlitePool, track_id: &str) -> i64 {
        let row = sqlx::query("SELECT size_bytes FROM file_sources WHERE track_id = ?")
            .bind(track_id)
            .fetch_one(pool)
            .await
            .unwrap();
        row.try_get::<i64, _>("size_bytes").unwrap()
    }

    #[tokio::test]
    async fn discovery_enqueues_and_warms() {
        let (f, fill) = fixture(1, 0).await; // rate 0: no pacing
        crate::testkit::seed_playable_track(
            &f.pool,
            &f.root,
            "t1",
            "s1",
            "one.wav",
            "Track One",
            "Artist A",
            1,
        )
        .await;
        fill.spawn();
        fill.enqueue_discovered(&["t1".to_string()]);
        wait_until(|| fill.stats().completed == 1, "fill completes").await;

        // The artifact exists on disk and in the registry.
        let (n, bytes) = crate::warmcache::stats(&f.pool).await.unwrap();
        assert_eq!(n, 1, "one registry row");
        assert!(bytes > 0, "artifact has bytes");
        let ids: Vec<(String,)> =
            sqlx::query_as("SELECT track_id FROM cache_artifacts").fetch_all(&f.pool).await.unwrap();
        assert_eq!(ids[0].0, "t1");
        assert_eq!(fill.stats().max_in_flight, 1);
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn backlog_and_fill_treat_segments_as_active_tracks() {
        // Segment tracks are ordinary tracks to warm fill (change:
        // cue-segment-tracks, task 5.1): the backlog enqueues them, fill
        // warms song-sized artifacts keyed by segment track ids, and the
        // detached album file (the superseded giant) gets nothing.
        let (f, fill) = fixture(1, 0).await; // rate 0: no pacing
        crate::testkit::seed_playable_track(
            &f.pool,
            &f.root,
            "talbum",
            "s1",
            "Album.flac",
            "Album",
            "Artist A",
            10,
        )
        .await;
        // Segmented shape: the album source detaches; two segment tracks
        // point at fixed windows of it.
        sqlx::query("UPDATE file_sources SET track_id = NULL WHERE id = 's1'")
            .execute(&f.pool)
            .await
            .unwrap();
        for (id, title, start, end) in [
            ("tseg1", "Song One", 0i64, 4000i64),
            ("tseg2", "Song Two", 4000, 8000),
        ] {
            sqlx::query(
                "INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) \
                 VALUES (?, 'Artist A', 'Album', ?, 0, 0)",
            )
            .bind(id)
            .bind(title)
            .execute(&f.pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO track_segments (track_id, file_source_id, start_ms, end_ms) \
                 VALUES (?, 's1', ?, ?)",
            )
            .bind(id)
            .bind(start)
            .bind(end)
            .execute(&f.pool)
            .await
            .unwrap();
        }

        // Backlog: both segments enqueue; the sourceless giant does not.
        let n = fill.enqueue_backlog().await;
        assert_eq!(n, 2, "both segments enqueue");
        let mut queued = fill.queued();
        queued.sort();
        assert_eq!(queued, vec!["tseg1".to_string(), "tseg2".to_string()]);

        // Fill: song-sized artifacts keyed by segment track ids.
        fill.spawn();
        wait_until(|| fill.stats().completed == 2, "segments warmed").await;
        let (reg_n, bytes) = crate::warmcache::stats(&f.pool).await.unwrap();
        assert_eq!(reg_n, 2, "two registry rows");
        assert!(bytes > 0);
        let ids: Vec<(String,)> =
            sqlx::query_as("SELECT track_id FROM cache_artifacts ORDER BY track_id")
                .fetch_all(&f.pool)
                .await
                .unwrap();
        assert_eq!(
            ids,
            vec![("tseg1".to_string(),), ("tseg2".to_string(),)],
            "registry attributes artifacts to the segments, not the giant"
        );
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn degraded_root_freezes_segment_fill() {
        // Degraded-mode freeze applies per segment (task 5.1): a segment's
        // source root IS the album file's root, so a degraded root freezes
        // the segment (re-queue, nothing consumed) — and recovery resumes
        // it in place: the rescan is a no-op for an unchanged segmented
        // file (cue present), so segment ids stay stable across the outage.
        let dir =
            std::env::temp_dir().join(format!("locast-warmset-segfreeze-{}", uuid::Uuid::new_v4()));
        let root = dir.join("music");
        std::fs::create_dir_all(&root).unwrap();
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();

        // Segmented fixture: a 10s album file (detached), two segments,
        // and the cue that keeps the recovery rescan a no-op.
        let album = root.join("Album.flac");
        crate::testkit::make_sine_fixture(&album, 10);
        let meta = std::fs::metadata(&album).unwrap();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        sqlx::query(
            "INSERT INTO file_sources (id, track_id, root_path, rel_path, format, encoding, \
             bitrate, size_bytes, mtime, fingerprint, duration_ms, added_at) \
             VALUES ('s1', NULL, ?, 'Album.flac', 'flac', 'flac', 1411, ?, ?, 'fp', 10000, 1)",
        )
        .bind(root.to_string_lossy().to_string())
        .bind(meta.len() as i64)
        .bind(mtime)
        .execute(&pool)
        .await
        .unwrap();
        for (id, start, end) in [("tseg1", 0i64, 4000i64), ("tseg2", 4000, 8000)] {
            sqlx::query(
                "INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) \
                 VALUES (?, 'Artist A', 'Album', ?, 0, 0)",
            )
            .bind(id)
            .bind(format!("Seg {id}"))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO track_segments (track_id, file_source_id, start_ms, end_ms) \
                 VALUES (?, 's1', ?, ?)",
            )
            .bind(id)
            .bind(start)
            .bind(end)
            .execute(&pool)
            .await
            .unwrap();
        }
        std::fs::write(
            root.join("Album.cue"),
            "PERFORMER \"Artist A\"\nTITLE \"Album\"\nFILE \"Album.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Seg tseg1\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Seg tseg2\"\n    INDEX 01 00:04:00\n",
        )
        .unwrap();

        let cache = Arc::new(
            crate::stream::StreamCache::new(
                &dir.join("cache"),
                64 * 1024 * 1024,
                2,
                "opus",
                "ogg",
                600,
            )
            .unwrap()
            .with_fill_lane(1)
            .with_registry(pool.clone()),
        );
        let fill = Arc::new(FillService::new(
            pool.clone(),
            Arc::clone(&cache),
            FillConfig {
                warm_enabled: true,
                backlog_enabled: false,
                fill_concurrency: 1,
                fill_rate_limit: 0,
                default_rung: 192,
            },
            vec![root.to_string_lossy().to_string()],
        ));
        fill.spawn();
        let root_cfg = crate::config::RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: crate::config::WatcherMode::Off,
            poll_interval_secs: 300,
        };

        // Outage: chmod-000 root ⇒ genuine walk error ⇒ Degraded.
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
        let report = crate::indexer::scan_root(&pool, &root_cfg).await;
        assert!(!report.errors.is_empty(), "the walk must fail");
        assert_eq!(
            crate::indexer::root_health(&root).state,
            crate::indexer::RootHealth::Degraded
        );
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Freeze: the segment re-queues instead of warming.
        fill.enqueue_discovered(&["tseg1".to_string()]);
        wait_until(|| fill.stats().frozen >= 1, "segment freeze").await;
        let (reg_n, _) = crate::warmcache::stats(&pool).await.unwrap();
        assert_eq!(reg_n, 0, "nothing warms while the root is degraded");

        // Recovery: the rescan is a no-op (unchanged + already segmented),
        // health returns to Ok, and the frozen segment resumes in place.
        let report = crate::indexer::scan_root(&pool, &root_cfg).await;
        assert!(report.errors.is_empty(), "recovery scan clean");
        wait_until(|| fill.stats().completed == 1, "segment warms after recovery").await;
        let ids: Vec<(String,)> =
            sqlx::query_as("SELECT track_id FROM cache_artifacts")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            ids,
            vec![("tseg1".to_string(),)],
            "the frozen segment resumed in place"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn concurrency_cap_holds() {
        // fill_concurrency = 1: three tracks, strictly one job at a time.
        let (f, fill) = fixture(1, 0).await;
        for i in 0..3 {
            crate::testkit::seed_playable_track(
                &f.pool,
                &f.root,
                &format!("t{i}"),
                &format!("s{i}"),
                &format!("a{i}.wav"),
                &format!("Track {i}"),
                "Artist",
                1,
            )
            .await;
        }
        fill.spawn();
        fill.enqueue_discovered(&["t0".to_string(), "t1".to_string(), "t2".to_string()]);
        wait_until(|| fill.stats().completed == 3, "all fills complete").await;
        assert_eq!(
            fill.stats().max_in_flight, 1,
            "concurrency 1 ⇒ never more than one job in flight"
        );
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn rate_cap_paces_job_starts() {
        let (f, fill) = fixture(1, 0).await;
        crate::testkit::seed_playable_track(&f.pool, &f.root, "t1", "s1", "a.wav", "One", "A", 1).await;
        crate::testkit::seed_playable_track(&f.pool, &f.root, "t2", "s2", "b.wav", "Two", "A", 1).await;
        let size = source_size(&f.pool, "t1").await;
        assert!(size > 1000, "fixture has a measurable size: {size}");
        // Rebuild with a rate that forces a ≥2s gap between starts.
        drop(fill);
        let rate = (size / 2).max(1) as u64;
        let (_f2, fill) = fixture_with_rate(&f, 1, rate).await;
        fill.spawn();
        let start = Instant::now();
        fill.enqueue_discovered(&["t1".to_string(), "t2".to_string()]);
        wait_until(|| fill.stats().completed == 2, "paced fills complete").await;
        let elapsed = start.elapsed();
        let gap = Duration::from_secs_f64(size as f64 / rate as f64);
        let threshold = Duration::from_secs_f64(gap.as_secs_f64() * 0.8);
        assert!(
            elapsed >= threshold,
            "rate cap respected: elapsed {elapsed:?} vs gap {gap:?}"
        );
        std::fs::remove_dir_all(&f.dir).ok();
    }

    /// Second FillService over the same fixture (rate differs per test).
    async fn fixture_with_rate(f: &Fixture, concurrency: usize, rate: u64) -> (Fixture, Arc<FillService>) {
        let fill = Arc::new(FillService::new(
            f.pool.clone(),
            Arc::clone(&f.cache),
            FillConfig {
                warm_enabled: true,
                backlog_enabled: true,
                fill_concurrency: concurrency,
                fill_rate_limit: rate,
                default_rung: 192,
            },
            vec![f.root.to_string_lossy().to_string()],
        ));
        (
            Fixture {
                dir: f.dir.clone(),
                root: f.root.clone(),
                cache_dir: f.cache_dir.clone(),
                pool: f.pool.clone(),
                cache: Arc::clone(&f.cache),
            },
            fill,
        )
    }

    #[tokio::test]
    async fn playback_never_waits_behind_fill() {
        // Slow trickle: gap = 4s per job. A playback-lane transcode must
        // complete while fill is mid-backlog.
        let (f, _fill0) = fixture(1, 0).await;
        for i in 0..3 {
            crate::testkit::seed_playable_track(
                &f.pool,
                &f.root,
                &format!("t{i}"),
                &format!("s{i}"),
                &format!("a{i}.wav"),
                &format!("Track {i}"),
                "Artist",
                1,
            )
            .await;
        }
        let size = source_size(&f.pool, "t0").await;
        let (_f2, fill) = fixture_with_rate(&f, 1, (size / 4).max(1) as u64).await;
        fill.spawn();
        fill.enqueue_discovered(&["t0".to_string(), "t1".to_string(), "t2".to_string()]);
        wait_until(|| fill.stats().started >= 1, "fill first job starts").await;

        // Playback lane: transcode t0 at rung 64 (a different cache key
        // than the fill job's 192) while fill is paced.
        let by_track = crate::dedupe::sources_for_tracks(
            &f.pool,
            &["t0".to_string()],
            &[f.root.to_string_lossy().to_string()],
        )
        .await;
        let chosen =
            crate::dedupe::preferred_source(by_track.get("t0").unwrap()).unwrap().clone();
        let version = crate::stream::source_version(&chosen);
        let source = crate::stream::SourceChoice {
            info: chosen,
            abs_path: f.root.join("a0.wav"),
            source_version: version.clone(),
            segment: None,
        };
        let key = crate::stream::StreamCache::key("t0", 64, &version);
        let t0 = Instant::now();
        let (_ticket, _path, _size) = f.cache.get_or_transcode(&key, &source, 64).await.unwrap();
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "playback transcode completed in {elapsed:?} — never behind fill pacing (gap 4s)"
        );
        // Fill is still mid-backlog: not everything completed yet.
        assert!(
            fill.stats().completed < 3,
            "fill still trickling: {:?}",
            fill.stats()
        );
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn restart_resumes_remaining_backlog() {
        let (f, _fill) = fixture(1, 0).await;
        for i in 0..5 {
            crate::testkit::seed_playable_track(
                &f.pool,
                &f.root,
                &format!("t{i}"),
                &format!("s{i}"),
                &format!("a{i}.wav"),
                &format!("Track {i}"),
                "Artist",
                1,
            )
            .await;
        }
        // Simulate prior warm: registry rows for t1, t2 (files need not
        // exist — the backlog reads registry + catalog state only).
        for t in ["t1", "t2"] {
            crate::warmcache::insert_artifact(
                &f.pool,
                &crate::warmcache::ArtifactRow {
                    cache_key: format!("{t}-192-{}", "ab".repeat(32)),
                    track_id: t.to_string(),
                    quality: 192,
                    source_version: "ab".repeat(32),
                    size_bytes: 10,
                    path: format!("/cache/{t}.ogg"),
                    warmed_at: 1,
                    last_served_at: None,
                },
            )
            .await
            .unwrap();
        }

        // "Restart": a fresh service re-derives the remainder.
        let fill = Arc::new(FillService::new(
            f.pool.clone(),
            Arc::clone(&f.cache),
            FillConfig {
                warm_enabled: true,
                backlog_enabled: true,
                fill_concurrency: 1,
                fill_rate_limit: 0,
                default_rung: 192,
            },
            vec![f.root.to_string_lossy().to_string()],
        ));
        let n = fill.enqueue_backlog().await;
        assert_eq!(n, 3, "t0, t3, t4 remain (t1, t2 already warm)");
        let mut queued = fill.queued();
        queued.sort();
        assert_eq!(
            queued,
            vec!["t0".to_string(), "t3".to_string(), "t4".to_string()]
        );

        // t3 warms in the meantime; the next restart resumes with t0, t4.
        crate::warmcache::insert_artifact(
            &f.pool,
            &crate::warmcache::ArtifactRow {
                cache_key: format!("t3-192-{}", "cd".repeat(32)),
                track_id: "t3".to_string(),
                quality: 192,
                source_version: "cd".repeat(32),
                size_bytes: 10,
                path: "/cache/t3.ogg".to_string(),
                warmed_at: 1,
                last_served_at: None,
            },
        )
        .await
        .unwrap();
        let fill2 = Arc::new(FillService::new(
            f.pool.clone(),
            Arc::clone(&f.cache),
            FillConfig {
                warm_enabled: true,
                backlog_enabled: true,
                fill_concurrency: 1,
                fill_rate_limit: 0,
                default_rung: 192,
            },
            vec![f.root.to_string_lossy().to_string()],
        ));
        assert_eq!(fill2.enqueue_backlog().await, 2);
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn warm_disabled_makes_fill_a_noop() {
        let (f, _fill) = fixture(1, 0).await;
        crate::testkit::seed_playable_track(&f.pool, &f.root, "t1", "s1", "a.wav", "One", "A", 1).await;
        let fill = Arc::new(FillService::new(
            f.pool.clone(),
            Arc::clone(&f.cache),
            FillConfig {
                warm_enabled: false,
                backlog_enabled: true,
                fill_concurrency: 1,
                fill_rate_limit: 0,
                default_rung: 192,
            },
            vec![f.root.to_string_lossy().to_string()],
        ));
        fill.spawn();
        fill.enqueue_discovered(&["t1".to_string()]);
        assert_eq!(fill.enqueue_backlog().await, 0);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let s = fill.stats();
        assert_eq!(s.enqueued, 0);
        assert_eq!(s.queue_len, 0);
        assert_eq!(s.completed, 0);
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn degraded_freeze_and_recovery_resume() {
        // task 5.2 e2e through real transitions: a chmod-000 root
        // produces a genuine walk-error Degraded transition; fill
        // freezes (the track re-queues instead of being consumed), and
        // the recovery scan re-queues the changed file, reclaims the
        // stale orphan, and resumes warming in place.
        let dir = std::env::temp_dir().join(format!(
            "locast-warmset-freeze-{}",
            uuid::Uuid::new_v4()
        ));
        let root = dir.join("music");
        std::fs::create_dir_all(&root).unwrap();
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        crate::testkit::seed_playable_track(&pool, &root, "t0", "s0", "a.wav", "One", "A", 1).await;
        crate::testkit::seed_playable_track(&pool, &root, "t1", "s1", "b.wav", "Two", "A", 1).await;
        let cache = Arc::new(
            crate::stream::StreamCache::new(
                &dir.join("cache"),
                64 * 1024 * 1024,
                2,
                "opus",
                "ogg",
                600,
            )
            .unwrap()
            .with_fill_lane(1)
            .with_registry(pool.clone()),
        );
        let fill = Arc::new(FillService::new(
            pool.clone(),
            Arc::clone(&cache),
            FillConfig {
                warm_enabled: true,
                backlog_enabled: false,
                fill_concurrency: 1,
                fill_rate_limit: 0,
                default_rung: 192,
            },
            vec![root.to_string_lossy().to_string()],
        ));
        fill.spawn();
        let root_cfg = crate::config::RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: crate::config::WatcherMode::Off,
            poll_interval_secs: 300,
        };

        // Baseline: t0 warms while healthy.
        fill.enqueue_discovered(&["t0".to_string()]);
        wait_until(|| fill.stats().completed == 1, "t0 warms").await;

        // Outage: chmod-000 root ⇒ genuine walk error ⇒ Degraded.
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
        let report = crate::indexer::scan_root(&pool, &root_cfg).await;
        assert!(!report.errors.is_empty(), "the walk must fail");
        assert_eq!(
            crate::indexer::root_health(&root).state,
            crate::indexer::RootHealth::Degraded
        );
        // Filesystem back (health stays Degraded until the next scan).
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Freeze: t1's discovery re-queues instead of warming. Sampled
        // across a full worker cycle (~1s yield per attempt): the track
        // is in the queue for most of each cycle, so a bounded poll
        // cannot miss it.
        fill.enqueue_discovered(&["t1".to_string()]);
        wait_until(|| fill.stats().frozen >= 1, "freeze-yield").await;
        let mut seen_queued = false;
        for _ in 0..120 {
            if fill.queued().contains(&"t1".to_string()) {
                seen_queued = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            seen_queued,
            "frozen track re-queues rather than being consumed"
        );
        let (n, _) = crate::warmcache::stats(&pool).await.unwrap();
        assert_eq!(n, 1, "t1 was not warmed while frozen");

        // Stale orphan: a registry row with a bogus fingerprint plus
        // its file on disk — what a changed source leaves behind.
        let bogus_key = format!("t1-192-{}", "ff".repeat(32));
        let bogus_path = dir.join("cache").join(format!("{bogus_key}.ogg"));
        std::fs::write(&bogus_path, b"x").unwrap();
        crate::warmcache::insert_artifact(
            &pool,
            &crate::warmcache::ArtifactRow {
                cache_key: bogus_key.clone(),
                track_id: "t1".to_string(),
                quality: 192,
                source_version: "ff".repeat(32),
                size_bytes: 1,
                path: bogus_path.to_string_lossy().to_string(),
                warmed_at: crate::auth::now_ms_public(),
                last_served_at: None,
            },
        )
        .await
        .unwrap();

        // Recovery: change t1's content, rescan through the production
        // path (scan_all_roots forwards discoveries to fill).
        crate::testkit::make_sine_fixture(&root.join("b.wav"), 3);
        crate::indexer::scan_all_roots(
            &pool,
            &[root_cfg],
            &crate::config::EnrichmentConfig::default(),
            Some(fill.as_ref()),
        )
        .await;
        assert_eq!(
            crate::indexer::root_health(&root).state,
            crate::indexer::RootHealth::Ok
        );
        // Orphan reclaimed: row + file.
        assert!(!bogus_path.exists(), "stale artifact file reclaimed");
        let t1_rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT cache_key, source_version FROM cache_artifacts WHERE track_id = 't1'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(
            t1_rows.iter().all(|(k, _)| k != &bogus_key),
            "stale row reclaimed"
        );
        // Resume: t1 warms in place with the new version.
        wait_until(|| fill.stats().completed == 2, "t1 warms after recovery").await;
        let t1_rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT cache_key, source_version FROM cache_artifacts WHERE track_id = 't1'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(t1_rows.len(), 1, "exactly one artifact for t1");
        assert_ne!(t1_rows[0].1, "ff".repeat(32), "the new version, not the stale one");
        assert!(fill.stats().frozen >= 1);
        std::fs::remove_dir_all(&dir).ok();
    }
}