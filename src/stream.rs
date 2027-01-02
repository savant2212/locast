//! Authenticated track streaming endpoint + whole-file transcode cache
//! (design.md Decisions 4 + 5).
//!
//! `GET /api/stream/{trackId}?quality=...`:
//! - auth + per-user stream rate limit (Decision 14: 60/min);
//! - resolves the track (tombstoned ids are 404 — the queue only lists
//!   active tracks) and its preferred playable source (Decision 3 order,
//!   via [`dedupe::preferred_source`]);
//! - quality: a known ladder rung is served at that rung, anything else
//!   falls back to the default ([`QualityConfig::select_level`](crate::config::QualityConfig::select_level));
//! - the **entire track** is transcoded via ffmpeg to a temp file
//!   (bounded concurrency, default 2), then atomically renamed into the
//!   disk cache keyed by `(logical_track_id, quality, source_version)`
//!   where `source_version` is a SHA-256 fingerprint of the chosen
//!   source's path/mtime/size;
//! - **single-flight per key**: concurrent requests for an in-progress key
//!   join the same job (watch-channel epochs); failures are never cached
//!   (the next request retries);
//! - **cache-first serving** (change: degraded-mode-caching, Decision 1):
//!   the cache key is resolved from catalog data alone, so a Ready artifact
//!   serves during a library outage with no source access; a miss whose
//!   source is unreachable is a retryable 503, never a 404;
//! - **refcounted LRU eviction** (by size cap, least-recently-accessed
//!   first) never deletes an active stream (refcount > 0 or in-flight);
//! - the completed file is served with exact `Content-Length`,
//!   `Accept-Ranges: bytes`, and `no-store`; **Range/seek** (task 5.3):
//!   single `bytes=` ranges are served as `206 Partial Content` with exact
//!   `Content-Range` (suffix/open-ended forms supported; multi-range and
//!   malformed headers fall back to the full `200`; unsatisfiable ranges
//!   get `416`). A Range request that arrives while the artifact is still
//!   being produced waits on the same in-flight job (single-flight), so
//!   seek/resume works through the proxy with `no-store` passthrough.
//!
//! Direct-serve of already-compatible sources (the "codec matrix") is
//! deferred per design.md (review-1 B/C items); MVP always transcodes to
//! the configured ladder.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::SqlitePool;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderValue,
};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::{Stream, StreamExt as _};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::sync::{watch, Semaphore};
use tokio_util::io::ReaderStream;

use crate::dedupe::{self, SourceInfo};
use crate::session::AuthUser;

/// Bound on source-reachability stats (task-5.2 drill round 3): a
/// cache-miss serve or pre-warm resolution must not wait longer than this
/// on a possibly-dead mount before treating the source as unreachable.
/// The CIFS soft timeout alone can park a stat for minutes; a retryable
/// 503 has to fail fast enough for the player to react, and the blocking
/// pool must not accumulate one parked stat per queue poll.
pub const REACHABILITY_STAT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Filesystem free bytes for `path` via `statvfs`: `f_bavail * f_frsize`
/// — the space available to unprivileged processes (not the root-only
/// reserve in `f_bfree`). Backs the disk-headroom guard (change:
/// cache-headroom-guard, design Decision 2); stored on the cache as an
/// injectable probe so tests drive it with fake values.
fn statvfs_free_bytes(path: &Path) -> std::io::Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: c_path is NUL-terminated; statvfs writes into the zeroed
    // struct and returns 0 on success (errno otherwise).
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((stats.f_bavail as u64) * (stats.f_frsize as u64))
}

// ------------------------------------------------------------ source choice

/// The chosen source plus its cache-key fingerprint.
#[derive(Debug, Clone)]
pub struct SourceChoice {
    pub info: SourceInfo,
    pub abs_path: PathBuf,
    pub source_version: String,
    /// Segment slice (start_ms, end_ms) when the track is a cue segment
    /// of a shared album file (change: cue-segment-tracks); the
    /// transcode input-seeks to this window. `None` for ordinary
    /// whole-file tracks.
    pub segment: Option<(i64, i64)>,
}

/// [`SourceChoice`] for an already-resolved source (change:
/// cue-segment-tracks): absolute path + cache-key fingerprint.
fn build_choice(info: SourceInfo, segment: Option<(i64, i64)>) -> SourceChoice {
    let abs_path = Path::new(&info.root_path).join(&info.rel_path);
    let source_version = source_version(&info);
    SourceChoice {
        info,
        abs_path,
        source_version,
        segment,
    }
}

/// Playback source resolution shared by the serve path and the warm
/// paths (change: cue-segment-tracks): ordinary tracks via the
/// preferred-source order; segment tracks via their shared album file
/// with the cue offsets attached. `None` = no playable source.
pub async fn resolve_playback_choice(
    pool: &SqlitePool,
    local_roots: &[String],
    track_id: &str,
) -> Option<SourceChoice> {
    let by_track = dedupe::sources_for_tracks(pool, &[track_id.to_string()], local_roots).await;
    if let Some(chosen) =
        dedupe::preferred_source(by_track.get(track_id).map(|v| v.as_slice()).unwrap_or_default())
    {
        return Some(build_choice(chosen.clone(), None));
    }
    // Segment track: the shared album file + its offsets. An unavailable
    // album file means the segment is unplayable (the indexer retires it
    // on the next scan; until then, serving 404s like any sourceless track).
    let (mut info, start_ms, end_ms) =
        dedupe::segment_source(pool, track_id, local_roots).await?;
    if info.unavailable {
        return None;
    }
    info.duration_ms = end_ms - start_ms;
    Some(build_choice(info, Some((start_ms, end_ms))))
}

/// `source_version`: SHA-256 over the chosen file source's
/// path/mtime/size fingerprint (Decision 4).
pub fn source_version(info: &SourceInfo) -> String {
    let mut h = Sha256::new();
    h.update(info.root_path.as_bytes());
    h.update(b"|");
    h.update(info.rel_path.as_bytes());
    h.update(b"|");
    h.update(info.mtime.to_le_bytes());
    h.update(b"|");
    h.update(info.size_bytes.to_le_bytes());
    data_encoding::HEXLOWER.encode(h.finalize().as_ref())
}

// ------------------------------------------------------------------- errors

#[derive(Debug)]
pub enum StreamError {
    /// Unknown/tombstoned track or no playable source.
    NotFound(String),
    /// ffmpeg transcode failure (error surface refined by task 5.4).
    Transcode(String),
    /// Source unreachable right now (library outage): retryable, never
    /// final — the track is known, the mount is just absent (change:
    /// degraded-mode-caching, design Decision 1).
    Unavailable(String),
    Internal(String),
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamError::NotFound(m) => write!(f, "{m}"),
            StreamError::Transcode(m) => write!(f, "transcode failed: {m}"),
            StreamError::Unavailable(m) => write!(f, "{m}"),
            StreamError::Internal(m) => write!(f, "{m}"),
        }
    }
}

// ------------------------------------------------------------- cache entry

/// Outcome of one fill-lane attempt ([`StreamCache::fill_warm`]).
#[derive(Debug)]
pub enum FillOutcome {
    /// The job ran and the artifact reached Ready (or pressure policy
    /// evicted it right after — the artifact existed).
    Warmed,
    /// The key was already present (Ready/in-flight): playback and the
    /// head pre-warm keep priority; nothing was done.
    AlreadyPresent,
    /// The transcode job failed (ffmpeg error/timeout); the entry was
    /// dropped, so the next trigger retries.
    Failed(String),
}

#[derive(Debug, Clone)]
enum Status {
    Pending,
    Ready { path: PathBuf, size: u64 },
    Failed(String),
    /// Marked by eviction; claimants treat it as a miss and retry.
    Evicting,
}

struct EntryInner {
    status: Status,
    /// Live serve refcount: > 0 protects the file from eviction.
    refcount: usize,
}

struct Entry {
    /// Single lock guarding (status, refcount) so a claim can never race
    /// an eviction's refcount check.
    state: Mutex<EntryInner>,
    /// Epoch bumped (under the state lock) on every status change; waiters
    /// subscribe first, then wait for `epoch > observed`.
    changed: watch::Sender<u64>,
    last_access_ms: AtomicU64,
}

impl Entry {
    fn pending() -> Arc<Self> {
        let (tx, _rx) = watch::channel(0u64);
        Arc::new(Entry {
            state: Mutex::new(EntryInner {
                status: Status::Pending,
                refcount: 0,
            }),
            changed: tx,
            last_access_ms: AtomicU64::new(now_ms()),
        })
    }

    fn ready(path: PathBuf, size: u64) -> Arc<Self> {
        let (tx, _rx) = watch::channel(0u64);
        let e = Arc::new(Entry {
            state: Mutex::new(EntryInner {
                status: Status::Ready { path, size },
                refcount: 0,
            }),
            changed: tx,
            last_access_ms: AtomicU64::new(now_ms()),
        });
        e.touch();
        e
    }

    fn status(&self) -> Status {
        self.state.lock().unwrap().status.clone()
    }

    fn touch(&self) {
        self.last_access_ms.store(now_ms(), Ordering::Relaxed);
    }

    /// Claim a Ready entry atomically: bumps the refcount under the state
    /// lock so eviction can never delete the file between observation and
    /// claim. Returns (path, size).
    fn claim(&self) -> Option<(PathBuf, u64)> {
        let mut inner = self.state.lock().unwrap();
        let ready = match &inner.status {
            Status::Ready { path, size } => Some((path.clone(), *size)),
            _ => None,
        };
        if ready.is_some() {
            inner.refcount += 1;
        }
        ready
    }

    /// Eviction mark: only Ready entries with refcount 0 can be marked.
    fn mark_evicting(&self) -> bool {
        let mut inner = self.state.lock().unwrap();
        if inner.refcount == 0 && matches!(inner.status, Status::Ready { .. }) {
            inner.status = Status::Evicting;
            drop(inner);
            let _ = self.changed.send(self.epoch() + 1);
            true
        } else {
            false
        }
    }

    fn epoch(&self) -> u64 {
        *self.changed.borrow()
    }

    fn set_status(&self, status: Status) {
        {
            let mut inner = self.state.lock().unwrap();
            inner.status = status;
        }
        let epoch = self.epoch();
        let _ = self.changed.send(epoch + 1);
    }
}

/// A serve claim: holds the entry's refcount until dropped (body fully
/// consumed or connection closed).
pub struct ServeTicket {
    entry: Arc<Entry>,
}

impl ServeTicket {
    fn new(entry: &Arc<Entry>) -> Self {
        entry.touch();
        ServeTicket {
            entry: Arc::clone(entry),
        }
    }
}

impl Drop for ServeTicket {
    fn drop(&mut self) {
        let mut inner = self.entry.state.lock().unwrap();
        inner.refcount = inner.refcount.saturating_sub(1);
    }
}

/// Body wrapper: owns the serve ticket; dropping the body (completion or
/// client disconnect) releases the refcount.
struct Guarded<S> {
    inner: S,
    _ticket: ServeTicket,
}

impl<S> Stream for Guarded<S>
where
    S: Stream + Unpin,
{
    type Item = S::Item;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<S::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

// -------------------------------------------------------------- the cache

/// Whole-file transcode cache: disk artifacts keyed by
/// `(track, quality, source_version)`, single-flight jobs, bounded
/// concurrency, refcounted LRU eviction by size cap (Decision 4).
pub struct StreamCache {
    dir: PathBuf,
    max_bytes: u64,
    /// Playback lane: whole-file transcodes serving stream requests.
    sem: Semaphore,
    /// Fill lane (change: degraded-mode-caching, Decision 4): warm-set
    /// background jobs. A separate semaphore so fill NEVER delays a
    /// playback request and playback never queues behind fill.
    fill_sem: Semaphore,
    entries: Mutex<HashMap<String, Arc<Entry>>>,
    jobs_started: std::sync::atomic::AtomicUsize,
    /// ffmpeg encoder name for the configured codec (opus → libopus).
    encoder: String,
    /// Artifact file extension for the configured container.
    ext: String,
    /// A hung ffmpeg is killed after this long so it can never leak a
    /// concurrency permit (task 5.4).
    timeout_secs: u64,
    /// Optional artifact registry (change: degraded-mode-caching, Decision 2):
    /// successful warm jobs insert rows, evictions delete them, serves touch
    /// `last_served_at`. Caches built without it behave exactly as before.
    registry: Option<SqlitePool>,
    /// Eviction watermark, percent of `max_bytes` (change:
    /// degraded-mode-caching, task 4.2): pressure eviction triggers above
    /// it and evicts down to it (hysteresis against boundary flapping).
    /// Default 100 = legacy cap semantics.
    watermark_pct: u32,
    /// Roots whose Degraded health freezes this cache's eviction
    /// (task 5.2, design Decision 6): evicting during an outage
    /// amputates the cached life raft. Empty = never freeze (legacy
    /// and registry-less caches).
    freeze_roots: Vec<PathBuf>,
    /// Retention-scoring inputs (task 4.2): ranked eviction needs these
    /// **and** a registry; without either the cache falls back to LRU.
    retention: Option<(crate::config::CacheConfig, crate::config::SequencerConfig)>,
    /// Disk free-space floor in bytes (change: cache-headroom-guard):
    /// pressure eviction also runs when the cache filesystem's free space
    /// drops below this, regardless of the byte cap. 0 = disabled (byte
    /// cap only, legacy).
    disk_reserve_bytes: u64,
    /// Free-space probe for the disk guard (design Decision 2): injectable
    /// so tests drive fake values; the default stats the cache dir.
    free_probe: Arc<dyn Fn(&Path) -> std::io::Result<u64> + Send + Sync>,
}

impl StreamCache {
    /// Creates (or adopts) the cache directory: removes stale temp files
    /// and indexes completed artifacts (LRU timestamp = file mtime).
    pub fn new(
        dir: &Path,
        max_bytes: u64,
        concurrency: usize,
        codec: &str,
        container: &str,
        timeout_secs: u64,
    ) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut entries = HashMap::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(".tmp-") {
                // Stale temp file from a crashed run.
                let _ = std::fs::remove_file(&path);
                continue;
            }
            let stem = match name.strip_suffix(&format!(".{container}")) {
                Some(s) if !s.is_empty() => s.to_string(),
                _ => continue, // foreign file in the cache dir: ignore
            };
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default();
            let e = Entry::ready(path.clone(), meta.len());
            e.last_access_ms.store(mtime_ms, Ordering::Relaxed);
            entries.insert(stem, e);
        }
        let encoder = if codec == "opus" {
            "libopus".to_string()
        } else {
            codec.to_string()
        };
        let ext = match container {
            "ogg" => "ogg",
            "mp4" => "mp4",
            other => other,
        }
        .to_string();
        let cache = Self {
            dir: dir.to_path_buf(),
            max_bytes,
            sem: Semaphore::new(concurrency.max(1)),
            fill_sem: Semaphore::new(1),
            entries: Mutex::new(entries),
            jobs_started: std::sync::atomic::AtomicUsize::new(0),
            encoder,
            ext,
            timeout_secs,
            registry: None,
            watermark_pct: 100,
            freeze_roots: Vec::new(),
            retention: None,
            disk_reserve_bytes: 0,
            free_probe: Arc::new(statvfs_free_bytes),
        };
        cache.enforce_limit();
        Ok(cache)
    }

    /// Attach the artifact registry (change: degraded-mode-caching,
    /// Decision 2): registry rows mirror the on-disk cache lifecycle.
    pub fn with_registry(mut self, pool: SqlitePool) -> Self {
        self.registry = Some(pool);
        self
    }

    /// Size the fill lane (change: degraded-mode-caching, Decision 4):
    /// `cache.fill_concurrency`. Call before any fill job starts; the
    /// default is 1.
    pub fn with_fill_lane(mut self, concurrency: usize) -> Self {
        self.fill_sem = Semaphore::new(concurrency.max(1));
        self
    }

    /// Eviction watermark in percent of the byte cap (task 4.2):
    /// `cache.watermark_pct`. Ranked pressure eviction triggers above
    /// the watermark and evicts down to it. Default 100 (legacy).
    pub fn with_watermark(mut self, pct: u32) -> Self {
        self.watermark_pct = pct.clamp(1, 100);
        self
    }

    /// Roots whose Degraded health freezes this cache's eviction
    /// (task 5.2): the configured library roots. While any of them is
    /// degraded, pressure eviction pauses — the cached set is the
    /// life raft. Default empty (never freeze).
    pub fn with_freeze_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.freeze_roots = roots;
        self
    }

    /// Retention-scoring inputs (task 4.2): `[cache]` weights + grace
    /// window and the `[sequencer]` signal conventions. Ranked eviction
    /// additionally requires a registry (queue pins + scores); without
    /// either, the cache falls back to LRU.
    pub fn with_retention(
        mut self,
        cache_cfg: crate::config::CacheConfig,
        seq_cfg: crate::config::SequencerConfig,
    ) -> Self {
        self.retention = Some((cache_cfg, seq_cfg));
        self
    }

    /// Disk free-space floor in bytes (change: cache-headroom-guard):
    /// `[transcode] disk_reserve_mb`. Pressure eviction runs when the
    /// cache filesystem's free space drops below this, regardless of the
    /// byte cap and regardless of the degraded freeze. 0 = disabled.
    pub fn with_disk_reserve(mut self, bytes: u64) -> Self {
        self.disk_reserve_bytes = bytes;
        self
    }

    /// Override the disk guard's free-space probe (design Decision 2):
    /// tests inject fake values; production keeps the statvfs default.
    pub fn with_free_space_probe(
        mut self,
        probe: impl Fn(&Path) -> std::io::Result<u64> + Send + Sync + 'static,
    ) -> Self {
        self.free_probe = Arc::new(probe);
        self
    }

    /// Cache key: `(logical_track_id, quality, source_version)` (Decision 4).
    pub fn key(track_id: &str, quality: u32, source_version: &str) -> String {
        format!("{track_id}-{quality}-{source_version}")
    }

    /// Number of transcode jobs started (single-flight observability).
    pub fn jobs_started(&self) -> usize {
        self.jobs_started.load(Ordering::Relaxed)
    }

    /// Number of live cache entries (Ready + in-flight).
    pub fn entry_count(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    /// Cache-first probe (change: degraded-mode-caching, Decision 1): claim
    /// a Ready artifact atomically **without touching its source**. Returns
    /// `None` on any miss (no entry, in-flight, evicting, failed) — the
    /// caller then follows the source-dependent path. Never starts a job.
    pub fn try_claim_ready(&self, key: &str) -> Option<(ServeTicket, PathBuf, u64)> {
        let entry = self.entries.lock().unwrap().get(key).cloned()?;
        let (path, size) = entry.claim()?;
        Some((ServeTicket::new(&entry), path, size))
    }

    /// Get the cache entry for `key`, starting (or joining) the transcode
    /// job when absent. Concurrent calls for the same key share one job
    /// (single-flight). Returns the serve ticket + artifact path/size.
    pub async fn get_or_transcode(
        self: &Arc<Self>,
        key: &str,
        source: &SourceChoice,
        quality: u32,
    ) -> Result<(ServeTicket, PathBuf, u64), StreamError> {
        loop {
            let entry = {
                let mut entries = self.entries.lock().unwrap();
                match entries.get(key) {
                    Some(e) => Arc::clone(e),
                    None => {
                        let e = Entry::pending();
                        entries.insert(key.to_string(), Arc::clone(&e));
                        self.spawn_job(key.to_string(), Arc::clone(&e), source.clone(), quality);
                        e
                    }
                }
            };

            // Wait out Pending, then act on the settled status. Subscribe
            // before reading the epoch so no state change can be missed.
            let mut rx = entry.changed.subscribe();
            loop {
                let epoch = *rx.borrow();
                let status = entry.status();
                match status {
                    Status::Ready { .. } => {
                        // Claim atomically under the entry lock (refcount
                        // up before any eviction could observe refcount 0).
                        if let Some((path, size)) = entry.claim() {
                            return Ok((ServeTicket::new(&entry), path, size));
                        }
                        // Marked Evicting between observation and claim:
                        // retry from the top (a fresh job re-creates it).
                        break;
                    }
                    Status::Failed(msg) => {
                        // Failures are never cached: drop the entry so the
                        // next request retries.
                        self.entries.lock().unwrap().remove(key);
                        return Err(StreamError::Transcode(msg));
                    }
                    Status::Evicting => break, // retry from the top
                    Status::Pending => {
                        let _ = rx
                            .wait_for(|e| *e > epoch)
                            .await
                            .map_err(|_| StreamError::Internal("cache entry vanished".into()));
                        // Loop: re-read epoch + status.
                    }
                }
            }
        }
    }

    /// Start a transcode job task for `key` (the entry must already be
    /// inserted as Pending by the caller). Requires a tokio context.
    fn spawn_job(self: &Arc<Self>, key: String, entry: Arc<Entry>, source: SourceChoice, quality: u32) {
        let cache = Arc::clone(self);
        tokio::spawn(async move {
            cache.run_job(key, entry, source, quality).await;
        });
    }

    /// Cache hook point (Decision 4 head pre-warm): start or join the
    /// transcode job for `key` **without serving** — fire-and-forget. The
    /// queue service can call this when a track becomes the upcoming #1/#2
    /// so playback and prefetch both hit a warm cache. No-op when the key
    /// is already Ready/in-flight; a Failed key was removed by the job, so
    /// it retries. Requires a tokio context.
    pub fn prewarm(self: &Arc<Self>, key: &str, source: &SourceChoice, quality: u32) {
        let mut entries = self.entries.lock().unwrap();
        if entries.contains_key(key) {
            return;
        }
        let e = Entry::pending();
        entries.insert(key.to_string(), Arc::clone(&e));
        let job_entry = Arc::clone(&e);
        drop(entries);
        self.spawn_job(key.to_string(), job_entry, source.clone(), quality);
    }

    /// Fill-lane warm (change: degraded-mode-caching, Decision 4): runs the
    /// transcode job on the **dedicated fill semaphore** — playback
    /// transcodes never wait behind fill. Awaits settlement so the fill
    /// worker can track in-flight state, counters, and the backlog trickle.
    pub async fn fill_warm(
        self: &Arc<Self>,
        key: String,
        source: SourceChoice,
        quality: u32,
    ) -> FillOutcome {
        let entry = {
            let mut entries = self.entries.lock().unwrap();
            if entries.contains_key(&key) {
                // Ready/in-flight already: playback and the head pre-warm
                // keep priority for this key.
                return FillOutcome::AlreadyPresent;
            }
            let e = Entry::pending();
            entries.insert(key.clone(), Arc::clone(&e));
            e
        };
        let _permit = self.fill_sem.acquire().await.expect("fill semaphore closed");
        self.run_job_permitted(key, Arc::clone(&entry), source, quality)
            .await;
        match entry.status() {
            Status::Failed(msg) => FillOutcome::Failed(msg),
            // Ready — or evicted by pressure policy mid-job (the artifact
            // existed; eviction is policy, not failure).
            _ => FillOutcome::Warmed,
        }
    }

    /// The transcode job: bounded concurrency, temp file, atomic rename,
    /// status settlement, then limit enforcement.
    async fn run_job(
        self: Arc<Self>,
        key: String,
        entry: Arc<Entry>,
        source: SourceChoice,
        quality: u32,
    ) {
        let _permit = self
            .sem
            .acquire()
            .await
            .expect("cache semaphore closed");
        self.run_job_permitted(key, entry, source, quality).await;
    }

    /// The job body; the caller holds the lane permit — the playback
    /// semaphore via [`run_job`](Self::run_job), or the dedicated fill
    /// semaphore via [`fill_warm`](Self::fill_warm) (design Decision 4:
    /// fill NEVER delays a playback request, and playback never queues
    /// behind fill).
    async fn run_job_permitted(
        self: &Arc<Self>,
        key: String,
        entry: Arc<Entry>,
        source: SourceChoice,
        quality: u32,
    ) {
        self.jobs_started.fetch_add(1, Ordering::Relaxed);

        // Temp file carries the artifact extension so ffmpeg picks the
        // right muxer; the ".tmp-" prefix keeps it out of cache scans.
        let tmp = self
            .dir
            .join(format!(".tmp-{}.{}", uuid::Uuid::new_v4(), self.ext));
        let final_path = self.dir.join(format!("{key}.{}", self.ext));
        let encoder = self.encoder.clone();
        let result =
            transcode_ffmpeg(&source.abs_path, quality, &encoder, &tmp, self.timeout_secs, source.segment)
                .await;

        match result {
            Ok(()) => {
                // Atomic rename into the cache (same directory ⇒ same fs).
                if let Err(e) = tokio::fs::rename(&tmp, &final_path).await {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    self.fail_job(&key, &entry, format!("cache rename failed: {e}"));
                    return;
                }
                let size = match tokio::fs::metadata(&final_path).await {
                    Ok(m) => m.len(),
                    Err(e) => {
                        self.fail_job(&key, &entry, format!("cache stat failed: {e}"));
                        return;
                    }
                };
                entry.set_status(Status::Ready {
                    path: final_path.clone(),
                    size,
                });
                entry.touch();
                // Pressure enforcement (task 4.2): ranked eviction when
                // configured, LRU otherwise.
                let victims = self.enforce_pressure().await;
                self.record_warm(&key, &source, quality, &final_path, size as i64, &victims)
                    .await;
            }
            Err(msg) => {
                // ffmpeg failed or timed out: drop any partial temp artifact.
                let _ = tokio::fs::remove_file(&tmp).await;
                self.fail_job(&key, &entry, msg);
            }
        }
    }

    fn fail_job(self: &Arc<Self>, key: &str, entry: &Arc<Entry>, msg: String) {
        entry.set_status(Status::Failed(msg));
        // Remove unless a newer job replaced this entry.
        let mut entries = self.entries.lock().unwrap();
        if entries
            .get(key)
            .is_some_and(|e| Arc::ptr_eq(e, entry))
        {
            entries.remove(key);
        }
    }

    /// Refcounted LRU eviction: least-recently-accessed Ready entries with
    /// refcount 0 are deleted until the total size fits `threshold`.
    /// In-flight and actively-served files are never touched.
    ///
    /// Returns the evicted `(key, path)` pairs so the caller can mirror the
    /// deletion in the artifact registry (Decision 2). Registry-less caches
    /// simply ignore the return value.
    fn enforce_lru(&self, threshold: u64) -> Vec<(String, PathBuf)> {
        let victims: Vec<(String, PathBuf)> = {
            let entries = self.entries.lock().unwrap();
            let mut total: u64 = 0;
            let mut candidates: Vec<(u64, String, PathBuf, u64, Arc<Entry>)> = Vec::new();
            for (key, entry) in entries.iter() {
                let inner = entry.state.lock().unwrap();
                if let Status::Ready { path, size } = &inner.status {
                    total += size;
                    if inner.refcount == 0 {
                        candidates.push((
                            entry.last_access_ms.load(Ordering::Relaxed),
                            key.clone(),
                            path.clone(),
                            *size,
                            Arc::clone(entry),
                        ));
                    }
                }
            }
            if total <= threshold {
                return Vec::new();
            }
            // LRU: least recently accessed first.
            candidates.sort_by_key(|(la, ..)| *la);
            let mut victims = Vec::new();
            for (_, key, path, size, entry) in candidates {
                if total <= threshold {
                    break;
                }
                if !entry.mark_evicting() {
                    continue; // claimed since the scan
                }
                total = total.saturating_sub(size);
                victims.push((key, path));
            }
            victims
        };
        for (key, path) in &victims {
            if let Err(e) = std::fs::remove_file(path) {
                tracing::warn!(error = %e, path = %path.display(), "cache eviction delete failed");
            }
            self.entries.lock().unwrap().remove(key);
        }
        victims
    }

    /// Legacy cap enforcement at 100% of `max_bytes` (constructor
    /// adoption-time cleanup and the registry-less fallback).
    fn enforce_limit(&self) -> Vec<(String, PathBuf)> {
        self.enforce_lru(self.max_bytes)
    }

    /// Pressure enforcement on cache activity (job completions, startup):
    /// the **disk-headroom guard** (change: cache-headroom-guard) runs
    /// first and is NOT subject to the degraded freeze — a full disk makes
    /// SQLite unwritable and kills every surface, degraded mode included;
    /// then the byte-watermark ranked eviction (change:
    /// degraded-mode-caching, task 4.2). The guard's victims are deleted
    /// before the watermark pass snapshots, so the merged lists never
    /// overlap.
    pub async fn enforce_pressure(&self) -> Vec<(String, PathBuf)> {
        let mut victims = self.enforce_disk_guard().await;
        victims.extend(self.enforce_watermark().await);
        victims
    }

    /// Disk-headroom guard (change: cache-headroom-guard, design
    /// Decisions 1/3): when the cache filesystem's free space drops below
    /// the configured reserve, evict (ranked, plain LRU without
    /// registry+retention) until projected free space is back above the
    /// reserve — i.e. until cache bytes dropped by at least
    /// `reserve - free`. Best-effort against pins: whatever cannot be
    /// evicted is retried on the next cache activity (a request never
    /// fails because of the guard). Probe failure is fail-open (guard
    /// skipped this round; the byte cap still applies).
    async fn enforce_disk_guard(&self) -> Vec<(String, PathBuf)> {
        if self.disk_reserve_bytes == 0 {
            return Vec::new();
        }
        let free = match (self.free_probe)(&self.dir) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "cache disk guard: free-space probe failed; guard skipped this round"
                );
                return Vec::new();
            }
        };
        if free >= self.disk_reserve_bytes {
            return Vec::new();
        }
        let total = self.total_size();
        if total == 0 {
            return Vec::new();
        }
        let shortfall = self.disk_reserve_bytes - free;
        // Evict down to (total - shortfall): projected free back at/above reserve.
        let stop_total = total.saturating_sub(shortfall);
        tracing::info!(
            free,
            reserve = self.disk_reserve_bytes,
            shortfall,
            total,
            stop_total,
            "cache disk guard: free space below reserve; evicting"
        );
        if let (Some(pool), Some((cache_cfg, seq_cfg))) =
            (self.registry.clone(), self.retention.clone())
        {
            self.evict_ranked(pool, &cache_cfg, &seq_cfg, stop_total).await
        } else {
            self.enforce_lru(stop_total)
        }
    }

    /// Byte-watermark pressure eviction (change: degraded-mode-caching,
    /// task 4.2, design Decision 5): when warm bytes exceed the
    /// **watermark** (percent of `max_bytes`), evict **ascending retention
    /// score** until back under the watermark — the gap between watermark
    /// and cap is the hysteresis that prevents boundary flapping.
    ///
    /// Subject to the degraded freeze (task 5.2, design Decision 6): while
    /// any of the cache's roots is Degraded the cached set is the life
    /// raft — evicting during an outage amputates degraded-mode coverage.
    /// Pressure re-triggers on recovery (the next job completion). The
    /// disk guard in [`StreamCache::enforce_pressure`] is NOT frozen —
    /// see change cache-headroom-guard.
    async fn enforce_watermark(&self) -> Vec<(String, PathBuf)> {
        if self
            .freeze_roots
            .iter()
            .any(|r| crate::indexer::root_health(r).state == crate::indexer::RootHealth::Degraded)
        {
            return Vec::new();
        }
        let threshold = self.max_bytes.saturating_mul(self.watermark_pct as u64) / 100;
        let (Some(pool), Some((cache_cfg, seq_cfg))) =
            (self.registry.clone(), self.retention.clone())
        else {
            return self.enforce_lru(threshold);
        };
        self.evict_ranked(pool, &cache_cfg, &seq_cfg, threshold).await
    }

    /// Shared ranked-eviction machinery (task 4.2): evict unpinned,
    /// unqueued track groups in **ascending retention score** order
    /// (ties: larger track first, then id) until Ready bytes are at or
    /// under `stop_total`.
    ///
    /// - **Per-track granularity:** a track's artifacts leave as a unit
    ///   (all-or-nothing marking; a claim slipping in mid-group restores
    ///   the already-marked members).
    /// - **Hard pins:** any user's queue membership, a live serve refcount,
    ///   or an in-flight job pins the whole track regardless of score.
    /// - **Fallback:** on any DB failure, plain LRU at the same stop point.
    ///
    /// Returns the evicted `(key, path)` pairs for registry mirroring.
    async fn evict_ranked(
        &self,
        pool: SqlitePool,
        cache_cfg: &crate::config::CacheConfig,
        seq_cfg: &crate::config::SequencerConfig,
        stop_total: u64,
    ) -> Vec<(String, PathBuf)> {
        // Queue membership pins: any user, any state (playing/upcoming).
        let queued: HashSet<String> =
            match sqlx::query_as::<_, (String,)>("SELECT DISTINCT track_id FROM queue_items")
                .fetch_all(&pool)
                .await
            {
                Ok(rows) => rows.into_iter().map(|(id,)| id).collect(),
                Err(e) => {
                    tracing::warn!(error = %e, "eviction: queue-pin query failed; LRU fallback");
                    return self.enforce_lru(stop_total);
                }
            };

        // Snapshot: total bytes + unpinned track groups (sync, entries lock).
        struct Group {
            id: String,
            bytes: u64,
            members: Vec<(String, PathBuf, u64, Arc<Entry>)>,
        }
        let mut total: u64 = 0;
        let mut groups: HashMap<String, Group> = HashMap::new();
        let mut pinned: HashSet<String> = HashSet::new();
        {
            let entries = self.entries.lock().unwrap();
            for (key, entry) in entries.iter() {
                // Unparseable (foreign) keys form their own group; they
                // score 0 and yield first under real pressure.
                let gid = crate::warmcache::parse_key(key)
                    .map(|(t, _, _)| t)
                    .unwrap_or_else(|| key.clone());
                let inner = entry.state.lock().unwrap();
                match &inner.status {
                    Status::Ready { path, size } => {
                        total += *size;
                        if inner.refcount > 0 {
                            // Live serve: pins the whole track.
                            pinned.insert(gid);
                        } else {
                            let g = groups.entry(gid.clone()).or_insert_with(|| Group {
                                id: gid.clone(),
                                bytes: 0,
                                members: Vec::new(),
                            });
                            g.bytes += *size;
                            g.members
                                .push((key.clone(), path.clone(), *size, Arc::clone(entry)));
                        }
                    }
                    // Pending (in-flight) or transient: pins the track.
                    _ => {
                        pinned.insert(gid);
                    }
                }
            }
        }
        if total <= stop_total {
            return Vec::new();
        }
        groups.retain(|gid, _| !pinned.contains(gid) && !queued.contains(gid));
        let mut candidates: Vec<Group> = groups.into_values().collect();
        if candidates.is_empty() {
            return Vec::new(); // everything pinned
        }

        // Score (async, lock-free).
        let ids: Vec<String> = candidates.iter().map(|g| g.id.clone()).collect();
        let params =
            crate::retention::ScoreParams::new(&cache_cfg, &seq_cfg, crate::auth::now_ms_public());
        let scores = match crate::retention::score_tracks(&pool, &ids, &params).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "eviction: scoring failed; LRU fallback");
                return self.enforce_lru(stop_total);
            }
        };
        let score_of: HashMap<String, f64> =
            scores.into_iter().map(|s| (s.track_id, s.score)).collect();

        // Ascending score; ties: larger track first, then id.
        candidates.sort_by(|a, b| {
            let sa = score_of.get(&a.id).copied().unwrap_or(0.0);
            let sb = score_of.get(&b.id).copied().unwrap_or(0.0);
            sa.partial_cmp(&sb)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.bytes.cmp(&a.bytes))
                .then(a.id.cmp(&b.id))
        });

        // Evict groups until back under the stop point. All-or-nothing
        // marking: a claim slipping in mid-group restores the members
        // already marked (the track leaves as a unit or not at all).
        let mut victims: Vec<(String, PathBuf)> = Vec::new();
        let mut remaining = total;
        'outer: for g in &candidates {
            if remaining <= stop_total {
                break;
            }
            let mut marked: Vec<(String, PathBuf, u64, Arc<Entry>)> = Vec::new();
            for (key, path, size, entry) in &g.members {
                if entry.mark_evicting() {
                    marked.push((key.clone(), path.clone(), *size, Arc::clone(entry)));
                } else {
                    for (_, p, s, e) in marked {
                        e.set_status(Status::Ready { path: p, size: s });
                    }
                    continue 'outer;
                }
            }
            remaining = remaining.saturating_sub(g.bytes);
            victims.extend(marked.into_iter().map(|(k, p, _, _)| (k, p)));
        }

        // Apply outside the entries lock (never held across fs I/O).
        for (key, path) in &victims {
            if let Err(e) = std::fs::remove_file(path) {
                tracing::warn!(error = %e, path = %path.display(), "cache eviction delete failed");
            }
            self.entries.lock().unwrap().remove(key);
        }
        if !victims.is_empty() {
            tracing::info!(
                victims = victims.len(),
                remaining,
                stop_total,
                "ranked eviction: warm set back under the stop point"
            );
        }
        victims
    }

    /// Registry maintenance for a completed warm job (Decision 2): delete
    /// rows for keys this job's limit enforcement just evicted, then insert
    /// the fresh artifact row. Best-effort throughout — registry drift is
    /// repaired by startup reconciliation and never by failing playback.
    async fn record_warm(
        self: &Arc<Self>,
        key: &str,
        source: &SourceChoice,
        quality: u32,
        path: &Path,
        size: i64,
        evicted: &[(String, PathBuf)],
    ) {
        let Some(pool) = self.registry.clone() else {
            return;
        };
        if !evicted.is_empty() {
            let keys: Vec<String> = evicted.iter().map(|(k, _)| k.clone()).collect();
            if let Err(e) = crate::warmcache::delete_artifacts(&pool, &keys).await {
                tracing::warn!(error = %e, "cache artifact registry cleanup failed");
            }
        }
        let row = crate::warmcache::ArtifactRow {
            cache_key: key.to_string(),
            track_id: source.info.track_id.clone(),
            quality: quality as i64,
            source_version: source.source_version.clone(),
            size_bytes: size,
            path: path.to_string_lossy().to_string(),
            warmed_at: crate::warmcache::now_ms(),
            last_served_at: None,
        };
        if let Err(e) = crate::warmcache::insert_artifact(&pool, &row).await {
            tracing::warn!(error = %e, key = %key, "cache artifact registry insert failed");
        }
    }

    /// Best-effort registry freshness note on a serve (Decision 2):
    /// `last_served_at` is operator-facing information, never policy —
    /// a failed update is logged at debug and never affects the stream.
    pub async fn note_served(&self, key: &str) {
        let Some(pool) = self.registry.clone() else {
            return;
        };
        if let Err(e) = crate::warmcache::update_last_served(&pool, key, crate::warmcache::now_ms()).await
        {
            tracing::debug!(error = %e, "artifact registry serve note failed");
        }
    }

    /// Startup reconciliation (Decision 2): make the registry mirror the
    /// disk exactly.
    /// - unregistered artifact files are **adopted** (track/version parsed
    ///   from the key, size and warmed_at from the filesystem);
    /// - registry rows whose artifact file is gone are **dropped**;
    /// - files whose track left the catalog (FK rejection) are **orphans**:
    ///   the key is track-scoped, so they can never be served again and are
    ///   removed. Foreign (unparseable) files are left alone — the
    ///   constructor already ignores them.
    /// Best-effort: every step logs and continues; no registry is a no-op.
    pub async fn reconcile_registry(self: &Arc<Self>) {
        let Some(pool) = self.registry.clone() else {
            return;
        };
        // Disk truth: parseable artifact files keyed by cache key.
        let mut on_disk: HashMap<String, (PathBuf, u64, i64)> = HashMap::new();
        let read = std::fs::read_dir(&self.dir).map_err(|e| {
            tracing::warn!(error = %e, "registry reconcile: cache dir unreadable");
        });
        let Ok(read) = read else {
            return;
        };
        for entry in read.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(stem) = name.strip_suffix(&format!(".{}", self.ext)) else {
                continue; // foreign name: the constructor ignores these too
            };
            if stem.is_empty() || crate::warmcache::parse_key(stem).is_none() {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or_default();
            on_disk.insert(stem.to_string(), (path, meta.len(), mtime_ms));
        }
        // Registry truth.
        let rows: Vec<(String,)> = match sqlx::query_as("SELECT cache_key FROM cache_artifacts")
            .fetch_all(&pool)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "registry reconcile: query failed");
                return;
            }
        };
        let registered: HashSet<String> = rows.into_iter().map(|(k,)| k).collect();
        let dead: Vec<String> = registered
            .iter()
            .filter(|k| !on_disk.contains_key(*k))
            .cloned()
            .collect();
        if !dead.is_empty() {
            match crate::warmcache::delete_artifacts(&pool, &dead).await {
                Ok(n) => tracing::info!(
                    dropped = n,
                    "registry reconcile: dropped rows whose artifact is gone"
                ),
                Err(e) => tracing::warn!(error = %e, "registry reconcile: drop failed"),
            }
        }
        // Adopt unregistered files.
        let mut adopted = 0usize;
        let mut orphans = 0usize;
        for (key, (path, size, mtime_ms)) in &on_disk {
            if registered.contains(key) {
                continue;
            }
            let Some((track, quality, version)) = crate::warmcache::parse_key(key) else {
                continue;
            };
            let row = crate::warmcache::ArtifactRow {
                cache_key: key.clone(),
                track_id: track,
                quality: quality as i64,
                source_version: version,
                size_bytes: *size as i64,
                path: path.to_string_lossy().to_string(),
                warmed_at: *mtime_ms,
                last_served_at: None,
            };
            match crate::warmcache::insert_artifact(&pool, &row).await {
                Ok(()) => adopted += 1,
                Err(e) if e.to_string().contains("FOREIGN KEY") => {
                    // Orphaned artifact: its track left the catalog.
                    let _ = std::fs::remove_file(path);
                    orphans += 1;
                    tracing::warn!(
                        path = %path.display(),
                        "registry reconcile: removed orphaned artifact (track gone)"
                    );
                }
                Err(e) => {
                    tracing::warn!(error = %e, key = %key, "registry reconcile: adopt failed");
                }
            }
        }
        if adopted > 0 || orphans > 0 || !dead.is_empty() {
            tracing::info!(
                adopted,
                orphans_removed = orphans,
                dead_rows_dropped = dead.len(),
                "registry reconcile complete"
            );
        }
    }

    // -------------------------------------------------- test support

    #[cfg(test)]
    fn insert_ready_entry(&self, key: &str, path: PathBuf, size: u64, last_access_ms: u64) {
        let e = Entry::ready(path, size);
        e.last_access_ms.store(last_access_ms, Ordering::Relaxed);
        self.entries.lock().unwrap().insert(key.to_string(), e);
    }

    #[cfg(test)]
    fn claim_for_test(&self, key: &str) -> Option<ServeTicket> {
        let entries = self.entries.lock().unwrap();
        let entry = entries.get(key)?;
        entry.claim()?;
        Some(ServeTicket::new(entry))
    }

    /// Total Ready bytes across all entries (LRU timestamp ordering
    /// input for eviction; also the disk guard's starting point).
    fn total_size(&self) -> u64 {
        let entries = self.entries.lock().unwrap();
        let mut total = 0;
        for entry in entries.values() {
            let inner = entry.state.lock().unwrap();
            if let Status::Ready { size, .. } = &inner.status {
                total += size;
            }
        }
        total
    }

    #[cfg(test)]
    fn is_ready(&self, key: &str) -> bool {
        let entries = self.entries.lock().unwrap();
        matches!(
            entries.get(key).map(|e| e.status()),
            Some(Status::Ready { .. })
        )
    }
}

/// ffmpeg whole-file (or segment-window) transcode with a hard timeout:
/// on expiry the child is killed (tokio `kill_on_drop` default) so a hung
/// encoder can never leak a concurrency permit (task 5.4).
/// `segment` (start_ms, end_ms) input-seeks a cue segment of a shared
/// album file (change: cue-segment-tracks): `-ss` before `-i` rides the
/// FLAC seek table to the window start (ffmpeg discards decoded samples
/// until the exact target), and `-t` bounds the output to the segment
/// length — input `-ss` resets timestamps, so an output `-to` would
/// measure from the seek point, not the file.
async fn transcode_ffmpeg(
    src: &Path,
    quality: u32,
    encoder: &str,
    tmp: &Path,
    timeout_secs: u64,
    segment: Option<(i64, i64)>,
) -> Result<(), String> {
    let src = src
        .to_str()
        .ok_or_else(|| format!("source path is not valid UTF-8: {}", src.display()))?;
    let tmp = tmp
        .to_str()
        .ok_or_else(|| format!("temp path is not valid UTF-8: {}", tmp.display()))?;
    // Encoder ceiling: libopus streams cap at 256 kbps — the top default
    // rung matches it exactly; the clamp is belt-and-braces for
    // operator-configured rungs above the encoder maximum.
    let bitrate_k = quality.min(encoder_max_kbps(encoder).unwrap_or(u32::MAX));
    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if let Some((start_ms, _)) = segment {
        cmd.arg("-ss").arg(format!("{:.3}", start_ms as f64 / 1000.0));
    }
    cmd.args(["-i", src, "-vn", "-map", "0:a:0", "-c:a", encoder, "-b:a"]);
    cmd.arg(format!("{bitrate_k}k"));
    if let Some((start_ms, end_ms)) = segment {
        cmd.arg("-t").arg(format!("{:.3}", (end_ms - start_ms) as f64 / 1000.0));
    }
    cmd.arg(tmp);
    let out = match tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        cmd.output(),
    )
    .await
    {
        Ok(res) => res.map_err(|e| format!("ffmpeg failed to run: {e}"))?,
        Err(_) => {
            return Err(format!(
                "ffmpeg transcoding timed out after {timeout_secs}s (process killed)"
            ))
        }
    };
    if out.status.success() {
        Ok(())
    } else {
        // Clear, bounded error context: source, rung, and ffmpeg's stderr.
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stderr: String = stderr.chars().take(400).collect();
        Err(format!(
            "ffmpeg transcoding failed for {src} at {bitrate_k}k: {}",
            stderr.trim()
        ))
    }
}

/// Practical max bitrate (kbps) per ffmpeg encoder name.
fn encoder_max_kbps(encoder: &str) -> Option<u32> {
    match encoder {
        "libopus" => Some(256),
        _ => None,
    }
}

// ---------------------------------------------------------------- handler

#[derive(Deserialize)]
pub struct StreamQuery {
    /// Manual parse: an unparseable or unknown rung falls back to the
    /// default (Decision 5 / spec "unknown quality falls back safely").
    quality: Option<String>,
}

fn error_response(status: StatusCode, message: &str) -> Response {
    let mut res = (
        status,
        Json(serde_json::json!({ "error": message })),
    )
        .into_response();
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// `GET /api/stream/{trackId}?quality=...` — Decision 14 streaming surface.
pub async fn stream_handler(
    State(state): State<crate::AppState>,
    user: AuthUser,
    AxumPath(track_id): AxumPath<String>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    // Per-user stream rate limit (Decision 14: 60/min).
    if !state
        .stream_limiter
        .allow(&format!("stream|{}", user.0.id))
    {
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "stream rate limit exceeded",
        );
    }
    let range_header = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok());
    match serve(&state, &track_id, q.quality.as_deref(), range_header).await {
        Ok(res) => {
            let mut res = res;
            res.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Err(StreamError::NotFound(msg)) => error_response(StatusCode::NOT_FOUND, &msg),
        Err(e @ StreamError::Unavailable(_)) => {
            // Retryable by contract (Decision 1): clients skip and advance.
            tracing::warn!(error = %e, track_id, "stream source unreachable");
            error_response(StatusCode::SERVICE_UNAVAILABLE, &e.to_string())
        }
        Err(e @ StreamError::Transcode(_)) => {
            tracing::warn!(error = %e, track_id, "stream transcode failed");
            error_response(StatusCode::BAD_GATEWAY, &e.to_string())
        }
        Err(e @ StreamError::Internal(_)) => {
            tracing::error!(error = %e, track_id, "stream failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "stream failed")
        }
    }
}

/// Range decision for a `bytes=` header (task 5.3).
enum RangeDecision {
    /// No header / multi-range / malformed: serve the full artifact (200).
    Full,
    /// A satisfiable single range (start, end inclusive).
    Range(u64, u64),
    /// Syntactically valid but unsatisfiable (416).
    Unsatisfiable,
}

fn decide_range(header: Option<&str>, total: u64) -> RangeDecision {
    let Some(header) = header else {
        return RangeDecision::Full;
    };
    // MVP: only the `bytes=` unit is handled; anything else is ignored
    // (full 200), which clients tolerate.
    let Some(spec) = header.strip_prefix("bytes=") else {
        return RangeDecision::Full;
    };
    if spec.contains(',') {
        return RangeDecision::Full; // multi-range: serve full (MVP)
    }
    if total == 0 {
        return RangeDecision::Unsatisfiable;
    }
    if let Some(suffix) = spec.strip_prefix('-') {
        // bytes=-N: the last N bytes.
        match suffix.parse::<u64>() {
            Ok(0) => RangeDecision::Full, // zero-length suffix: ignore
            Ok(n) => {
                let start = total.saturating_sub(n);
                RangeDecision::Range(start, total - 1)
            }
            Err(_) => RangeDecision::Full, // malformed: ignore
        }
    } else {
        match spec.split_once('-') {
            Some((s, e)) => {
                let Ok(start) = s.parse::<u64>() else {
                    return RangeDecision::Full;
                };
                if start >= total {
                    return RangeDecision::Unsatisfiable;
                }
                let end = if e.trim().is_empty() {
                    total - 1 // bytes=N-: open-ended
                } else {
                    match e.parse::<u64>() {
                        Ok(v) => v.min(total - 1), // clamp past EOF
                        Err(_) => return RangeDecision::Full,
                    }
                };
                if end < start {
                    return RangeDecision::Full; // inverted: ignore
                }
                RangeDecision::Range(start, end)
            }
            None => RangeDecision::Full,
        }
    }
}

async fn serve(
    state: &crate::AppState,
    track_id: &str,
    quality_param: Option<&str>,
    range_header: Option<&str>,
) -> Result<Response, StreamError> {
    // Active track only (tombstoned ids never dangle: the queue lists
    // active tracks; a stale client refetches).
    let active: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM logical_tracks WHERE id = ? AND merged_into_id IS NULL",
    )
    .bind(track_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|e| StreamError::Internal(format!("track lookup: {e}")))?;
    if active.is_none() {
        return Err(StreamError::NotFound(format!(
            "unknown or merged track {track_id}"
        )));
    }

    // Preferred playable source (Decision 3 order), segment-aware:
    // segment tracks resolve to their shared album file + offsets
    // (change: cue-segment-tracks).
    let source = resolve_playback_choice(&state.pool, &state.local_roots, track_id)
        .await
        .ok_or_else(|| {
            StreamError::NotFound(format!("track {track_id} has no playable source"))
        })?;

    // Quality: known rung → that rung; unknown/absent → default.
    let quality = state
        .config
        .quality
        .select_level(quality_param.and_then(|s| s.parse().ok()));
    // The cache key is computable from **catalog data alone** (Decision 1):
    // `source_version` is a SHA-256 over DB fields, so key resolution never
    // touches the mount.
    let version = source.source_version.clone();
    let key = StreamCache::key(track_id, quality, &version);

    // Cache-first: a Ready artifact serves immediately — no source access,
    // Range semantics unchanged. During an outage this is the normal path
    // for the warmed default rung. Strict rung semantics (Decision 1): a
    // cached artifact at a *different* rung never substitutes — the sole
    // exception is the outage fallback below, which serves a LOWER rung
    // when the requested one misses and the source is unreachable
    // (change: degraded-rung-fallback).
    if let Some((ticket, path, size)) = state.stream_cache.try_claim_ready(&key) {
        state.stream_cache.note_served(&key).await;
        return serve_artifact(state, ticket, path, size, range_header).await;
    }

    // Miss: only a reachable source can produce an artifact. An unreachable
    // source is transient (library root offline) → retryable 503, never 404:
    // the track is known to the system, the source is just absent right now.
    // The reachability stat runs via tokio::fs (blocking pool), bounded by
    // REACHABILITY_STAT_TIMEOUT: a synchronous stat on a worker parks it in
    // an uninterruptible mount wait and takes the whole request path down
    // during an outage (drill round 1), and an unbounded async stat parks
    // *this request* for the mount's soft timeout — minutes — before the 503
    // (round 3: the player appeared stuck on an unwarmed track). Fail fast,
    // retryably; never hang.
    let reachable = match tokio::time::timeout(
        REACHABILITY_STAT_TIMEOUT,
        tokio::fs::metadata(&source.abs_path),
    )
    .await
    {
        Ok(Ok(meta)) => meta.is_file(),
        // Genuinely gone (ENOENT): the file was deleted/renamed — plain
        // 503, no marking.
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => false,
        // Timeout or other IO error: the mount itself is failing —
        // stronger evidence than this one track (task-5.2 drill round 4).
        // Flip the root degraded so planning switches to the cached set
        // on the next refill.
        _ => {
            crate::indexer::mark_root_degraded_now(
                std::path::Path::new(&source.info.root_path),
                "stream source unreachable",
            );
            false
        }
    };
    if !reachable {
        // Outage rung fallback (change: degraded-rung-fallback): the
        // requested rung has no artifact and the source is unreachable —
        // but a Ready artifact at a LOWER rung can still play. Scan the
        // configured ladder below the requested rung, descending; the
        // first Ready artifact wins (highest lower rung). Playability
        // beats fidelity during an outage; upward substitution stays
        // forbidden — a client that measured scarcity must never receive
        // a stream that could stutter (audio-delivery spec).
        for &rung in state.config.quality.levels.iter().rev() {
            if rung >= quality {
                continue;
            }
            let fb_key = StreamCache::key(track_id, rung, &source.source_version);
            if let Some((ticket, path, size)) = state.stream_cache.try_claim_ready(&fb_key) {
                tracing::info!(
                    track_id,
                    requested_rung = quality,
                    served_rung = rung,
                    "stream served lower rung during outage"
                );
                state.stream_cache.note_served(&fb_key).await;
                return serve_artifact(state, ticket, path, size, range_header).await;
            }
        }
        return Err(StreamError::Unavailable(format!(
            "source unreachable for track {track_id}: {}",
            source.abs_path.display()
        )));
    }

    let (ticket, path, size) = state
        .stream_cache
        .get_or_transcode(&key, &source, quality)
        .await?;

    // Registry freshness (Decision 2): best-effort, never fails a stream.
    state.stream_cache.note_served(&key).await;

    serve_artifact(state, ticket, path, size, range_header).await
}

/// Range/seek decision + response assembly for a claimed artifact — shared
/// by the cache-first hit path and the on-demand transcode path, so wire
/// semantics are identical on both (Decision 1).
async fn serve_artifact(
    state: &crate::AppState,
    ticket: ServeTicket,
    path: PathBuf,
    size: u64,
    range_header: Option<&str>,
) -> Result<Response, StreamError> {
    // Range/seek (task 5.3): single `bytes=` ranges → 206 with exact
    // Content-Range; unsatisfiable → 416; anything else → full 200. A
    // range request that arrived during production already waited on the
    // in-flight job (single-flight).
    let (status, start, length, content_range) = match decide_range(range_header, size) {
        RangeDecision::Full => (StatusCode::OK, 0u64, size, None),
        RangeDecision::Range(start, end) => (
            StatusCode::PARTIAL_CONTENT,
            start,
            end - start + 1,
            Some(format!("bytes {start}-{end}/{size}")),
        ),
        RangeDecision::Unsatisfiable => {
            let mut res = error_response(
                StatusCode::RANGE_NOT_SATISFIABLE,
                &format!("range unsatisfiable for {size}-byte artifact"),
            );
            res.headers_mut().insert(
                axum::http::header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{size}")).unwrap(),
            );
            res.headers_mut()
                .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            return Ok(res);
        }
    };

    let mut file = tokio::fs::File::open(&path)
        .await
        .map_err(|e| StreamError::Internal(format!("cache open failed: {e}")))?;
    if start > 0 {
        use tokio::io::SeekFrom;
        file.seek(SeekFrom::Start(start))
            .await
            .map_err(|e| StreamError::Internal(format!("cache seek failed: {e}")))?;
    }
    let reader = ReaderStream::new(file.take(length)).map(|r| r.map(axum::body::Bytes::from));
    let body = Body::from_stream(Guarded {
        inner: reader,
        _ticket: ticket,
    });

    let content_type = match state.config.quality.container.as_str() {
        "mp4" => "audio/mp4",
        _ => "audio/ogg",
    };
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_str(content_type).unwrap());
    headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some(cr) = content_range {
        headers.insert(
            axum::http::header::CONTENT_RANGE,
            HeaderValue::from_str(&cr).unwrap(),
        );
    }
    let mut res = (status, body).into_response();
    res.headers_mut().extend(headers);
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    // ------------------------------------------------ pure-unit: eviction

    #[test]
    fn eviction_is_lru_and_protects_active_streams() {
        let dir = std::env::temp_dir().join(format!("locast-evict-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Cap = 100 bytes; three 40-byte artifacts.
        let cache = StreamCache::new(&dir, 100, 2, "opus", "ogg", 600).unwrap();
        let paths: Vec<PathBuf> = (0..3)
            .map(|i| {
                let p = dir.join(format!("k{i}.ogg"));
                std::fs::write(&p, vec![0u8; 40]).unwrap();
                p
            })
            .collect();
        // k0 oldest, k2 newest; claim k1 (active stream).
        cache.insert_ready_entry("k0", paths[0].clone(), 40, 100);
        cache.insert_ready_entry("k1", paths[1].clone(), 40, 200);
        cache.insert_ready_entry("k2", paths[2].clone(), 40, 300);
        let active = cache.claim_for_test("k1").unwrap();

        cache.enforce_limit();

        // Total 120 > 100: evict LRU among unprotected → k0 goes; k1 is
        // protected by its live ticket; k2 survives (80 ≤ 100 after k0).
        assert!(!paths[0].exists(), "LRU victim deleted");
        assert!(paths[1].exists(), "active stream protected");
        assert!(paths[2].exists(), "newest survives");
        assert_eq!(cache.entry_count(), 2);
        assert_eq!(cache.total_size(), 80);
        drop(active);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn eviction_stops_when_all_candidates_are_protected() {
        let dir = std::env::temp_dir().join(format!("locast-evict2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = StreamCache::new(&dir, 10, 2, "opus", "ogg", 600).unwrap();
        let p = dir.join("only.ogg");
        std::fs::write(&p, vec![0u8; 50]).unwrap();
        cache.insert_ready_entry("only", p.clone(), 50, 100);
        let _active = cache.claim_for_test("only").unwrap();

        cache.enforce_limit(); // over cap, but the only entry is active

        assert!(p.exists(), "never delete an active stream");
        assert_eq!(cache.entry_count(), 1);
        drop(_active);
        std::fs::remove_dir_all(&dir).ok();
    }

    // ------------------------------------------------ ranked eviction

    /// Fixture for ranked eviction (task 4.2): registry + watermark +
    /// retention config over a temp cache dir. Track ids are plain
    /// strings — the cache-key grammar accepts any non-empty track
    /// segment, and the scorer treats unknown ids as 0.
    async fn ranked_fixture(
        max_bytes: u64,
        watermark: u32,
    ) -> (PathBuf, SqlitePool, Arc<StreamCache>, String) {
        let dir = std::env::temp_dir().join(format!("locast-ranked-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("e.db").to_str().unwrap())
            .await
            .unwrap();
        let user = crate::auth::create_user(&pool, "evict-user", "user")
            .await
            .unwrap();
        let cfg = crate::config::Config::default();
        let cache = Arc::new(
            StreamCache::new(&dir, max_bytes, 2, "opus", "ogg", 600)
                .unwrap()
                .with_registry(pool.clone())
                .with_watermark(watermark)
                .with_retention(cfg.cache, cfg.sequencer),
        );
        (dir, pool, cache, user)
    }

    /// Seed one track's catalog signal: library addition `age_days` ago
    /// plus `completed` fresh completed plays. No registry rows — the
    /// grace floor keys off `warmed_at` and must not interfere here.
    async fn seed_score_track(
        pool: &SqlitePool,
        user: &str,
        track: &str,
        age_days: i64,
        completed: usize,
    ) {
        let now = crate::auth::now_ms_public();
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, genre, created_at, updated_at) \
             VALUES (?, 'A', 'Al', 'T', 'Rock', 0, 0)",
        )
        .bind(track)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO file_sources (id, track_id, root_path, rel_path, format, encoding, \
             bitrate, size_bytes, mtime, fingerprint, duration_ms, added_at) \
             VALUES (?, ?, '/r', ?, 'flac', 'flac', 0, 1000, 0, 'fp', 60000, ?)",
        )
        .bind(format!("src-{track}"))
        .bind(track)
        .bind(format!("f-{track}.flac")) // unique per (root_path, rel_path)
        .bind(now - age_days * 86_400_000)
        .execute(pool)
        .await
        .unwrap();
        for _ in 0..completed {
            sqlx::query(
                "INSERT INTO play_history (id, user_id, track_id, kind, event_ts) \
                 VALUES (?, ?, ?, 'completed', ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(user)
            .bind(track)
            .bind(now)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    /// Seed a Ready artifact (file + entry) for `track` at `rung`.
    fn seed_artifact(cache: &StreamCache, dir: &Path, track: &str, rung: u32, size: u64) -> PathBuf {
        let key = StreamCache::key(track, rung, &"ab".repeat(32));
        let p = dir.join(format!("{key}.ogg"));
        std::fs::write(&p, vec![0u8; size as usize]).unwrap();
        cache.insert_ready_entry(&key, p.clone(), size, 100);
        p
    }

    #[tokio::test]
    async fn ranked_eviction_follows_scores_and_stops_at_watermark() {
        // Cap 1000, watermark 90 ⇒ threshold 900. Three 400B tracks,
        // total 1200. Scores: cold (400d, no history) ≈ 0.05 < hot (3
        // fresh completions) ≈ 0.6 < fresh (1d) ≈ 0.99.
        let (dir, pool, cache, user) = ranked_fixture(1000, 90).await;
        seed_score_track(&pool, &user, "cold", 400, 0).await;
        seed_score_track(&pool, &user, "hot", 400, 3).await;
        seed_score_track(&pool, &user, "fresh", 1, 0).await;
        let cold = seed_artifact(&cache, &dir, "cold", 192, 400);
        let hot = seed_artifact(&cache, &dir, "hot", 192, 400);
        let fresh = seed_artifact(&cache, &dir, "fresh", 192, 400);

        let victims = cache.enforce_pressure().await;
        assert_eq!(victims.len(), 1, "only the lowest score goes");
        assert!(!cold.exists(), "cold evicted");
        assert!(hot.exists() && fresh.exists(), "higher scores survive");
        assert_eq!(cache.total_size(), 800, "800 ≤ 900: stop, don't chase the cap");

        // Hysteresis: re-running under the watermark evicts nothing.
        assert!(cache.enforce_pressure().await.is_empty());
        assert!(hot.exists() && fresh.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn ranked_eviction_triggers_at_watermark_not_cap() {
        // Total 950: over the 90% watermark, under the 1000B cap. Legacy
        // LRU-at-cap would idle; pressure eviction must act — and stop
        // with headroom below the watermark.
        let (dir, pool, cache, user) = ranked_fixture(1000, 90).await;
        seed_score_track(&pool, &user, "cold", 400, 0).await;
        seed_score_track(&pool, &user, "hot", 400, 3).await;
        seed_score_track(&pool, &user, "fresh", 1, 0).await;
        let cold = seed_artifact(&cache, &dir, "cold", 192, 100);
        let _hot = seed_artifact(&cache, &dir, "hot", 192, 400);
        let _fresh = seed_artifact(&cache, &dir, "fresh", 192, 450);

        let victims = cache.enforce_pressure().await;
        assert_eq!(victims.len(), 1);
        assert!(!cold.exists());
        assert_eq!(cache.total_size(), 850, "headroom under the watermark");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn ranked_eviction_pins_queued_streamed_and_inflight_tracks() {
        // Cap 500, watermark 90 ⇒ 450. The three coldest tracks are all
        // pinned (queue membership / live stream / in-flight job); the
        // mid-score victim is the only candidate.
        let (dir, pool, cache, user) = ranked_fixture(500, 90).await;
        for t in ["queued", "streamed", "inflight"] {
            seed_score_track(&pool, &user, t, 800, 0).await;
        }
        seed_score_track(&pool, &user, "victim", 100, 0).await;
        let q = seed_artifact(&cache, &dir, "queued", 192, 100);
        let s = seed_artifact(&cache, &dir, "streamed", 192, 100);
        let i = seed_artifact(&cache, &dir, "inflight", 192, 100);
        let v = seed_artifact(&cache, &dir, "victim", 192, 200);

        // Pin 1: queue membership (any user, upcoming).
        sqlx::query(
            "INSERT INTO queue_items (id, user_id, track_id, position, state, created_at) \
             VALUES (?, ?, 'queued', 1, 'upcoming', 0)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        // Pin 2: live serve refcount.
        let streamed_key = StreamCache::key("streamed", 192, &"ab".repeat(32));
        let _ticket = cache.claim_for_test(&streamed_key).expect("claim");
        // Pin 3: in-flight job — a Pending sibling on the same track.
        let pending_key = StreamCache::key("inflight", 64, &"ab".repeat(32));
        cache
            .entries
            .lock()
            .unwrap()
            .insert(pending_key, Entry::pending());

        let victims = cache.enforce_pressure().await;
        assert_eq!(victims.len(), 1, "only the unpinned candidate goes");
        assert!(!v.exists());
        assert!(
            q.exists() && s.exists() && i.exists(),
            "pins survive regardless of score"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn ranked_eviction_removes_track_artifacts_as_a_unit() {
        // Cap 800, watermark 90 ⇒ 720. A two-rung track (600B total,
        // cold) leaves as a unit; the hot 300B track survives.
        let (dir, pool, cache, user) = ranked_fixture(800, 90).await;
        seed_score_track(&pool, &user, "tworung", 400, 0).await;
        seed_score_track(&pool, &user, "hot", 400, 3).await;
        let a = seed_artifact(&cache, &dir, "tworung", 64, 300);
        let b = seed_artifact(&cache, &dir, "tworung", 192, 300);
        let hot = seed_artifact(&cache, &dir, "hot", 192, 300);

        let victims = cache.enforce_pressure().await;
        assert_eq!(victims.len(), 2, "both rungs leave together");
        assert!(!a.exists() && !b.exists());
        assert!(hot.exists());
        assert_eq!(cache.entry_count(), 1);
        assert_eq!(cache.total_size(), 300);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn ranked_eviction_tie_breaks_larger_first() {
        // Equal scores (same added_at, no history): the 400B track goes
        // before the 200B one — reclaim space faster.
        let (dir, pool, cache, user) = ranked_fixture(800, 90).await;
        seed_score_track(&pool, &user, "big", 400, 0).await;
        seed_score_track(&pool, &user, "small", 400, 0).await;
        seed_score_track(&pool, &user, "hot", 400, 3).await;
        let big = seed_artifact(&cache, &dir, "big", 192, 400);
        let small = seed_artifact(&cache, &dir, "small", 192, 200);
        let _hot = seed_artifact(&cache, &dir, "hot", 192, 300);

        // Total 900 > 720: evict big (400) ⇒ 500 ≤ 720, small stays.
        let victims = cache.enforce_pressure().await;
        assert_eq!(victims.len(), 1);
        assert!(!big.exists());
        assert!(small.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn eviction_freezes_while_a_root_is_degraded() {
        // task 5.2 (design Decision 6): eviction is the life raft during
        // an outage — frozen while any of the cache's roots is
        // Degraded, resumed on recovery.
        let dir = std::env::temp_dir().join(format!("locast-freeze-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("f.db").to_str().unwrap())
            .await
            .unwrap();
        let cache = std::sync::Arc::new(
            StreamCache::new(&dir, 100, 2, "opus", "ogg", 600)
                .unwrap()
                .with_registry(pool.clone())
                .with_watermark(50)
                .with_freeze_roots(vec![dir.join("music")]),
        );
        // Cap 100, watermark 50 ⇒ threshold 50; an 80B artifact is over.
        let p = seed_artifact(&cache, &dir, "cold", 192, 80);

        // Healthy: pressure evicts.
        assert_eq!(cache.enforce_pressure().await.len(), 1);
        assert!(!p.exists());

        // Degraded: frozen even over budget.
        seed_artifact(&cache, &dir, "cold", 192, 80);
        crate::indexer::set_health_for_test(&dir.join("music"), crate::indexer::RootHealth::Degraded);
        assert!(
            cache.enforce_pressure().await.is_empty(),
            "frozen: the cached set is the life raft"
        );
        assert!(p.exists());

        // Recovery: resumes.
        crate::indexer::set_health_for_test(&dir.join("music"), crate::indexer::RootHealth::Ok);
        assert_eq!(cache.enforce_pressure().await.len(), 1);
        assert!(!p.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    // ------------------------------------------------ disk headroom guard

    /// Cache with a disk reserve and a fake free-space probe (change:
    /// cache-headroom-guard, design Decision 2). The cap is huge so the
    /// guard is the only eviction trigger.
    fn guard_cache(dir: &Path, reserve: u64, free: u64) -> Arc<StreamCache> {
        Arc::new(
            StreamCache::new(dir, 1_000_000, 2, "opus", "ogg", 600)
                .unwrap()
                .with_disk_reserve(reserve)
                .with_free_space_probe(move |_| Ok(free)),
        )
    }

    /// Like `seed_artifact` but with an explicit LRU timestamp so
    /// guard/LRU victim order is deterministic.
    fn seed_artifact_at(
        cache: &StreamCache,
        dir: &Path,
        track: &str,
        rung: u32,
        size: u64,
        last_access: u64,
    ) -> PathBuf {
        let key = StreamCache::key(track, rung, &"ab".repeat(32));
        let p = dir.join(format!("{key}.ogg"));
        std::fs::write(&p, vec![0u8; size as usize]).unwrap();
        cache.insert_ready_entry(&key, p.clone(), size, last_access);
        p
    }

    #[tokio::test]
    async fn disk_guard_evicts_under_cap_by_lru_when_free_below_reserve() {
        // Reserve 1000, probe: 400 free ⇒ shortfall 600. Three 400B
        // tracks (total 1200) ⇒ stop at 600: the two coldest go.
        let dir = std::env::temp_dir().join(format!("locast-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = guard_cache(&dir, 1000, 400);
        seed_artifact_at(&cache, &dir, "cold", 192, 400, 100);
        seed_artifact_at(&cache, &dir, "mid", 256, 400, 200);
        let warm = seed_artifact_at(&cache, &dir, "warm", 192, 400, 300);

        let victims = cache.enforce_pressure().await;
        assert_eq!(victims.len(), 2, "evict down to total - shortfall");
        assert_eq!(cache.total_size(), 400, "stop at the guard's target");
        assert!(warm.exists(), "warmest survives");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn disk_guard_idle_when_free_at_or_above_reserve() {
        let dir = std::env::temp_dir().join(format!("locast-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = guard_cache(&dir, 1000, 5000);
        seed_artifact_at(&cache, &dir, "a", 192, 400, 100);
        assert!(cache.enforce_pressure().await.is_empty(), "guard idle above reserve");
        assert_eq!(cache.total_size(), 400);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn disk_guard_fires_while_root_degraded() {
        // Design Decision 3: a full disk makes SQLite unwritable and kills
        // every surface — the guard outranks the life-raft freeze (the
        // byte-watermark path stays frozen, over budget).
        let dir = std::env::temp_dir().join(format!("locast-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("g.db").to_str().unwrap())
            .await
            .unwrap();
        let cache = Arc::new(
            StreamCache::new(&dir, 100, 2, "opus", "ogg", 600)
                .unwrap()
                .with_registry(pool.clone())
                .with_watermark(50)
                .with_freeze_roots(vec![dir.join("music")])
                .with_disk_reserve(1000)
                .with_free_space_probe(|_| Ok(400)),
        );
        // 80B over the 50% watermark, yet the guard must still act.
        let p = seed_artifact(&cache, &dir, "cold", 192, 80);
        crate::indexer::set_health_for_test(
            &dir.join("music"),
            crate::indexer::RootHealth::Degraded,
        );
        let victims = cache.enforce_pressure().await;
        assert_eq!(victims.len(), 1, "guard fires; watermark stays frozen");
        assert!(!p.exists());
        crate::indexer::set_health_for_test(&dir.join("music"), crate::indexer::RootHealth::Ok);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn disk_guard_stops_at_pins_best_effort() {
        // Reserve 1000, probe: 400 free ⇒ shortfall 600 > total 500 ⇒
        // stop point 0: evict everything unpinned; the live-serve claim
        // survives and the guard retries on the next activity.
        let dir = std::env::temp_dir().join(format!("locast-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = guard_cache(&dir, 1000, 400);
        let held_key = StreamCache::key("held", 192, &"ab".repeat(32));
        seed_artifact_at(&cache, &dir, "held", 192, 400, 100);
        let free_p = seed_artifact_at(&cache, &dir, "free", 256, 100, 200);
        let (ticket, _, _) = cache.try_claim_ready(&held_key).expect("claim held");

        let victims = cache.enforce_pressure().await;
        assert_eq!(victims.len(), 1, "only the unpinned track goes");
        assert!(!free_p.exists());
        assert!(dir.join(format!("{held_key}.ogg")).exists(), "pinned survives");
        drop(ticket); // release the refcount
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn disk_guard_probe_failure_skips_round() {
        // Fail-open (design Decision 2): a broken probe must not wedge
        // eviction or fail anything — the byte cap still applies.
        let dir = std::env::temp_dir().join(format!("locast-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = StreamCache::new(&dir, 1_000_000, 2, "opus", "ogg", 600)
            .unwrap()
            .with_disk_reserve(1000)
            .with_free_space_probe(|_| {
                Err(std::io::Error::new(std::io::ErrorKind::Other, "boom"))
            });
        seed_artifact_at(&cache, &dir, "a", 192, 400, 100);
        assert!(
            cache.enforce_pressure().await.is_empty(),
            "probe failure: guard skipped, no panic"
        );
        assert_eq!(cache.total_size(), 400);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn disk_guard_disabled_when_reserve_zero() {
        // Default caches never statvfs: reserve 0 short-circuits before
        // the probe runs.
        let dir = std::env::temp_dir().join(format!("locast-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = StreamCache::new(&dir, 1_000_000, 2, "opus", "ogg", 600)
            .unwrap()
            .with_free_space_probe(|_| panic!("probe must not run when reserve is 0"));
        seed_artifact_at(&cache, &dir, "a", 192, 400, 100);
        assert!(cache.enforce_pressure().await.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn disk_guard_ranked_path_follows_scores() {
        // Guard with registry + retention uses the ranked machinery:
        // ascending score, stop at total - shortfall. Reserve 1000,
        // probe: 400 free ⇒ shortfall 600; three 400B tracks (total
        // 1200) ⇒ stop at 600: cold + hot go, fresh survives.
        let dir = std::env::temp_dir().join(format!("locast-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("h.db").to_str().unwrap())
            .await
            .unwrap();
        let user = crate::auth::create_user(&pool, "guard-user", "user")
            .await
            .unwrap();
        let cfg = crate::config::Config::default();
        let cache = Arc::new(
            StreamCache::new(&dir, 1_000_000, 2, "opus", "ogg", 600)
                .unwrap()
                .with_registry(pool.clone())
                .with_retention(cfg.cache, cfg.sequencer)
                .with_disk_reserve(1000)
                .with_free_space_probe(|_| Ok(400)),
        );
        seed_score_track(&pool, &user, "cold", 400, 0).await;
        seed_score_track(&pool, &user, "hot", 400, 3).await;
        seed_score_track(&pool, &user, "fresh", 1, 0).await;
        let cold = seed_artifact(&cache, &dir, "cold", 192, 400);
        let hot = seed_artifact(&cache, &dir, "hot", 192, 400);
        let fresh = seed_artifact(&cache, &dir, "fresh", 192, 400);

        let victims = cache.enforce_pressure().await;
        assert_eq!(victims.len(), 2, "lowest two scores go");
        assert!(!cold.exists() && !hot.exists());
        assert!(fresh.exists(), "highest score survives");
        assert_eq!(cache.total_size(), 400);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn startup_scan_indexes_artifacts_and_clears_temp_files() {
        let dir = std::env::temp_dir().join(format!("locast-scan-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("t1-192-abc.ogg"), vec![0u8; 10]).unwrap();
        std::fs::write(dir.join(".tmp-stale"), b"x").unwrap();
        std::fs::write(dir.join("foreign.txt"), b"x").unwrap();

        let cache = StreamCache::new(&dir, 1024, 2, "opus", "ogg", 600).unwrap();
        assert_eq!(cache.entry_count(), 1, "only the ogg artifact is indexed");
        assert!(!dir.join(".tmp-stale").exists(), "stale temp removed");
        assert!(dir.join("foreign.txt").exists(), "foreign file untouched");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn segment_window_transcodes_only_the_segment() {
        // Offset plumbing (change: cue-segment-tracks, task 4.1): a
        // segment window input-seeks the shared album file and bounds
        // the output to the segment length; whole-file transcodes are
        // unchanged.
        let dir = std::env::temp_dir().join(format!("locast-segwin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("Album.flac");
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("sine=frequency=440:duration=10")
            .arg(&src)
            .status()
            .expect("ffmpeg available");
        assert!(status.success(), "ffmpeg fixture generation failed");

        // Middle window: ~3s out of a 10s file.
        let seg_out = dir.join("seg.ogg");
        transcode_ffmpeg(&src, 128, "libopus", &seg_out, 600, Some((3000, 6000)))
            .await
            .expect("segment transcode");
        assert_eq!(ffprobe_field(&seg_out, "stream=codec_name"), "opus");
        let duration: f64 = ffprobe_field(&seg_out, "format=duration")
            .parse()
            .unwrap();
        assert!((2.7..3.3).contains(&duration), "segment window {duration}s");

        // Opening window (start = 0): the -ss 0 path is a no-op seek.
        let head_out = dir.join("head.ogg");
        transcode_ffmpeg(&src, 128, "libopus", &head_out, 600, Some((0, 4000)))
            .await
            .expect("head transcode");
        let duration: f64 = ffprobe_field(&head_out, "format=duration")
            .parse()
            .unwrap();
        assert!((3.7..4.3).contains(&duration), "head window {duration}s");

        // No segment: the whole file, exactly as before.
        let whole_out = dir.join("whole.ogg");
        transcode_ffmpeg(&src, 128, "libopus", &whole_out, 600, None)
            .await
            .expect("whole-file transcode");
        let duration: f64 = ffprobe_field(&whole_out, "format=duration")
            .parse()
            .unwrap();
        assert!((9.7..10.3).contains(&duration), "whole file {duration}s");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn source_version_is_stable_and_change_sensitive() {
        let mut info = SourceInfo {
            source_id: "s1".into(),
            track_id: "t1".into(),
            rel_path: "a.flac".into(),
            root_path: "/r".into(),
            format: Some("flac".into()),
            bitrate: None,
            size_bytes: 1000,
            mtime: 42,
            duration_ms: 60_000,
            added_at: 0,
            local: true,
            unavailable: false,
        };
        let v1 = source_version(&info);
        assert_eq!(v1, source_version(&info), "stable");
        info.mtime = 43;
        assert_ne!(v1, source_version(&info), "mtime change => new version");
        info.mtime = 42;
        info.size_bytes = 1001;
        assert_ne!(v1, source_version(&info), "size change => new version");
    }

    // ------------------------------------------------ integration harness

    use axum::body::Body;
    use axum::http::{HeaderMap, Request};
    use tower::ServiceExt as _;

    struct Ctx {
        pool: sqlx::SqlitePool,
        app: axum::Router,
        dir: PathBuf,
        cache_dir: PathBuf,
        cookie: String,
        /// Handle on the same cache instance the router serves from.
        cache: std::sync::Arc<StreamCache>,
    }

    async fn ctx(stream_limit: usize, duration_s: u32) -> Ctx {
        ctx_with(stream_limit, duration_s, 600).await
    }

    async fn ctx_with(stream_limit: usize, duration_s: u32, timeout_secs: u64) -> Ctx {
        let dir = std::env::temp_dir().join(format!("locast-stream-{}", uuid::Uuid::new_v4()));
        let root = dir.join("music");
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(&root).unwrap();
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let user_id = crate::auth::create_user(&pool, "alice", "user").await.unwrap();
        let cookie = crate::session::create_session(&pool, &user_id, 30, 5)
            .await
            .unwrap();
        let config = crate::config::Config::default();
        let cache = std::sync::Arc::new(
            StreamCache::new(&cache_dir, 64 * 1024 * 1024, 2, "opus", "ogg", timeout_secs).unwrap(),
        );
        let state = crate::AppState {
            pool: pool.clone(),
            roots: vec![],
            config,
            local_roots: vec![root.to_string_lossy().to_string()],
            webauthn: None,
            auth_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(
                stream_limit, 60,
            )),
            import_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_cache: std::sync::Arc::clone(&cache),
        };
        let app = crate::router(state);

        // A real FLAC source (ffmpeg sine fixture, indexer-test pattern).
        let src = root.join("a.flac");
        let status = Command::new("ffmpeg")
            .args([
                "-v", "error", "-y", "-f", "lavfi", "-i",
            ])
            .arg(format!("sine=frequency=440:duration={duration_s}"))
            .arg(&src)
            .status()
            .expect("ffmpeg available");
        assert!(status.success(), "ffmpeg fixture generation failed");

        // Catalog row + playable source row.
        let meta = std::fs::metadata(&src).unwrap();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) \
             VALUES ('t1', 'A', 'B', 'C', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO file_sources (id, track_id, root_path, rel_path, format, encoding, \
             bitrate, size_bytes, mtime, fingerprint, duration_ms, added_at) \
             VALUES ('s1', 't1', ?, 'a.flac', 'flac', 'flac', 1411, ?, ?, 'fp', ?, ?)",
        )
        .bind(root.to_string_lossy().to_string())
        .bind(meta.len() as i64)
        .bind(mtime)
        .bind(duration_s as i64 * 1000)
        .bind(crate::auth::now_ms_public())
        .execute(&pool)
        .await
        .unwrap();

        Ctx {
            pool,
            app,
            dir,
            cache_dir,
            cookie,
            cache,
        }
    }

    async fn get_stream(
        c: &Ctx,
        uri: &str,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        get_stream_range(c, uri, None).await
    }

    async fn get_stream_range(
        c: &Ctx,
        uri: &str,
        range: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut builder = Request::builder()
            .method("GET")
            .uri(uri)
            .header("cookie", format!("locast_session={}", c.cookie));
        if let Some(range) = range {
            builder = builder.header("range", range);
        }
        let req = builder.body(Body::empty()).unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap();
        (status, headers, bytes.to_vec())
    }

    fn ffprobe_field(path: &Path, entries: &str) -> String {
        let out = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                entries,
                "-of",
                "default=nw=1:nk=1",
                path.to_str().unwrap(),
            ])
            .output()
            .expect("ffprobe available");
        assert!(out.status.success(), "ffprobe failed on served audio");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[tokio::test]
    async fn stream_serves_playable_audio_at_two_qualities() {
        let c = ctx(10_000, 3).await;
        // Rung 64: playable Opus audio with exact framing headers.
        let (status, headers, body) = get_stream(&c, "/api/stream/t1?quality=64").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "audio/ogg");
        assert_eq!(headers["accept-ranges"], "bytes");
        assert_eq!(headers["cache-control"], "no-store");
        let len: u64 = headers["content-length"].to_str().unwrap().parse().unwrap();
        assert_eq!(len as usize, body.len(), "exact Content-Length");
        assert!(body.len() > 0);

        // Playable: ffprobe the served bytes — Opus, ~3s.
        let probe_file = c.dir.join("served64.ogg");
        std::fs::write(&probe_file, &body).unwrap();
        assert_eq!(ffprobe_field(&probe_file, "stream=codec_name"), "opus");
        let duration: f64 = ffprobe_field(&probe_file, "format=duration")
            .parse()
            .unwrap();
        assert!((2.5..3.5).contains(&duration), "duration {duration}");

        // Rung 256 (the top rung): a distinct cache artifact, also playable.
        let (status, _, body256) = get_stream(&c, "/api/stream/t1?quality=256").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body256.len() > 0);
        assert_ne!(body.len(), body256.len(), "rungs produce distinct artifacts");

        let artifacts: Vec<String> = std::fs::read_dir(&c.cache_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(artifacts.len(), 2, "two cache keys: {artifacts:?}");
        assert!(artifacts.iter().any(|a| a.contains("-64-")));
        assert!(artifacts.iter().any(|a| a.contains("-256-")));
        // Second fetch of a warm key: no new job, same bytes.
        assert_eq!(c.cache.jobs_started(), 2, "two distinct keys => two jobs");
        let (_, _, again) = get_stream(&c, "/api/stream/t1?quality=64").await;
        assert_eq!(again, body, "warm cache serves identical bytes");
        assert_eq!(c.cache.jobs_started(), 2, "warm hit starts no job");
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn stream_serves_segment_track_via_offsets() {
        // End-to-end segment serving (change: cue-segment-tracks, task
        // 4.1): reshape the fixture into the segmented shape — the album
        // file's source detaches (NULL track_id), a segment track +
        // offsets row appear — and stream the segment.
        let c = ctx(10_000, 10).await;
        sqlx::query("UPDATE file_sources SET track_id = NULL WHERE id = 's1'")
            .execute(&c.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) \
             VALUES ('t2', 'A', 'B', 'Segment', 0, 0)",
        )
        .execute(&c.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO track_segments (track_id, file_source_id, start_ms, end_ms) \
             VALUES ('t2', 's1', 3000, 6000)",
        )
        .execute(&c.pool)
        .await
        .unwrap();

        // The segment serves as an ordinary track: a ~3s Opus artifact
        // (input-seeked window of the 10s album file), keyed by the
        // segment track id.
        let (status, _, body) = get_stream(&c, "/api/stream/t2?quality=128").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.is_empty());
        let probe_file = c.dir.join("served-seg.ogg");
        std::fs::write(&probe_file, &body).unwrap();
        assert_eq!(ffprobe_field(&probe_file, "stream=codec_name"), "opus");
        let duration: f64 = ffprobe_field(&probe_file, "format=duration")
            .parse()
            .unwrap();
        assert!((2.7..3.3).contains(&duration), "segment duration {duration}");

        let artifacts: Vec<String> = std::fs::read_dir(&c.cache_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(artifacts.len(), 1, "one segment artifact: {artifacts:?}");
        assert!(
            artifacts[0].starts_with("t2-128-"),
            "keyed by the segment track id: {artifacts:?}"
        );

        // Warm refetch: identical bytes, no new job.
        let jobs = c.cache.jobs_started();
        let (_, _, again) = get_stream(&c, "/api/stream/t2?quality=128").await;
        assert_eq!(again, body, "warm cache serves identical bytes");
        assert_eq!(c.cache.jobs_started(), jobs, "warm hit starts no job");

        // The detached album file's old track is now sourceless: 404,
        // the same retirement semantics a superseded giant track gets.
        let (status, _, _) = get_stream(&c, "/api/stream/t1?quality=128").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_transcode() {
        // A longer source makes the transcode window wide enough that the
        // concurrent requests must join the in-flight job (single-flight).
        let c = ctx(10_000, 30).await;
        let uri = "/api/stream/t1?quality=128";
        let (a, b, d) = tokio::join!(
            get_stream(&c, uri),
            get_stream(&c, uri),
            get_stream(&c, uri),
        );
        assert_eq!(a.0, StatusCode::OK);
        assert_eq!(b.0, StatusCode::OK);
        assert_eq!(d.0, StatusCode::OK);
        assert_eq!(a.2, b.2);
        assert_eq!(b.2, d.2, "all joins receive the same artifact");
        // Single-flight: three concurrent requests started exactly one
        // transcode job; the late joiners waited on the in-flight one.
        assert_eq!(c.cache.jobs_started(), 1, "one shared transcode");
        assert_eq!(c.cache.entry_count(), 1);
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn stream_rate_limit_per_user() {
        let c = ctx(3, 3).await; // 3 requests/min allowed
        for i in 0..3 {
            let (status, _, _) = get_stream(&c, "/api/stream/t1").await;
            assert_eq!(status, StatusCode::OK, "request {i}");
        }
        let (status, value_headers, _) = get_stream(&c, "/api/stream/t1").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(value_headers["cache-control"], "no-store");
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn unknown_quality_falls_back_to_default() {
        let c = ctx(10_000, 3).await;
        // Unknown rung, unparseable value, and no value all serve the
        // default rung (192) — spec "unknown quality falls back safely".
        for uri in [
            "/api/stream/t1?quality=200",
            "/api/stream/t1?quality=abc",
            "/api/stream/t1",
        ] {
            let (status, _, _) = get_stream(&c, uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
        }
        let artifacts: Vec<String> = std::fs::read_dir(&c.cache_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(artifacts.len(), 1, "all three share the default key");
        assert!(artifacts[0].contains("-192-"), "{artifacts:?}");
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn not_found_and_unplayable_tracks() {
        let c = ctx(10_000, 3).await;
        // Unknown track.
        let (status, _, _) = get_stream(&c, "/api/stream/nope").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Tombstoned track: 404 (the queue only lists active tracks).
        sqlx::query("UPDATE logical_tracks SET merged_into_id = 't1' WHERE id = 't1'")
            .execute(&c.pool)
            .await
            .unwrap();
        let (status, _, _) = get_stream(&c, "/api/stream/t1").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Restore + mark the source unavailable: no playable source.
        sqlx::query("UPDATE logical_tracks SET merged_into_id = NULL WHERE id = 't1'")
            .execute(&c.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE file_sources SET unavailable_at = ? WHERE id = 's1'")
            .bind(crate::auth::now_ms_public())
            .execute(&c.pool)
            .await
            .unwrap();
        let (status, _, _) = get_stream(&c, "/api/stream/t1").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn stream_requires_auth() {
        let c = ctx(10_000, 3).await;
        let req = Request::builder()
            .method("GET")
            .uri("/api/stream/t1")
            .body(Body::empty())
            .unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        std::fs::remove_dir_all(&c.dir).ok();
    }

    // ------------------------------------------------------- Range/seek

    #[tokio::test]
    async fn range_requests_return_exact_partial_content() {
        let c = ctx(10_000, 3).await;
        // Warm the cache with a full fetch (reference bytes).
        let (status, headers, full) = get_stream(&c, "/api/stream/t1?quality=192").await;
        assert_eq!(status, StatusCode::OK);
        let total: usize = headers["content-length"].to_str().unwrap().parse().unwrap();
        assert_eq!(total, full.len());

        // Exact interior range.
        let (status, headers, body) =
            get_stream_range(&c, "/api/stream/t1?quality=192", Some("bytes=1000-2999")).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(headers["content-range"], format!("bytes 1000-2999/{total}"));
        assert_eq!(headers["content-length"], "2000");
        assert_eq!(headers["accept-ranges"], "bytes");
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(body, full[1000..3000], "exact byte range");

        // Open-ended range (resume from an offset).
        let (status, headers, body) =
            get_stream_range(&c, "/api/stream/t1?quality=192", Some("bytes=50000-")).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            headers["content-range"],
            format!("bytes 50000-{}/{}", total - 1, total)
        );
        assert_eq!(body, full[50000..]);

        // Suffix range (last N bytes).
        let (status, _, body) =
            get_stream_range(&c, "/api/stream/t1?quality=192", Some("bytes=-1000")).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body, full[total - 1000..]);

        // Past-EOF end clamps to the artifact.
        let (status, headers, body) =
            get_stream_range(&c, "/api/stream/t1?quality=192", Some("bytes=0-99999999")).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(headers["content-range"], format!("bytes 0-{}/{}", total - 1, total));
        assert_eq!(body, full);

        // Seek/resume simulation: prefix + resumed tail reconstruct the
        // artifact (what an audio element does when seeking).
        let (_, _, tail) =
            get_stream_range(&c, "/api/stream/t1?quality=192", Some("bytes=40000-")).await;
        let mut reconstructed = full[..40000].to_vec();
        reconstructed.extend_from_slice(&tail);
        assert_eq!(reconstructed, full);
        // No extra transcodes: every range hit the warm cache.
        assert_eq!(c.cache.jobs_started(), 1);
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn unsatisfiable_range_is_416() {
        let c = ctx(10_000, 3).await;
        let (_, headers, _) = get_stream(&c, "/api/stream/t1?quality=192").await;
        let total: usize = headers["content-length"].to_str().unwrap().parse().unwrap();

        let (status, headers, _) =
            get_stream_range(&c, "/api/stream/t1?quality=192", Some("bytes=99999999-")).await;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(headers["content-range"], format!("bytes */{total}"));
        assert_eq!(headers["cache-control"], "no-store");
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn multi_range_and_malformed_fall_back_to_full() {
        let c = ctx(10_000, 3).await;
        let (_, _, full) = get_stream(&c, "/api/stream/t1?quality=192").await;
        // Multi-range: MVP serves the full artifact (clients tolerate 200).
        let (status, _, body) =
            get_stream_range(&c, "/api/stream/t1?quality=192", Some("bytes=0-100,200-300")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, full);
        // Malformed: ignored, full 200.
        let (status, _, body) =
            get_stream_range(&c, "/api/stream/t1?quality=192", Some("bytes=abc")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, full);
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn range_during_production_joins_the_inflight_job() {
        // A 30s source keeps the transcode window wide. join! polls both
        // requests concurrently: the full fetch starts the job, the range
        // request finds it in-flight and joins it (single-flight); on the
        // current-thread runtime the job runs only after both requests
        // have suspended, so the join is deterministic.
        let c = ctx(10_000, 30).await;
        let uri = "/api/stream/t1?quality=128";
        let (full, ranged) = tokio::join!(
            get_stream(&c, uri),
            get_stream_range(&c, uri, Some("bytes=0-999")),
        );
        assert_eq!(full.0, StatusCode::OK);
        assert_eq!(ranged.0, StatusCode::PARTIAL_CONTENT);
        assert_eq!(ranged.2, full.2[0..1000]);
        assert_eq!(
            ranged.1["content-range"],
            format!("bytes 0-999/{}", full.2.len())
        );
        // One job total: the range request never spawned a second transcode.
        assert_eq!(c.cache.jobs_started(), 1);
        std::fs::remove_dir_all(&c.dir).ok();
    }

    // ------------------------------------------- failures (task 5.4)

    #[tokio::test]
    async fn transcode_failure_returns_clear_error_and_retry_succeeds() {
        let c = ctx(10_000, 3).await;
        // Corrupt the source file: ffmpeg cannot decode it.
        let src = c.dir.join("music").join("a.flac");
        std::fs::write(&src, b"this is not audio data").unwrap();

        let (status, _, _) = get_stream(&c, "/api/stream/t1?quality=192").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "clear 502 for a bad source");

        // The failure is not cached: repair the file and retry.
        let reg = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("sine=frequency=440:duration=3")
            .arg(&src)
            .status()
            .unwrap();
        assert!(reg.success());
        let (status, _, body) = get_stream(&c, "/api/stream/t1?quality=192").await;
        assert_eq!(status, StatusCode::OK, "failure must not poison the key");
        assert!(!body.is_empty());

        // The service is alive and answering other requests.
        let (status, _, _) = get_stream(&c, "/api/stream/nope").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn transcode_timeout_kills_process_and_service_survives() {
        // A long source with a 1s timeout: ffmpeg is killed, the error is
        // clear, the permit is not leaked, and the service keeps serving.
        let c = ctx_with(10_000, 600, 1).await;
        let (status, _, _) = get_stream(&c, "/api/stream/t1?quality=192").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);

        // Service alive: another request is answered (fails cleanly again —
        // the timed-out key retries, it is not cached as failed-ready).
        let (status2, _, _) = get_stream(&c, "/api/stream/t1?quality=64").await;
        assert_eq!(status2, StatusCode::BAD_GATEWAY);
        let (status3, _, _) = get_stream(&c, "/api/stream/nope").await;
        assert_eq!(status3, StatusCode::NOT_FOUND, "service did not crash");
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn prewarm_hook_warms_cache_without_serving() {
        let c = ctx(10_000, 3).await;
        // Build the same source choice the handler would.
        let by_track =
            dedupe::sources_for_tracks(&c.pool, &["t1".to_string()], &[]).await;
        let chosen =
            dedupe::preferred_source(by_track.get("t1").map(|v| v.as_slice()).unwrap_or_default())
                .unwrap()
                .clone();
        let abs_path = std::path::Path::new(&chosen.root_path).join(&chosen.rel_path);
        let version = source_version(&chosen);
        let key = StreamCache::key("t1", 192, &version);
        let source = SourceChoice {
            info: chosen,
            abs_path,
            source_version: version,
            segment: None,
        };

        // The hook starts the job without any client request.
        c.cache.prewarm(&key, &source, 192);
        let mut ready = false;
        for _ in 0..400 {
            if c.cache.is_ready(&key) {
                ready = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(ready, "prewarm should produce the artifact");
        assert_eq!(c.cache.jobs_started(), 1);

        // A stream request for the same key is a warm-cache hit: no second
        // job, correct bytes.
        let (status, _, body) = get_stream(&c, "/api/stream/t1?quality=192").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.is_empty());
        assert_eq!(c.cache.jobs_started(), 1, "prewarmed job served the request");
        std::fs::remove_dir_all(&c.dir).ok();
    }

    // ------------------------------------------- registry lifecycle (1.2)

    fn reg_source(track: &str, version: &str) -> SourceChoice {
        SourceChoice {
            info: crate::dedupe::SourceInfo {
                source_id: format!("s-{track}"),
                track_id: track.to_string(),
                rel_path: "a.flac".to_string(),
                root_path: "/r".to_string(),
                format: Some("flac".to_string()),
                bitrate: None,
                size_bytes: 1000,
                mtime: 1,
                duration_ms: 1000,
                added_at: 1,
                local: true,
                unavailable: false,
            },
            abs_path: PathBuf::from("/r/a.flac"),
            source_version: version.to_string(),
            segment: None,
        }
    }

    async fn reg_pool(dir: &Path) -> sqlx::SqlitePool {
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        for t in ["t1", "t2"] {
            sqlx::query("INSERT INTO logical_tracks (id, created_at, updated_at) VALUES (?, 1, 1)")
                .bind(t)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool
    }

    #[tokio::test]
    async fn registry_mirrors_warm_and_eviction_lifecycle() {
        // Mixed warm/evict operations keep the artifact registry in sync
        // with the disk (change: degraded-mode-caching, task 1.2).
        let dir = std::env::temp_dir().join(format!("locast-stream-reg-{}", uuid::Uuid::new_v4()));
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let pool = reg_pool(&dir).await;
        // Tiny cap: the second artifact cannot fit next to the first.
        let cache = std::sync::Arc::new(
            StreamCache::new(&cache_dir, 100, 2, "opus", "ogg", 600)
                .unwrap()
                .with_registry(pool.clone()),
        );
        let v1 = "a".repeat(64);
        let v2 = "b".repeat(64);
        let k1 = StreamCache::key("t1", 192, &v1);
        let k2 = StreamCache::key("t2", 192, &v2);
        let f1 = cache_dir.join(format!("{k1}.ogg"));
        let f2 = cache_dir.join(format!("{k2}.ogg"));
        std::fs::write(&f1, vec![0u8; 60]).unwrap();
        std::fs::write(&f2, vec![0u8; 60]).unwrap();

        // Warm 1: Ready entry on disk + registry row.
        cache.insert_ready_entry(&k1, f1.clone(), 60, 1_000);
        cache
            .record_warm(&k1, &reg_source("t1", &v1), 192, &f1, 60, &[])
            .await;
        assert_eq!(crate::warmcache::stats(&pool).await.unwrap(), (1, 60));

        // Warm 2 with a more recent access time: over cap (120 > 100), so
        // enforcement evicts k1; record_warm mirrors the eviction.
        cache.insert_ready_entry(&k2, f2.clone(), 60, 2_000);
        let victims = cache.enforce_limit();
        assert_eq!(victims.len(), 1);
        assert_eq!(victims[0].0, k1);
        assert!(!f1.exists(), "eviction deletes the artifact file");
        assert!(!cache.is_ready(&k1));
        cache
            .record_warm(&k2, &reg_source("t2", &v2), 192, &f2, 60, &victims)
            .await;

        // Registry matches the disk exactly: only k2 remains, with its facts.
        assert_eq!(crate::warmcache::stats(&pool).await.unwrap(), (1, 60));
        let keys: Vec<(String,)> =
            sqlx::query_as("SELECT cache_key FROM cache_artifacts").fetch_all(&pool).await.unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, k2);
        assert!(f2.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn startup_reconciliation_makes_registry_match_disk() {
        // Simulated restart with drift: an unregistered artifact (adopt),
        // a dead registry row (drop), an orphaned artifact whose track left
        // the catalog (file removed), and a foreign file (untouched).
        let dir = std::env::temp_dir().join(format!("locast-stream-recon-{}", uuid::Uuid::new_v4()));
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let pool = reg_pool(&dir).await;
        let v = "c".repeat(64);

        // (a) valid unregistered artifact on disk.
        let ka = StreamCache::key("t1", 192, &v);
        let fa = cache_dir.join(format!("{ka}.ogg"));
        std::fs::write(&fa, vec![7u8; 123]).unwrap();
        // (b) orphan artifact: 'ghost-track' is not in the catalog.
        let ko = StreamCache::key("ghost-track", 64, &v);
        let fo = cache_dir.join(format!("{ko}.ogg"));
        std::fs::write(&fo, vec![0u8; 10]).unwrap();
        // (c) foreign file: unparseable name, left alone.
        let foreign = cache_dir.join("notes.txt");
        std::fs::write(&foreign, b"hello").unwrap();
        // (d) dead registry row: t2 registered, file absent.
        crate::warmcache::insert_artifact(
            &pool,
            &crate::warmcache::ArtifactRow {
                cache_key: StreamCache::key("t2", 192, &v),
                track_id: "t2".to_string(),
                quality: 192,
                source_version: v.clone(),
                size_bytes: 50,
                path: "/gone.ogg".to_string(),
                warmed_at: 1,
                last_served_at: None,
            },
        )
        .await
        .unwrap();

        let cache = std::sync::Arc::new(
            StreamCache::new(&cache_dir, 64 * 1024 * 1024, 2, "opus", "ogg", 600)
                .unwrap()
                .with_registry(pool.clone()),
        );
        cache.reconcile_registry().await;

        // Registry matches the disk exactly: ka adopted with filesystem
        // facts, the dead row dropped.
        let rows: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT cache_key, size_bytes, warmed_at FROM cache_artifacts",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, ka);
        assert_eq!(rows[0].1, 123);
        let mtime = std::fs::metadata(&fa)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        assert_eq!(rows[0].2, mtime, "warmed_at comes from the file mtime");
        // The orphan artifact is removed; the foreign file is untouched.
        assert!(!fo.exists(), "orphaned artifact (track gone) removed");
        assert!(foreign.exists(), "foreign file left alone");
        std::fs::remove_dir_all(&dir).ok();
    }

    // ------------------------------------------------ cache-first (2.1)

    #[tokio::test]
    async fn cached_track_serves_while_source_unreachable() {
        let c = ctx(10_000, 3).await;
        // Warm the default rung with a real transcode.
        let (status, _, body) = get_stream(&c, "/api/stream/t1?quality=192").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.is_empty());
        let jobs_after_warm = c.cache.jobs_started();

        // Make the library root unreachable (mount-down simulation): the
        // catalog rows stay put, the filesystem path disappears.
        std::fs::rename(c.dir.join("music"), c.dir.join("music-gone")).unwrap();

        // The cached artifact serves with no source access: full 200 …
        let (status, _, body) = get_stream(&c, "/api/stream/t1?quality=192").await;
        assert_eq!(status, StatusCode::OK, "cache hit serves during outage");
        assert!(!body.is_empty());
        // … and Range/seek semantics are unchanged (206 + exact range).
        let (status, headers, body) =
            get_stream_range(&c, "/api/stream/t1?quality=192", Some("bytes=0-99")).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body.len(), 100);
        let cr = headers
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(cr.starts_with("bytes 0-99/"), "exact Content-Range: {cr}");
        assert_eq!(
            c.cache.jobs_started(),
            jobs_after_warm,
            "serving from cache starts no transcode job"
        );

        std::fs::rename(c.dir.join("music-gone"), c.dir.join("music")).ok();
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn outage_miss_is_retryable_not_absent() {
        let c = ctx(10_000, 3).await;
        // Root unreachable from the start: no artifact was ever produced.
        std::fs::rename(c.dir.join("music"), c.dir.join("music-gone")).unwrap();

        // Miss + unreachable source → retryable 503, not 404 …
        let (status, _, _) = get_stream(&c, "/api/stream/t1").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        // … and the track remains known to the system (catalog untouched).
        let known: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM file_sources WHERE track_id = 't1' AND unavailable_at IS NULL",
        )
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(known.0, 1);
        // 404 stays reserved for unknown tracks — during an outage too.
        let (status, _, _) = get_stream(&c, "/api/stream/nope").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Recovery: the mount returns → serving proceeds as before.
        std::fs::rename(c.dir.join("music-gone"), c.dir.join("music")).unwrap();
        let (status, _, body) = get_stream(&c, "/api/stream/t1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.is_empty());
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn outage_strict_rung_no_substitution() {
        let c = ctx(10_000, 3).await;
        // Warm the default rung (192) …
        let (status, _, _) = get_stream(&c, "/api/stream/t1?quality=192").await;
        assert_eq!(status, StatusCode::OK);
        // … then cut the mount.
        std::fs::rename(c.dir.join("music"), c.dir.join("music-gone")).unwrap();
        // A different rung's request has no cached artifact: strict
        // semantics (Decision 1) → retryable 503, never a silent 192
        // substitution.
        let (status, _, _) = get_stream(&c, "/api/stream/t1?quality=64").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        std::fs::rename(c.dir.join("music-gone"), c.dir.join("music")).ok();
        std::fs::remove_dir_all(&c.dir).ok();
    }

    /// Outage rung fallback (change: degraded-rung-fallback): an adaptive
    /// client requests 256 (the top rung on fast links) while the warm set
    /// holds 192 — during an outage the cached 192 artifact plays instead
    /// of a retryable 503. Playability beats fidelity; no source access,
    /// no transcode job, Range semantics identical to a hit.
    #[tokio::test]
    async fn outage_fallback_serves_lower_cached_rung() {
        let c = ctx(10_000, 3).await;
        // Warm the default rung (192) with a real transcode …
        let (status, _, body192) = get_stream(&c, "/api/stream/t1?quality=192").await;
        assert_eq!(status, StatusCode::OK);
        let jobs_after_warm = c.cache.jobs_started();
        // … then cut the mount.
        std::fs::rename(c.dir.join("music"), c.dir.join("music-gone")).unwrap();
        // The 256 request misses its rung: the fallback serves the cached
        // 192 artifact instead of the retryable 503 it would otherwise get.
        let (status, _, body) = get_stream(&c, "/api/stream/t1?quality=256").await;
        assert_eq!(status, StatusCode::OK, "lower-rung artifact serves during outage");
        assert_eq!(body, body192, "the fallback served the 192 artifact");
        assert_eq!(
            c.cache.jobs_started(),
            jobs_after_warm,
            "fallback starts no transcode job (no source access)"
        );
        // Range/seek semantics are identical to a hit (shared serve path).
        let (status, headers, body) =
            get_stream_range(&c, "/api/stream/t1?quality=256", Some("bytes=0-99")).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body.len(), 100);
        let cr = headers
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(cr.starts_with("bytes 0-99/"), "exact Content-Range: {cr}");
        std::fs::rename(c.dir.join("music-gone"), c.dir.join("music")).ok();
        std::fs::remove_dir_all(&c.dir).ok();
    }

    /// The upward ban survives the fallback: a scarcity client (128) must
    /// never receive the higher cached 192 — no rung below the request is
    /// cached, so the retryable 503 stands.
    #[tokio::test]
    async fn outage_fallback_never_substitutes_upward() {
        let c = ctx(10_000, 3).await;
        // Warm the default rung (192) …
        let (status, _, _) = get_stream(&c, "/api/stream/t1?quality=192").await;
        assert_eq!(status, StatusCode::OK);
        // … then cut the mount.
        std::fs::rename(c.dir.join("music"), c.dir.join("music-gone")).unwrap();
        let (status, _, _) = get_stream(&c, "/api/stream/t1?quality=128").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        std::fs::rename(c.dir.join("music-gone"), c.dir.join("music")).ok();
        std::fs::remove_dir_all(&c.dir).ok();
    }

    /// Normal operation is unchanged: with a reachable source, a rung miss
    /// transcodes on demand at the requested rung — the fallback never
    /// fires while the source is healthy, even though lower-rung artifacts
    /// exist.
    #[tokio::test]
    async fn fallback_not_triggered_when_source_reachable() {
        let c = ctx(10_000, 3).await;
        // Warm the default rung (192): a lower-rung artifact exists.
        let (status, _, body192) = get_stream(&c, "/api/stream/t1?quality=192").await;
        assert_eq!(status, StatusCode::OK);
        // Reachable source: the 256 miss transcodes on demand.
        let (status, _, body256) = get_stream(&c, "/api/stream/t1?quality=256").await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(body256, body192, "a real 256 transcode, not the 192 artifact");
        assert_eq!(c.cache.jobs_started(), 2, "on-demand transcode ran");
        std::fs::remove_dir_all(&c.dir).ok();
    }
}