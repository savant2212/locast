//! Library indexing: root walking, ffprobe probing, layered fingerprinting and
//! file-source upsert (design.md Decision 3). Runs off the request path
//! (startup background task, scheduled rescan, manual trigger).

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, mpsc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::config::{RootConfig, WatcherMode};

/// Audio file extensions considered for probing (probe failure still skips
/// gracefully, extensions are only a first filter).
const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "ogg", "opus", "wav", "m4a", "aac", "m4b", "wma", "ape", "alac", "aiff", "aif",
    "mp4", "m4v",
];

#[derive(Debug, Clone)]
pub struct ProbedAudio {
    pub duration_ms: i64,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub genre: Option<String>,
    pub year: Option<i64>,
    pub format: Option<String>,
    pub encoding: Option<String>,
    pub bitrate: Option<i64>,
    /// Canonical (lowercase, hyphenated) MusicBrainz identifiers from file
    /// tags (task 8.1); `None` when absent or not a valid UUID.
    pub recording_mbid: Option<String>,
    pub artist_mbid: Option<String>,
    pub release_mbid: Option<String>,
    pub release_group_mbid: Option<String>,
}

/// Normalize a MusicBrainz identifier tag value to the canonical
/// lowercase-hyphenated UUID form. Accepts the spellings taggers emit
/// (hyphenated, braced, bare, `urn:uuid:`); anything that is not a UUID
/// is dropped rather than stored as garbage.
pub fn normalize_mbid(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    uuid::Uuid::parse_str(trimmed)
        .ok()
        .map(|u| u.to_string())
}

/// Tag-name aliases per MBID identity (Vorbis/Picard keys, legacy
/// spellings, and ID3 TXXX descriptions). Matched case-insensitively
/// against the probed tag map — taggers preserve arbitrary key case.
const MBID_TAG_ALIASES: [(&str, &[&str]); 4] = [
    (
        "recording_mbid",
        &[
            "musicbrainz_recordingid",
            "musicbrainz_trackid",
            "musicbrainz recording id",
        ],
    ),
    (
        "artist_mbid",
        &[
            "musicbrainz_artistid",
            "musicbrainz artist id",
        ],
    ),
    (
        "release_mbid",
        &[
            "musicbrainz_releaseid",
            "musicbrainz_albumid",
            "musicbrainz album id",
        ],
    ),
    (
        "release_group_mbid",
        &[
            "musicbrainz_releasegroupid",
            "musicbrainz release group id",
        ],
    ),
];

#[derive(Debug, Default)]
pub struct ScanReport {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
    /// Track ids discovered as new/changed by this scan (deduped by the
    /// consumer). The warm-set fill service consumes these as its
    /// event-driven trigger (change: degraded-mode-caching, Decision 4).
    pub discovered: Vec<String>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Run blocking library I/O (directory walks, stats, ffprobe subprocesses,
/// file reads) on the tokio blocking pool instead of a runtime worker.
/// Library access on a worker parks it for the whole operation — fine on a
/// local disk, fatal on a slow or lossy network mount: both workers of a
/// 2-CPU VPS starved in uninterruptible CIFS waits during a startup scan
/// and the HTTP server stopped accepting connections entirely
/// (docker-deployment verification, 2027-01-01). The blocking pool exists
/// for exactly this; the scan is SCAN_GUARD-serialized, so pool usage
/// stays at one task at a time.
async fn run_blocking<T, F>(op: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(op).await.map_err(|e| e.to_string())?
}

/// Probe a file with ffprobe (JSON). Errors are clear and named; unsupported or
/// corrupt files surface as `Err` and are skipped by the scanner.
pub fn probe(path: &Path) -> Result<ProbedAudio, String> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .map_err(|e| format!("ffprobe failed to run for {}: {e}", path.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "ffprobe could not decode {}: {}",
            path.display(),
            stderr.trim()
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("ffprobe JSON parse failed for {}: {e}", path.display()))?;
    let format = value.get("format").ok_or_else(|| {
        format!("ffprobe output missing format for {}", path.display())
    })?;
    let duration_s: f64 = format
        .get("duration")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("ffprobe missing duration for {}", path.display()))?;
    let tags = format.get("tags").cloned().unwrap_or(serde_json::Value::Null);
    // Tag keys are matched case-insensitively: taggers preserve whatever
    // case the writer used (Vorbis lower, ID3 TXXX mixed, native FLAC upper).
    let tag_map: std::collections::HashMap<String, String> = match tags.as_object() {
        Some(map) => map
            .iter()
            .filter_map(|(k, v)| {
                v.as_str().map(|s| (k.to_ascii_lowercase(), s.trim().to_string()))
            })
            .filter(|(_, v)| !v.is_empty())
            .collect(),
        None => std::collections::HashMap::new(),
    };
    let tag = |key: &str| tag_map.get(key).cloned();
    let year = tag("date")
        .or_else(|| tag("year"))
        .and_then(|s| s.get(..4).and_then(|y| y.parse::<i64>().ok()));
    let bitrate = format
        .get("bit_rate")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .map(|b| b as i64);
    let encoding = value
        .get("streams")
        .and_then(|s| s.as_array())
        .and_then(|a| a.first())
        .and_then(|s| s.get("codec_name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let mut mbids: [Option<String>; 4] = [None, None, None, None];
    for (slot, aliases) in MBID_TAG_ALIASES.iter().enumerate() {
        for alias in aliases.1 {
            if let Some(value) = tag_map.get(*alias) {
                if let Some(normalized) = normalize_mbid(value) {
                    mbids[slot] = Some(normalized);
                    break;
                }
            }
        }
    }
    Ok(ProbedAudio {
        duration_ms: (duration_s * 1000.0).round() as i64,
        title: tag("title"),
        artist: tag("artist"),
        album: tag("album"),
        genre: tag("genre"),
        year,
        format: format.get("format_name").and_then(|v| v.as_str()).map(|s| s.to_string()),
        encoding,
        bitrate,
        recording_mbid: mbids[0].take(),
        artist_mbid: mbids[1].take(),
        release_mbid: mbids[2].take(),
        release_group_mbid: mbids[3].take(),
    })
}

/// Sampled fingerprint: SHA-256 of first 1 MB + last 1 MB + size. Cheap enough
/// for NAS-backed libraries; full hash is on-demand only.
pub fn sampled_fingerprint(path: &Path) -> Result<String, String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let size = data.len() as i64;
    let mut hasher = Sha256::new();
    let head = &data[..data.len().min(1_048_576)];
    hasher.update(head);
    if data.len() > 1_048_576 {
        let tail = &data[data.len() - 1_048_576..];
        hasher.update(tail);
    }
    hasher.update(size.to_le_bytes());
    Ok(data_encoding::HEXLOWER.encode(hasher.finalize().as_ref()))
}

/// Full content hash — on-demand only (admin action / fingerprint-change
/// investigation), never on the scan path.
pub fn full_fingerprint(path: &Path) -> Result<String, String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&data);
    hasher.update((data.len() as i64).to_le_bytes());
    Ok(data_encoding::HEXLOWER.encode(hasher.finalize().as_ref()))
}

fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Cue-sheet sidecar (change: cue-segment-tracks): a `.cue` file beside
/// an audio file. Collected during the walk so a non-split album file can
/// be segmented; parsed once per directory in [`scan_root`].
fn is_cue(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cue"))
        .unwrap_or(false)
}

/// Walk one root and upsert file sources. Files that cannot be probed are
/// logged and skipped; (size, mtime) unchanged rows are left untouched;
/// files no longer present on disk are marked unavailable (the logical track
/// survives if another source remains).
/// Serializes whole-tree scans process-wide. Triggers (startup scan,
/// poll watcher, scheduled rescan, manual admin trigger) can overlap on
/// slow mounts — a real 1.8 TB SMB library scanned in ~20 min while a
/// 300 s poll tick fired mid-scan, and two concurrent walkers raced the
/// provisional track check-then-insert (UNIQUE-constraint skips +
/// orphaned source-less tracks). Queued scans run after the current one
/// finishes, so changes made mid-scan are still caught by the next pass.
static SCAN_GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// --- root health (change: library-availability-resilience, Decision 3) -----
//
// In-memory per-root scan health. The state machine lives here and logs its
// transitions; the stacked degraded-mode-caching change consumes it to freeze
// maintenance and switch queue planning. Deliberately not persisted: a
// restart re-learns within one poll interval and `Unknown` is honest until
// then. How the fact reaches the cross-process status surface is task 2.2.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootHealth {
    /// No scan has completed for this root yet (or state was lost on restart).
    Unknown,
    /// The last scan enumerated the root without errors.
    Ok,
    /// The last scan hit enumeration errors (mount offline, permissions).
    Degraded,
}

#[derive(Debug, Clone)]
pub struct RootHealthState {
    pub state: RootHealth,
    /// Epoch ms of the last error-free scan, if any.
    pub last_ok_at: Option<i64>,
    /// Epoch ms of the last scan attempt of any outcome, if any.
    pub last_scan_at: Option<i64>,
}

static ROOT_HEALTH: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, RootHealthState>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Record one scan outcome for `root`: update the in-memory state machine,
/// log transitions at INFO, and persist the timestamp facts to
/// `root_scan_state` so the separate-process status CLI can report them
/// (change: library-availability-resilience, Decision 3 as revised).
async fn record_root_health(pool: &SqlitePool, root: &RootConfig, walk_errors: usize) {
    let key = root.path.to_string_lossy().to_string();
    let now = now_ms();
    let new_state = if walk_errors == 0 {
        RootHealth::Ok
    } else {
        RootHealth::Degraded
    };
    // Update under the lock, then release it before any await.
    let (last_ok, last_scan, prev) = {
        let mut map = ROOT_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(key.clone()).or_insert(RootHealthState {
            state: RootHealth::Unknown,
            last_ok_at: None,
            last_scan_at: None,
        });
        let prev = entry.state;
        entry.state = new_state;
        entry.last_scan_at = Some(now);
        if new_state == RootHealth::Ok {
            entry.last_ok_at = Some(now);
        }
        (entry.last_ok_at, entry.last_scan_at, prev)
    };
    if prev != new_state {
        tracing::info!(root = %key, from = ?prev, to = ?new_state, "root health transition");
    }
    // Recovery (task 5.2, design Decision 6): a Degraded→Ok transition
    // reclaims artifacts whose fingerprint no longer matches the
    // catalog — the just-finished scan may have found changed content,
    // and the stale artifact of a changed source yields to the refill
    // warming the new version (discovery already enqueued it).
    if prev == RootHealth::Degraded && new_state == RootHealth::Ok {
        match crate::warmcache::reclaim_fingerprint_orphans(pool).await {
            Ok(n) if n > 0 => {
                tracing::info!(reclaimed = n, root = %key, "recovery: stale artifacts reclaimed")
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, root = %key, "recovery: orphan reclaim failed")
            }
        }
    }
    if let Err(err) = sqlx::query(
        "INSERT INTO root_scan_state (root_path, last_ok_at, last_scan_at) VALUES (?, ?, ?) \
         ON CONFLICT(root_path) DO UPDATE SET \
           last_ok_at = excluded.last_ok_at, last_scan_at = excluded.last_scan_at",
    )
    .bind(&key)
    .bind(last_ok)
    .bind(last_scan)
    .execute(pool)
    .await
    {
        tracing::error!(root = %key, error = %err, "failed to persist root scan state");
    }
}

/// Flip `root`'s in-memory health to Degraded without touching timestamps
/// or persistence (task-5.2 drill round 4). Callers carry the strongest
/// available failure signal: the walk's first enumeration error, or a
/// stream/prewarm reachability stat that timed out or IO-errored (a
/// mount pathology — as opposed to a genuinely-gone file, which answers
/// cleanly and must NOT mark). A walk over a dead mount can crawl through
/// mount timeouts for minutes while the attribute cache keeps directory
/// ops succeeding, so the scan-end (or even walk-end) signal can arrive
/// far too late: planning reads this state on every refill, and detection
/// latency is user-visible skip behavior. Persistence, timestamps, and
/// recovery stay owned by `record_root_health` at scan end.
pub fn mark_root_degraded_now(root: &Path, reason: &str) {
    let key = root.to_string_lossy().to_string();
    let mut map = ROOT_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(key.clone()).or_insert(RootHealthState {
        state: RootHealth::Unknown,
        last_ok_at: None,
        last_scan_at: None,
    });
    if entry.state != RootHealth::Degraded {
        let prev = entry.state;
        entry.state = RootHealth::Degraded;
        tracing::info!(
            root = %key,
            from = ?prev,
            to = ?RootHealth::Degraded,
            reason = %reason,
            "root health transition"
        );
    }
}

/// Current health snapshot for `root` (Unknown until its first scan).
/// Read side of the state machine: tests observe through it, and the
/// stacked degraded-mode-caching change consumes it in production to
/// freeze maintenance (task 5.2) and switch queue planning (task 5.1).
pub fn root_health(root: &Path) -> RootHealthState {
    let key = root.to_string_lossy().to_string();
    let map = ROOT_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    map.get(&key)
        .cloned()
        .unwrap_or(RootHealthState {
            state: RootHealth::Unknown,
            last_ok_at: None,
            last_scan_at: None,
        })
}

/// Test hook: force a root's health state. Degraded-mode tests simulate
/// outages through the real state machine's read side without touching
/// the filesystem or waiting for a scan interval.
#[cfg(test)]
pub fn set_health_for_test(root: &Path, state: RootHealth) {
    let key = root.to_string_lossy().to_string();
    let mut map = ROOT_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(
        key,
        RootHealthState {
            state,
            last_ok_at: None,
            last_scan_at: None,
        },
    );
}

/// Persisted per-root scan timestamps — the cross-process view the status
/// CLI uses (it cannot see the server's in-memory state machine).
pub async fn persisted_root_scan_states(
    pool: &SqlitePool,
) -> std::collections::HashMap<String, (Option<i64>, Option<i64>)> {
    let rows: Vec<(String, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT root_path, last_ok_at, last_scan_at FROM root_scan_state",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|(path, ok, scan)| (path, (ok, scan)))
        .collect()
}

pub async fn scan_root(pool: &SqlitePool, root: &RootConfig) -> ScanReport {
    let _scan_serialized = SCAN_GUARD.lock().await;
    let mut report = ScanReport::default();
    let base = &root.path;
    let mut stack = vec![base.clone()];
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Walk health: any enumeration error makes the "seen" set an unreliable
    // proof of absence (change: library-availability-resilience, Decision 1),
    // so unavailability marking is gated on a fully clean walk.
    let mut walk_errors = 0usize;
    while let Some(dir) = stack.pop() {
        // Directory enumeration runs on the blocking pool, never on a
        // runtime worker: a slow or lossy mount would otherwise park every
        // worker in an uninterruptible wait and take the whole HTTP server
        // down with it (real finding: both workers of a 2-CPU VPS starved
        // by a 200-460 ms SMB walk during docker-deployment verification).
        // The walk logic is cheap; the mount behind it is not.
        let dir_label = dir.display().to_string();
        let listing = run_blocking(move || {
            let mut dirs = Vec::new();
            let mut files = Vec::new();
            // Cue sidecars ride the same listing (change:
            // cue-segment-tracks): their bytes are read here on the
            // blocking pool and parsed once per directory below.
            let mut cues: Vec<(PathBuf, Vec<u8>)> = Vec::new();
            let entries = fs::read_dir(&dir).map_err(|e| format!("read_dir {dir_label}: {e}"))?;
            for entry in entries.flatten() {
                let path = entry.path();
                let file_type = match entry.file_type() {
                    Ok(ft) => ft,
                    Err(_) => continue,
                };
                if file_type.is_dir() {
                    dirs.push(path);
                } else if file_type.is_file() {
                    if is_audio(&path) {
                        files.push(path);
                    } else if is_cue(&path) {
                        match fs::read(&path) {
                            Ok(bytes) => cues.push((path, bytes)),
                            Err(err) => {
                                // An unreadable cue never blocks the scan:
                                // the directory's files index as before.
                                tracing::warn!(
                                    cue = %path.display(),
                                    error = %err,
                                    "cue sidecar unreadable; indexing directory files normally"
                                );
                            }
                        }
                    }
                }
            }
            Ok((dirs, files, cues))
        })
        .await;
        let (subdirs, audio_files, dir_cues) = match listing {
            Ok(pair) => pair,
            // Temporarily unavailable mount / permission issue: log and
            // leave catalog entries alone (design.md Decision 3;
            // library-availability-resilience Decision 1: a failed walk
            // proves nothing about file existence).
            Err(err) => {
                report.errors.push(err);
                walk_errors += 1;
                if walk_errors == 1 {
                    // Early degraded signal (task-5.2 drill round 4):
                    // planning reads the state on every refill, and the
                    // walk can crawl through mount timeouts for minutes —
                    // the signal must not wait for walk end.
                    mark_root_degraded_now(base, "walk enumeration error");
                }
                continue;
            }
        };
        stack.extend(subdirs);
        // Parse this directory's cue sidecars once (change:
        // cue-segment-tracks): a non-split cue maps its referenced
        // audio basename to the segment plan; per-track-FILE (already
        // split) and single-track cues map to nothing; a malformed cue
        // is reported and the directory's files index as before.
        let mut cue_by_basename: HashMap<String, crate::cuesheet::CueParse> = HashMap::new();
        for (cue_path, cue_bytes) in &dir_cues {
            let text = crate::cuesheet::decode(cue_bytes);
            let parsed = crate::cuesheet::parse_cue(&text);
            // A non-split cue maps its referenced audio basename to the
            // segment plan; clone the name so `parsed` can move into the
            // map below.
            let seg_ref = match &parsed {
                crate::cuesheet::CueParse::Segment { file_name, .. } => Some(file_name.clone()),
                _ => None,
            };
            if let Some(file_name) = seg_ref {
                let ref_base = Path::new(&file_name)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| file_name.clone());
                cue_by_basename.insert(ref_base, parsed);
            } else if let crate::cuesheet::CueParse::Malformed(reason) = &parsed {
                tracing::warn!(
                    cue = %cue_path.display(),
                    reason = %reason,
                    "malformed cue sidecar; indexing directory files as single tracks"
                );
            }
        }
        for path in audio_files {
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            seen.insert(rel.clone());
            let basename = path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let cue = cue_by_basename.get(&basename);
            match scan_file(pool, root, &rel, &path, cue).await {
                Ok(Outcome::Added(track_id)) => {
                    report.added += 1;
                    report.discovered.push(track_id);
                }
                Ok(Outcome::Updated(track_id)) => {
                    report.updated += 1;
                    report.discovered.push(track_id);
                }
                Ok(Outcome::Segmented(track_ids, was_new)) => {
                    if was_new {
                        report.added += 1;
                    } else {
                        report.updated += 1;
                    }
                    report.discovered.extend(track_ids);
                }
                Ok(Outcome::Unchanged) => report.unchanged += 1,
                Err(err) => {
                    report.skipped += 1;
                    tracing::warn!(error = %err, "skipping file");
                }
            }
        }
    }
    if walk_errors == 0 {
        mark_missing_unavailable(pool, root, &seen).await;
    } else {
        tracing::warn!(
            root = %root.path.display(),
            errors = walk_errors,
            "root walk hit enumeration errors; unavailability marking skipped, catalog entries left untouched"
        );
    }
    record_root_health(pool, root, walk_errors).await;
    report
}

/// Mark file sources under `root` that were not seen in this walk as
/// unavailable (kept for history; logical track survives via other sources).
async fn mark_missing_unavailable(
    pool: &SqlitePool,
    root: &RootConfig,
    seen: &std::collections::HashSet<String>,
) {
    let root_str = root.path.to_string_lossy().to_string();
    let existing: Vec<(String,)> = match sqlx::query_as(
        "SELECT rel_path FROM file_sources WHERE root_path = ? AND unavailable_at IS NULL",
    )
    .bind(&root_str)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::error!(error = %err, "failed to load sources for removal marking");
            return;
        }
    };
    for (rel,) in existing {
        if !seen.contains(&rel) {
            let _ = sqlx::query(
                "UPDATE file_sources SET unavailable_at = ? WHERE root_path = ? AND rel_path = ?",
            )
            .bind(now_ms())
            .bind(&root_str)
            .bind(&rel)
            .execute(pool)
            .await;
            tracing::info!(root = %root_str, rel = %rel, "source marked unavailable");
        }
    }
}

enum Outcome {
    /// Source newly indexed; payload = the logical track id (fill hook:
    /// change degraded-mode-caching, design Decision 4 — scan discoveries
    /// enqueue warm-set fill).
    Added(String),
    /// Source changed (size/mtime/metadata); payload = track id.
    Updated(String),
    Unchanged,
    /// Source indexed as per-track segments of one non-split cue file
    /// (change: cue-segment-tracks). Payload = (segment track ids for the
    /// fill hook, whether the file source was newly inserted).
    Segmented(Vec<String>, bool),
}

/// True when a catalog field carries real content (non-NULL, non-blank).
fn has_text(v: &Option<String>) -> bool {
    v.as_deref().is_some_and(|s| !s.trim().is_empty())
}

/// Fill empty probed fields from the library path + filename (change:
/// metadata-completion; design.md Decisions 3–5). Tags win: only
/// empty/whitespace fields are derived, and nothing stored is ever
/// overwritten — the COALESCE-empty-only backfill on the update path
/// enforces the same invariant at the SQL layer.
fn fill_derived(probed: &mut ProbedAudio, rel: &str, path: &Path) {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().trim().to_string())
        .unwrap_or_default();
    let parts: Vec<&str> = rel.split('/').collect();
    let dir_segs: Vec<String> = parts[..parts.len() - 1].iter().map(|s| s.to_string()).collect();
    let (dir_artist, dir_album) = crate::pathmeta::derive_from_dirs(&dir_segs, &stem);
    let names = crate::pathmeta::parse_filename(&stem, dir_artist.as_deref());
    if !has_text(&probed.artist) {
        probed.artist = dir_artist.or(names.artist);
    }
    if !has_text(&probed.album) {
        probed.album = dir_album;
    }
    if !has_text(&probed.title) {
        probed.title = names.title;
    }
}

/// One existing `file_sources` row as the scan sees it, joined with its
/// (possibly absent — segmented files carry NULL) logical track's display
/// fields. `duration_ms` rides along so an unchanged segmented file can be
/// re-derived probe-free (change: cue-segment-tracks).
type ExistingRow = (
    String,
    Option<String>,
    i64,
    i64,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

/// Insert a provisional logical track from probed metadata and return its
/// id. Shared by the new-file path and the segmented→single re-derivation
/// in the changed path (change: cue-segment-tracks).
async fn insert_provisional_track(
    pool: &SqlitePool,
    probed: &ProbedAudio,
    rel: &str,
) -> Result<String, String> {
    let track_id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO logical_tracks (id, artist, album, title, genre, year, \
         recording_mbid, artist_mbid, release_mbid, release_group_mbid, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&track_id)
    .bind(probed.artist.as_deref())
    .bind(probed.album.as_deref())
    .bind(probed.title.as_deref())
    .bind(probed.genre.as_deref())
    .bind(probed.year)
    .bind(probed.recording_mbid.as_deref())
    .bind(probed.artist_mbid.as_deref())
    .bind(probed.release_mbid.as_deref())
    .bind(probed.release_group_mbid.as_deref())
    .bind(now_ms())
    .bind(now_ms())
    .execute(pool)
    .await
    .map_err(|e| format!("db track insert {rel}: {e}"))?;
    Ok(track_id)
}

/// Whether `source_id` already has segment rows (change:
/// cue-segment-tracks idempotency: an unchanged segmented file is a
/// no-op on rescan, not re-derived).
async fn segments_exist(pool: &SqlitePool, source_id: &str) -> Result<bool, String> {
    let row: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM track_segments WHERE file_source_id = ? LIMIT 1")
        .bind(source_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("db segments check: {e}"))?;
    Ok(row.is_some())
}

/// Create one logical track per cue segment plus its `track_segments`
/// row (offsets into `source_id`; the final segment ends at
/// `duration_ms`). Identity: cue TITLE/PERFORMER win, album-level cue
/// headers and path/file derivation fill the gaps (design Decision 2).
/// Segment tracks carry no group key — dedupe iterates sources, and a
/// segment track has none pointing at it, so it never auto-groups
/// (Decision 4). MBIDs stay NULL: cues carry none (design Non-Goals).
#[allow(clippy::too_many_arguments)]
async fn insert_segment_tracks(
    pool: &SqlitePool,
    source_id: &str,
    rel: &str,
    path: &Path,
    probed: &ProbedAudio,
    segments: &[crate::cuesheet::CueSegment],
    duration_ms: i64,
    album_title: Option<&str>,
    album_performer: Option<&str>,
) -> Result<Vec<String>, String> {
    // Path/filename fallbacks — the same derivation fill_derived uses.
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().trim().to_string())
        .unwrap_or_default();
    let parts: Vec<&str> = rel.split('/').collect();
    let dir_segs: Vec<String> = parts[..parts.len() - 1]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let (dir_artist, dir_album) = crate::pathmeta::derive_from_dirs(&dir_segs, &stem);
    let names = crate::pathmeta::parse_filename(&stem, dir_artist.as_deref());

    let ends = crate::cuesheet::segment_ends(segments, duration_ms.max(0) as u64);
    let mut ids = Vec::with_capacity(segments.len());
    for (seg, end_ms) in segments.iter().zip(ends.iter()) {
        let title: Option<&str> = seg
            .title
            .as_deref()
            .or(album_title)
            .or(names.title.as_deref())
            .or(probed.title.as_deref());
        let artist: Option<&str> = seg
            .performer
            .as_deref()
            .or(album_performer)
            .or(dir_artist.as_deref())
            .or(names.artist.as_deref())
            .or(probed.artist.as_deref());
        let album: Option<&str> = album_title
            .or(probed.album.as_deref())
            .or(dir_album.as_deref());
        let track_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO logical_tracks (id, group_key, artist, album, title, genre, year, \
             created_at, updated_at) VALUES (?, NULL, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&track_id)
        .bind(artist)
        .bind(album)
        .bind(title)
        .bind(probed.genre.as_deref())
        .bind(probed.year)
        .bind(now_ms())
        .bind(now_ms())
        .execute(pool)
        .await
        .map_err(|e| format!("db segment track insert {rel}: {e}"))?;
        sqlx::query(
            "INSERT INTO track_segments (track_id, file_source_id, start_ms, end_ms) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(&track_id)
        .bind(source_id)
        .bind(seg.start_ms as i64)
        .bind(*end_ms as i64)
        .execute(pool)
        .await
        .map_err(|e| format!("db segment row insert {rel}: {e}"))?;
        ids.push(track_id);
    }
    Ok(ids)
}

/// Index a non-split cue album file as per-track segments (change:
/// cue-segment-tracks, design Decisions 1–3). One logical track per cue
/// track + a `track_segments` row each; the file source's `track_id` goes
/// NULL (the file is not a single track). A previously indexed whole-album
/// track is superseded: its source association goes away and it retires
/// sourceless — the existing "no playable source" 404 semantics — with
/// history rows untouched.
///
/// Idempotent: an unchanged, already-segmented source is a no-op. A
/// changed source re-probes and re-derives (stale segments retire — they
/// lose their `track_segments` row and go sourceless). An unchanged source
/// that was a single track before cue support (the migration case) derives
/// from a fresh probe. `Ok(None)` = the cue's offsets the file cannot
/// supply: index it as a single track instead.
#[allow(clippy::too_many_arguments)]
async fn segment_cue_file(
    pool: &SqlitePool,
    root: &RootConfig,
    rel: &str,
    path: &Path,
    size: i64,
    mtime: i64,
    existing: Option<&ExistingRow>,
    segments: &[crate::cuesheet::CueSegment],
    album_title: Option<&str>,
    album_performer: Option<&str>,
) -> Result<Option<Outcome>, String> {
    // Existing-row facts (indices per ExistingRow; title/artist/album at
    // 6..8 are not needed — the cue carries segment identity).
    let (old_source_id, old_track_id, old_size, old_mtime, old_unavailable) = match existing {
        Some(r) => (Some(r.0.clone()), r.1.clone(), r.2, r.3, r.9),
        None => (None, None, 0, 0, None),
    };
    let unchanged = old_source_id.is_some() && old_size == size && old_mtime == mtime;

    // Idempotent no-op: unchanged and already segmented (steady-state
    // rescan stays probe-free).
    if unchanged
        && old_track_id.is_none()
        && segments_exist(pool, old_source_id.as_deref().unwrap()).await?
    {
        return Ok(Some(Outcome::Unchanged));
    }

    // Probe for segment metadata (genre/year/album fallbacks) + duration.
    let probe_path = path.to_path_buf();
    let mut probed = run_blocking(move || probe(&probe_path)).await?;
    fill_derived(&mut probed, rel, path);

    // Offsets the file cannot supply (duration at/before the last track
    // start): fall back to single-track indexing.
    let last_start = segments.last().map(|s| s.start_ms as i64).unwrap_or(0);
    if probed.duration_ms <= last_start {
        tracing::warn!(
            rel = %rel,
            duration_ms = probed.duration_ms,
            last_start,
            "cue offsets exceed the file duration; indexing as a single track"
        );
        return Ok(None);
    }

    let was_new = old_source_id.is_none();
    let source_id = old_source_id.unwrap_or_else(|| Uuid::new_v4().to_string());
    // Tracks this re-derivation retires: their cache artifacts can never
    // be served again (task 5.1 sweep below).
    let mut retired_tracks: Vec<String> = Vec::new();

    if was_new {
        let fp_path = path.to_path_buf();
        let fingerprint = run_blocking(move || sampled_fingerprint(&fp_path)).await?;
        sqlx::query(
            "INSERT INTO file_sources (id, track_id, root_path, rel_path, format, encoding, \
             bitrate, size_bytes, mtime, fingerprint, duration_ms, added_at) \
             VALUES (?, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&source_id)
        .bind(root.path.to_string_lossy().as_ref())
        .bind(rel)
        .bind(probed.format.as_deref())
        .bind(probed.encoding.as_deref())
        .bind(probed.bitrate)
        .bind(size)
        .bind(mtime)
        .bind(fingerprint)
        .bind(probed.duration_ms)
        .bind(now_ms())
        .execute(pool)
        .await
        .map_err(|e| format!("db segmented source insert {rel}: {e}"))?;
    } else {
        // Retire any stale segments (re-derivation) and detach the single
        // track association; refresh the row when the file changed.
        let stale: Vec<(String,)> = sqlx::query_as(
            "SELECT track_id FROM track_segments WHERE file_source_id = ?",
        )
        .bind(&source_id)
        .fetch_all(pool)
        .await
        .map_err(|e| format!("db list stale segments {rel}: {e}"))?;
        retired_tracks.extend(stale.into_iter().map(|(id,)| id));
        sqlx::query("DELETE FROM track_segments WHERE file_source_id = ?")
            .bind(&source_id)
            .execute(pool)
            .await
            .map_err(|e| format!("db retire segments {rel}: {e}"))?;
        if unchanged {
            sqlx::query(
                "UPDATE file_sources SET track_id = NULL, unavailable_at = NULL WHERE id = ?",
            )
            .bind(&source_id)
            .execute(pool)
            .await
            .map_err(|e| format!("db detach source {rel}: {e}"))?;
        } else {
            let fp_path = path.to_path_buf();
            let fingerprint = run_blocking(move || sampled_fingerprint(&fp_path)).await?;
            sqlx::query(
                "UPDATE file_sources SET track_id = NULL, size_bytes = ?, mtime = ?, \
                 fingerprint = ?, duration_ms = ?, format = ?, encoding = ?, bitrate = ?, \
                 unavailable_at = NULL WHERE id = ?",
            )
            .bind(size)
            .bind(mtime)
            .bind(fingerprint)
            .bind(probed.duration_ms)
            .bind(probed.format.as_deref())
            .bind(probed.encoding.as_deref())
            .bind(probed.bitrate)
            .bind(&source_id)
            .execute(pool)
            .await
            .map_err(|e| format!("db segmented source update {rel}: {e}"))?;
        }
    }
    let _ = old_unavailable;

    let ids = insert_segment_tracks(
        pool,
        &source_id,
        rel,
        path,
        &probed,
        segments,
        probed.duration_ms,
        album_title,
        album_performer,
    )
    .await?;

    // Orphan sweep (task 5.1): the superseded single track (a whole-album
    // giant replaced by its segments) and any stale segment set from
    // re-derivation can never be served again — reclaim their cache
    // artifacts now instead of waiting for LRU pressure.
    retired_tracks.extend(old_track_id);
    sweep_retired_artifacts(pool, retired_tracks).await;
    Ok(Some(Outcome::Segmented(ids, was_new)))
}

/// Best-effort artifact sweep for retired tracks (task 5.1): a failed
/// sweep leaves dead weight for LRU pressure / startup reconciliation;
/// it never fails the scan.
async fn sweep_retired_artifacts(pool: &SqlitePool, track_ids: Vec<String>) {
    if track_ids.is_empty() {
        return;
    }
    match crate::warmcache::sweep_track_artifacts(pool, &track_ids).await {
        Ok(n) if n > 0 => tracing::info!(
            tracks = track_ids.len(),
            reclaimed = n,
            "retired track artifacts reclaimed"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "retired artifact sweep failed"),
    }
}

async fn scan_file(
    pool: &SqlitePool,
    root: &RootConfig,
    rel: &str,
    path: &Path,
    cue: Option<&crate::cuesheet::CueParse>,
) -> Result<Outcome, String> {
    let stat_path = path.to_path_buf();
    let meta = run_blocking(move || {
        fs::metadata(&stat_path).map_err(|e| format!("stat {}: {e}", stat_path.display()))
    })
    .await?;
    let size = meta.len() as i64;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default();

    let existing: Option<ExistingRow> = sqlx::query_as(
        "SELECT f.id, f.track_id, f.size_bytes, f.mtime, f.fingerprint, \
         f.duration_ms, t.title, t.artist, t.album, f.unavailable_at \
         FROM file_sources f LEFT JOIN logical_tracks t ON t.id = f.track_id \
         WHERE f.root_path = ? AND f.rel_path = ?",
    )
    .bind(root.path.to_string_lossy().as_ref())
    .bind(rel)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("db lookup {rel}: {e}"))?;

    // Cue interception (change: cue-segment-tracks): a non-split cue
    // sidecar describing this file segments it instead of single-track
    // indexing. `Ok(None)` means the cue's offsets the file cannot
    // supply — fall through to single-track indexing. Its idempotency
    // lives in segment_cue_file.
    if let Some(crate::cuesheet::CueParse::Segment {
        segments,
        album_title,
        album_performer,
        ..
    }) = cue
    {
        if let Some(outcome) = segment_cue_file(
            pool,
            root,
            rel,
            path,
            size,
            mtime,
            existing.as_ref(),
            segments,
            album_title.as_deref(),
            album_performer.as_deref(),
        )
        .await?
        {
            return Ok(outcome);
        }
    }

    if let Some((
        id,
        track_id,
        old_size,
        old_mtime,
        old_fp,
        _old_duration,
        track_title,
        track_artist,
        track_album,
        old_unavailable,
    )) = existing
    {
        // Unchanged = size+mtime match AND the catalogued track carries
        // all three display fields. An empty artist/album/title (legacy
        // untagged row) re-probes so tag/derivation healing can land on a
        // later scan (change: metadata-completion, design Decision 5).
        if old_size == size
            && old_mtime == mtime
            && has_text(&track_title)
            && has_text(&track_artist)
            && has_text(&track_album)
        {
            // Re-discovery clears a stale unavailable flag even when the
            // file itself is unchanged (library-availability-resilience,
            // Decision 2): recovery must not require the file to change or
            // a metadata re-probe. One indexed UPDATE; the early return
            // above the probe keeps recovery probe-free by construction.
            if old_unavailable.is_some() {
                if let Err(err) =
                    sqlx::query("UPDATE file_sources SET unavailable_at = NULL WHERE id = ?")
                        .bind(&id)
                        .execute(pool)
                        .await
                {
                    tracing::error!(
                        rel = %rel,
                        error = %err,
                        "failed to clear unavailable flag on re-discovery"
                    );
                } else {
                    tracing::info!(
                        rel = %rel,
                        "re-discovered unchanged; unavailable flag cleared"
                    );
                }
            }
            return Ok(Outcome::Unchanged);
        }
        // ffprobe and the fingerprint read are blocking (subprocess + whole
        // file): off the workers, onto the blocking pool.
        let probe_path = path.to_path_buf();
        let mut probed = run_blocking(move || probe(&probe_path)).await?;
        fill_derived(&mut probed, rel, path);
        let fp_path = path.to_path_buf();
        let fingerprint = run_blocking(move || sampled_fingerprint(&fp_path)).await?;
        sqlx::query(
            "UPDATE file_sources SET size_bytes = ?, mtime = ?, fingerprint = ?, duration_ms = ?, \
             format = ?, encoding = ?, bitrate = ?, unavailable_at = NULL WHERE id = ?",
        )
        .bind(size)
        .bind(mtime)
        .bind(fingerprint)
        .bind(probed.duration_ms)
        .bind(probed.format.as_deref())
        .bind(probed.encoding.as_deref())
        .bind(probed.bitrate)
        .bind(&id)
        .execute(pool)
        .await
        .map_err(|e| format!("db update {rel}: {e}"))?;
        // A source whose track association is gone (previously segmented,
        // cue now absent — change: cue-segment-tracks) re-derives as a
        // single track: retire the stale segments, create one track and
        // reattach. Non-cue files always carry a track_id, so this is
        // the exceptional path.
        let track_id = match track_id {
            Some(t) => t,
            None => {
                let stale: Vec<(String,)> = sqlx::query_as(
                    "SELECT track_id FROM track_segments WHERE file_source_id = ?",
                )
                .bind(&id)
                .fetch_all(pool)
                .await
                .map_err(|e| format!("db list stale segments {rel}: {e}"))?;
                sqlx::query("DELETE FROM track_segments WHERE file_source_id = ?")
                    .bind(&id)
                    .execute(pool)
                    .await
                    .map_err(|e| format!("db retire segments {rel}: {e}"))?;
                let new_track = insert_provisional_track(pool, &probed, rel).await?;
                sqlx::query("UPDATE file_sources SET track_id = ? WHERE id = ?")
                    .bind(&new_track)
                    .bind(&id)
                    .execute(pool)
                    .await
                    .map_err(|e| format!("db reattach {rel}: {e}"))?;
                // Orphan sweep (task 5.1): the retired segments can never
                // be served again — reclaim their artifacts.
                sweep_retired_artifacts(
                    pool,
                    stale.into_iter().map(|(t,)| t).collect(),
                )
                .await;
                new_track
            }
        };
        // Backfill metadata the logical track does not have yet (an
        // existing value is never overwritten): title/artist/album/genre/
        // year plus MBID identities. This is also how legacy NULL-title
        // rows heal on rescan (the re-probe above).
        sqlx::query(
            "UPDATE logical_tracks SET \
               title = COALESCE(NULLIF(TRIM(title), ''), ?), \
               artist = COALESCE(NULLIF(TRIM(artist), ''), ?), \
               album = COALESCE(NULLIF(TRIM(album), ''), ?), \
               genre = COALESCE(NULLIF(TRIM(genre), ''), ?), \
               year = COALESCE(year, ?), \
               recording_mbid = COALESCE(recording_mbid, ?), \
               artist_mbid = COALESCE(artist_mbid, ?), \
               release_mbid = COALESCE(release_mbid, ?), \
               release_group_mbid = COALESCE(release_group_mbid, ?), \
               updated_at = ? WHERE id = ?",
        )
        .bind(probed.title.as_deref())
        .bind(probed.artist.as_deref())
        .bind(probed.album.as_deref())
        .bind(probed.genre.as_deref())
        .bind(probed.year)
        .bind(probed.recording_mbid.as_deref())
        .bind(probed.artist_mbid.as_deref())
        .bind(probed.release_mbid.as_deref())
        .bind(probed.release_group_mbid.as_deref())
        .bind(now_ms())
        .bind(&track_id)
        .execute(pool)
        .await
        .map_err(|e| format!("db mbid backfill {rel}: {e}"))?;
        let _ = old_fp;
        return Ok(Outcome::Updated(track_id));
    }

    // ffprobe and the fingerprint read are blocking (subprocess + whole
    // file): off the workers, onto the blocking pool.
    let probe_path = path.to_path_buf();
    let mut probed = run_blocking(move || probe(&probe_path)).await?;
    fill_derived(&mut probed, rel, path);
    let fp_path = path.to_path_buf();
    let fingerprint = run_blocking(move || sampled_fingerprint(&fp_path)).await?;
    let source_id = Uuid::new_v4().to_string();
    // Provisional logical track first (FK on file_sources.track_id);
    // dedupe (2.3) consolidates tracks afterwards.
    let track_id = insert_provisional_track(pool, &probed, rel).await?;
    let insert_res = sqlx::query(
        "INSERT INTO file_sources (id, track_id, root_path, rel_path, format, encoding, bitrate, \
         size_bytes, mtime, fingerprint, duration_ms, added_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(source_id)
    .bind(&track_id)
    .bind(root.path.to_string_lossy().as_ref())
    .bind(rel)
    .bind(probed.format)
    .bind(probed.encoding)
    .bind(probed.bitrate)
    .bind(size)
    .bind(mtime)
    .bind(fingerprint)
    .bind(probed.duration_ms)
    .bind(now_ms())
    .execute(pool)
    .await;
    if let Err(err) = insert_res {
        // Defense in depth: scan serialization (SCAN_GUARD) should make
        // this unreachable, but a UNIQUE violation means another walker
        // won the row between our existence check and insert. Treat the
        // file as handled, drop the orphaned provisional track (nothing
        // references it — a playable track needs a source), and move on.
        if err.to_string().contains("UNIQUE constraint failed") {
            let _ = sqlx::query("DELETE FROM logical_tracks WHERE id = ?")
                .bind(&track_id)
                .execute(pool)
                .await;
            return Ok(Outcome::Unchanged);
        }
        return Err(format!("db insert {rel}: {err}"));
    }
    Ok(Outcome::Added(track_id))
}

/// Scan all configured roots (used by startup background task and manual
/// trigger; scheduled/watch-driven rescans land with task 2.2), then run the
/// dedupe pass over the resulting sources, then trigger enrichment for any
/// newly indexed MBIDs (task 8.2: runs after each completed library index).
pub async fn scan_all_roots(
    pool: &SqlitePool,
    roots: &[RootConfig],
    enrich: &crate::config::EnrichmentConfig,
    fill: Option<&crate::warmset::FillService>,
) -> Vec<ScanReport> {
    let mut reports = Vec::new();
    for root in roots {
        let mode = root.watcher;
        let report = scan_root(pool, root).await;
        if let Some(f) = fill {
            f.enqueue_discovered(&report.discovered);
        }
        tracing::info!(
            root = %root.path.display(),
            watcher = ?mode,
            added = report.added,
            updated = report.updated,
            unchanged = report.unchanged,
            skipped = report.skipped,
            "scan complete"
        );
        reports.push(report);
    }
    let local_roots: Vec<String> = roots
        .iter()
        .filter(|r| r.kind == crate::config::RootKind::Local)
        .map(|r| r.path.to_string_lossy().to_string())
        .collect();
    let dedupe = crate::dedupe::dedupe_pass(pool, &local_roots).await;
    if dedupe.merged_groups > 0 || dedupe.review_opened > 0 {
        tracing::info!(
            merged_groups = dedupe.merged_groups,
            merged_sources = dedupe.merged_sources,
            review_opened = dedupe.review_opened,
            "dedupe pass complete"
        );
    }
    let enqueued = crate::enrich::trigger_after_index(pool, enrich).await;
    if enqueued > 0 {
        tracing::info!(enqueued, "enrichment triggered after index");
    }
    reports
}

/// Spawn the startup scan off the request path.
pub fn spawn_startup_scan(
    pool: SqlitePool,
    roots: Vec<RootConfig>,
    enrich: crate::config::EnrichmentConfig,
    fill: Option<std::sync::Arc<crate::warmset::FillService>>,
) {
    if roots.is_empty() {
        return;
    }
    tokio::spawn(async move {
        scan_all_roots(&pool, &roots, &enrich, fill.as_deref()).await;
    });
}

/// Directory snapshot for NAS polling: rel path -> (size, mtime).
fn dir_snapshot_blocking(root: &Path) -> std::collections::HashMap<String, (i64, i64)> {
    let mut map = std::collections::HashMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                match entry.file_type() {
                    Ok(ft) if ft.is_dir() => stack.push(path),
                    Ok(ft) if ft.is_file() => {
                        let rel = path
                            .strip_prefix(root)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        if let Ok(meta) = fs::metadata(&path) {
                            let size = meta.len() as i64;
                            let mtime = meta
                                .modified()
                                .ok()
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_millis() as i64)
                                .unwrap_or_default();
                            map.insert(rel, (size, mtime));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    map
}

/// Polling wrapper: the walk runs on the blocking pool — same contract as
/// the scan path. A poll tick on a slow mount must never park a runtime
/// worker; the spawn-time first snapshot walked the whole tree
/// synchronously and froze the server the same way the startup scan did.
async fn dir_snapshot(root: &Path) -> std::collections::HashMap<String, (i64, i64)> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || dir_snapshot_blocking(&root))
        .await
        .unwrap_or_else(|err| {
            tracing::error!(error = %err, "directory snapshot task failed");
            std::collections::HashMap::new()
        })
}

/// Spawn rescan machinery off the request path:
/// - scheduled full scans of all roots (`schedule_secs`);
/// - per-root change detection: native OS watcher for local roots
///   (inotify / FSEvents / ReadDirectoryChangesW via `notify`), directory
///   polling for NAS / poll-mode roots;
/// - debounced rescan of the affected root on change.
pub fn spawn_rescan_scheduler(
    pool: SqlitePool,
    roots: Vec<RootConfig>,
    schedule_secs: u64,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    enrich: crate::config::EnrichmentConfig,
    fill: Option<std::sync::Arc<crate::warmset::FillService>>,
) {
    if roots.is_empty() {
        return;
    }
    let handle = tokio::runtime::Handle::current();

    // Scheduled full rescan. The first tick waits one full interval: the
    // startup scan (spawn_startup_scan) owns t=0, and two concurrent
    // scans would race the provisional track check-then-insert (a losing
    // scan leaves an orphaned source-less track).
    {
        let pool = pool.clone();
        let roots = roots.clone();
        let enrich = enrich.clone();
        let shutdown = shutdown.clone();
        let fill = fill.clone();
        let period = std::time::Duration::from_secs(schedule_secs);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval_at(
                tokio::time::Instant::now() + period,
                period,
            );
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                scan_all_roots(&pool, &roots, &enrich, fill.as_deref()).await;
            }
        });
    }

    for root in roots.clone() {
        let pool = pool.clone();
        let shutdown = shutdown.clone();
        let fill = fill.clone();
        let poll = root.watcher == crate::config::WatcherMode::Poll
            || root.kind == crate::config::RootKind::Nas;
        if poll {
            // NAS / poll mode: directory diff on interval.
            tokio::spawn(async move {
                let mut prev = dir_snapshot(&root.path).await;
                // First tick waits one full interval (same reasoning as
                // the scheduled rescan): tokio's `interval` fires
                // immediately, and a t=0 diff scan would race the
                // startup scan over the same tree (real-library finding:
                // UNIQUE-constraint skips on overlapping walkers).
                let mut ticker = tokio::time::interval_at(
                    tokio::time::Instant::now()
                        + std::time::Duration::from_secs(root.poll_interval_secs),
                    std::time::Duration::from_secs(root.poll_interval_secs),
                );
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticker.tick().await;
                    if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let now = dir_snapshot(&root.path).await;
                    // A degraded root rescans even when the listing is
                    // unchanged (task-5.2 drill round 4b): recovery must
                    // not depend on content changing. A static library
                    // behind a cache-served identical snapshot never diffs,
                    // and the root then stayed Degraded until the hourly
                    // scheduled rescan — queue planning restricted the
                    // whole time. While Degraded, each poll tick forces a
                    // scan: clean → Ok (recovery); still failing → stays
                    // Degraded and retries next tick.
                    if now != prev || root_health(&root.path).state == RootHealth::Degraded {
                        prev = now;
                        let report = scan_root(&pool, &root).await;
                        if let Some(f) = &fill {
                            f.enqueue_discovered(&report.discovered);
                        }
                    }
                }
            });
        } else if root.watcher != crate::config::WatcherMode::Off {
            // Native watcher thread with debounce; scans run on the runtime.
            let handle = handle.clone();
            std::thread::spawn(move || {
                let (tx, rx) = mpsc::channel::<notify::Result<notify::Event>>();
                let mut watcher = match notify::recommended_watcher(move |res| {
                    let _ = tx.send(res);
                }) {
                    Ok(w) => w,
                    Err(err) => {
                        tracing::error!(error = %err, root = %root.path.display(), "watcher unavailable");
                        return;
                    }
                };
                use notify::Watcher as _;
                if watcher
                    .watch(&root.path, notify::RecursiveMode::Recursive)
                    .is_err()
                {
                    tracing::error!(root = %root.path.display(), "watcher watch failed");
                    return;
                }
                loop {
                    match rx.recv_timeout(std::time::Duration::from_secs(1)) {
                        Ok(Ok(_event)) => {
                            // Debounce: drain events for 500ms, then scan once.
                            let mut quiet = false;
                            while !quiet {
                                quiet = true;
                                while let Ok(Ok(_)) = rx.recv_timeout(std::time::Duration::from_millis(500))
                                {
                                    quiet = false;
                                }
                            }
                            if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                                break;
                            }
                            let pool = pool.clone();
                            let root = root.clone();
                            let fill = fill.clone();
                            handle.block_on(async move {
                                let report = scan_root(&pool, &root).await;
                                if let Some(f) = &fill {
                                    f.enqueue_discovered(&report.discovered);
                                }
                            });
                        }
                        Ok(Err(err)) => tracing::warn!(error = %err, "watcher event error"),
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_audio(path: &Path, title: &str, artist: &str) {
        make_audio_full(path, title, artist, "Test Album", 2);
    }

    fn make_audio_full(path: &Path, title: &str, artist: &str, album: &str, duration_s: u32) {
        make_audio_with_extras(path, title, artist, album, duration_s, &[]);
    }

    /// Fixture with extra tag pairs (MBID spellings, case variants, ...).
    fn make_audio_with_extras(
        path: &Path,
        title: &str,
        artist: &str,
        album: &str,
        duration_s: u32,
        extras: &[(&str, String)],
    ) {
        let mut args: Vec<String> = vec![
            "-v".into(),
            "error".into(),
            "-y".into(),
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!("sine=frequency=440:duration={duration_s}"),
            "-metadata".into(),
            format!("title={title}"),
            "-metadata".into(),
            format!("artist={artist}"),
            "-metadata".into(),
            format!("album={album}"),
            "-metadata".into(),
            "genre=Test Genre".into(),
            "-metadata".into(),
            "date=2020".into(),
        ];
        for (key, value) in extras {
            args.push("-metadata".into());
            args.push(format!("{key}={value}"));
        }
        args.push(path.to_str().unwrap().to_string());
        let status = Command::new("ffmpeg").args(&args).status().expect("ffmpeg available");
        assert!(status.success(), "ffmpeg fixture generation failed");
    }

    #[test]
    fn normalize_mbid_accepts_common_spellings_and_drops_garbage() {
        let canonical = "11111111-2222-3333-4444-555555555555";
        for spelling in [
            canonical,
            &canonical.to_uppercase(),
            &format!("{{{canonical}}}"),
            &canonical.replace('-', ""),
            &format!("urn:uuid:{canonical}"),
            &format!("  {canonical}  "),
        ] {
            assert_eq!(
                crate::indexer::normalize_mbid(spelling).as_deref(),
                Some(canonical),
                "spelling {spelling:?}"
            );
        }
        assert_eq!(crate::indexer::normalize_mbid("not-a-uuid"), None);
        assert_eq!(crate::indexer::normalize_mbid(""), None);
    }

    #[tokio::test]
    async fn mbid_tags_are_extracted_and_stored_canonical() {
        let dir = std::env::temp_dir().join(format!("locast-mbid-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        // Mixed tag-name spellings and UUID cases, as different taggers emit.
        let rec = "AABBCCDD-EEFF-0011-2233-445566778899";
        let artist = "12345678-1234-1234-1234-123456789abc";
        let release_group = "{99887766-5544-3322-1100-aabbccddeeff}";
        make_audio_with_extras(
            &root.join("t.flac"),
            "Tagged",
            "Band",
            "Album",
            2,
            &[
                ("musicbrainz_recordingid", rec.to_string()),
                ("MUSICBRAINZ_ARTISTID", artist.to_uppercase()),
                ("MusicBrainz Album Id", "00000000-1111-2222-3333-444455556666".into()),
                ("musicbrainz_releasegroupid", release_group.to_string()),
                ("musicbrainz_trackid", "garbage-not-a-uuid".into()),
            ],
        );
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg_root = crate::config::RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: crate::config::WatcherMode::Off,
            poll_interval_secs: 300,
        };
        crate::indexer::scan_all_roots(&pool, &[cfg_root], &crate::config::EnrichmentConfig::default(), None).await;

        let row: (Option<String>, Option<String>, Option<String>, Option<String>) =
            sqlx::query_as(
                "SELECT recording_mbid, artist_mbid, release_mbid, release_group_mbid \
                 FROM logical_tracks",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            row.0.as_deref(),
            Some("aabbccdd-eeff-0011-2233-445566778899"),
            "recording MBID stored canonical: {row:?}"
        );
        assert_eq!(
            row.1.as_deref(),
            Some("12345678-1234-1234-1234-123456789abc"),
            "artist MBID (uppercase spelling) stored canonical: {row:?}"
        );
        assert_eq!(row.2.as_deref(), Some("00000000-1111-2222-3333-444455556666"));
        assert_eq!(
            row.3.as_deref(),
            Some("99887766-5544-3322-1100-aabbccddeeff"),
            "braced release-group MBID stored canonical: {row:?}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn mbid_equality_resolves_differing_tag_spellings() {
        let dir = std::env::temp_dir().join(format!("locast-mbid-eq-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        // Same recording MBID, different tag spellings (recordingid vs
        // legacy trackid, plain vs braced/upper UUID) AND differing text
        // tags (remaster title) — text grouping cannot see these; MBID
        // equality must resolve them into one logical track.
        let rec = "aabbccdd-eeff-0011-2233-445566778899";
        make_audio_with_extras(
            &root.join("a.flac"),
            "Same Song",
            "Mötley Crüe",
            "Album X",
            2,
            &[("musicbrainz_recordingid", rec.into())],
        );
        make_audio_with_extras(
            &root.join("b.flac"),
            "Same Song (Remaster)",
            "MOTLEY CRUE",
            "Album X (Deluxe)",
            2,
            &[(
                "musicbrainz_trackid",
                format!("{{{}}}", rec.to_uppercase()),
            )],
        );
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg_root = crate::config::RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: crate::config::WatcherMode::Off,
            poll_interval_secs: 300,
        };
        crate::indexer::scan_all_roots(&pool, &[cfg_root], &crate::config::EnrichmentConfig::default(), None).await;

        // Both sources now sit on one surviving track; the donor is tombstoned.
        let (live, tombstoned): (i64, i64) = sqlx::query_as(
            "SELECT \
               (SELECT COUNT(*) FROM logical_tracks WHERE merged_into_id IS NULL), \
               (SELECT COUNT(*) FROM logical_tracks WHERE merged_into_id IS NOT NULL)",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((live, tombstoned), (1, 1), "MBID equality merged the pair");
        let (mbid, group_key): (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT recording_mbid, group_key FROM logical_tracks WHERE merged_into_id IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(mbid.as_deref(), Some(rec), "canonical MBID kept on the target");
        assert_eq!(
            group_key.as_deref(),
            Some(format!("mbid:{rec}").as_str()),
            "merge recorded under the MBID group key: {group_key:?}"
        );
        let sources_on_target: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM file_sources s JOIN logical_tracks t ON t.id = s.track_id \
             WHERE t.merged_into_id IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(sources_on_target.0, 2, "both file sources attached");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn dedupe_merges_clean_clusters_and_opens_reviews() {
        let dir = std::env::temp_dir().join(format!("locast-dedupe-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        // Clean cluster: same normalized key (case/diacritic variants), 2s vs 3s.
        make_audio_full(&root.join("a.flac"), "Same Song", "Mötley Crüe", "Album X", 2);
        make_audio_full(&root.join("b.flac"), "Same Song", "MOTLEY CRUE", "Album X", 3);
        // Suffix significance: live version stays separate.
        make_audio_full(&root.join("c.flac"), "Same Song (Live)", "Mötley Crüe", "Album X", 2);
        // Duration conflict beyond tolerance: stay separate + review.
        make_audio_full(&root.join("e.flac"), "Conflict", "Band Y", "Album Z", 2);
        make_audio_full(&root.join("f.flac"), "Conflict", "Band Y", "Album Z", 20);
        // Same artist+title, differing album: stay separate + review.
        make_audio_full(&root.join("g.flac"), "Same Song", "Mötley Crüe", "Album Y", 2);

        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let roots = vec![RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: WatcherMode::Off,
            poll_interval_secs: 300,
        }];
        crate::indexer::scan_all_roots(&pool, &roots, &crate::config::EnrichmentConfig::default(), None).await;

        let active: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM logical_tracks WHERE merged_into_id IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(active.0, 5, "merged cluster + live + album-y + conflict pair");

        let merged_sources: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM file_sources s JOIN logical_tracks t ON t.id = s.track_id \
             WHERE t.group_key IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(merged_sources.0, 2, "clean cluster merged onto one track");

        let reviews: Vec<(String,)> =
            sqlx::query_as("SELECT reason FROM dedupe_review WHERE status = 'open'")
                .fetch_all(&pool)
                .await
                .unwrap();
        let reasons: Vec<String> = reviews.into_iter().map(|(r,)| r).collect();
        assert!(reasons.contains(&"duration_conflict".to_string()), "{reasons:?}");
        assert!(reasons.contains(&"conflicting_groups".to_string()), "{reasons:?}");

        // Source removal preserves the merged logical track (other source remains).
        let merged_track: (String,) = sqlx::query_as(
            "SELECT id FROM logical_tracks WHERE group_key IS NOT NULL AND merged_into_id IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        fs::remove_file(root.join("a.flac")).unwrap();
        crate::indexer::scan_all_roots(&pool, &roots, &crate::config::EnrichmentConfig::default(), None).await;
        let remaining: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM file_sources WHERE track_id = ? AND unavailable_at IS NULL",
        )
        .bind(&merged_track.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(remaining.0, 1, "track survives via remaining source");
        let track_alive: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM logical_tracks WHERE id = ? AND merged_into_id IS NULL",
        )
        .bind(&merged_track.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(track_alive.0, 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn fixture_scan_stores_metadata_durations_fingerprints() {
        let dir = std::env::temp_dir().join(format!("locast-scan-{}", Uuid::new_v4()));
        let root_a = dir.join("a");
        let root_b = dir.join("b");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();
        make_audio(&root_a.join("one.flac"), "First Track", "Artist One");
        make_audio(&root_b.join("two.flac"), "Second Track", "Artist Two");
        fs::write(root_a.join("broken.flac"), b"definitely not audio").unwrap();

        let pool = crate::db::connect(
            dir.join("scan.db")
                .to_str()
                .unwrap(),
        )
        .await
        .unwrap();
        let roots = vec![
            RootConfig {
                path: root_a.clone(),
                kind: crate::config::RootKind::Local,
                watcher: WatcherMode::Off,
                poll_interval_secs: 300,
            },
            RootConfig {
                path: root_b.clone(),
                kind: crate::config::RootKind::Local,
                watcher: WatcherMode::Off,
                poll_interval_secs: 300,
            },
        ];
        let reports = scan_all_roots(&pool, &roots, &crate::config::EnrichmentConfig::default(), None).await;
        let total_added: usize = reports.iter().map(|r| r.added).sum();
        let total_skipped: usize = reports.iter().map(|r| r.skipped).sum();
        assert_eq!(total_added, 2, "two good files across two roots");
        assert_eq!(total_skipped, 1, "broken file skipped");

        let rows: Vec<(String, String, i64, Option<String>)> = sqlx::query_as(
            "SELECT s.rel_path, t.title, s.duration_ms, s.fingerprint FROM file_sources s \
             JOIN logical_tracks t ON t.id = s.track_id ORDER BY s.rel_path",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].0.contains("one.flac"));
        assert_eq!(rows[0].1, "First Track");
        assert!((1900..=2100).contains(&rows[0].2), "probed duration ~2s");
        assert!(rows[0].3.as_ref().map(|f| f.len() == 64).unwrap_or(false));
        assert_eq!(rows[1].1, "Second Track");

        // Second scan: unchanged (no fingerprint recompute, no updates).
        let reports2 = scan_all_roots(&pool, &roots, &crate::config::EnrichmentConfig::default(), None).await;
        let added2: usize = reports2.iter().map(|r| r.added).sum();
        let updated2: usize = reports2.iter().map(|r| r.updated).sum();
        let unchanged2: usize = reports2.iter().map(|r| r.unchanged).sum();
        assert_eq!((added2, updated2), (0, 0));
        assert_eq!(unchanged2, 2);

        // Fingerprint layers: for a >1MB file, sampled (head+tail+size)
        // differs from full (whole+size); both are 64-hex digests.
        let big = dir.join("big.bin");
        fs::write(&big, vec![7u8; 3_000_000]).unwrap();
        let sampled = sampled_fingerprint(&big).unwrap();
        let full = full_fingerprint(&big).unwrap();
        assert_eq!(sampled.len(), 64);
        assert_eq!(full.len(), 64);
        assert_ne!(sampled, full);
        // Small files: sampled head+size equals full whole+size by design.
        let small_sampled = sampled_fingerprint(&root_a.join("one.flac")).unwrap();
        let small_full = full_fingerprint(&root_a.join("one.flac")).unwrap();
        assert_eq!(small_sampled, small_full);
    }

    // ------------------------------------------------ cue segmentation

    /// Scan fixture for cue tests (change: cue-segment-tracks): a temp
    /// root + pool, scanned on demand.
    struct CueFixture {
        dir: PathBuf,
        pool: SqlitePool,
        root: PathBuf,
    }
    impl CueFixture {
        async fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("locast-{tag}-{}", Uuid::new_v4()));
            let root = dir.join("music");
            fs::create_dir_all(&root).unwrap();
            let pool = crate::db::connect(dir.join("cue.db").to_str().unwrap())
                .await
                .unwrap();
            Self { dir, pool, root }
        }
        async fn scan(&self) {
            let roots = vec![RootConfig {
                path: self.root.clone(),
                kind: crate::config::RootKind::Local,
                watcher: WatcherMode::Off,
                poll_interval_secs: 300,
            }];
            scan_all_roots(
                &self.pool,
                &roots,
                &crate::config::EnrichmentConfig::default(),
                None,
            )
            .await;
        }
    }

    /// One file, three tracks (0s / 3s / 6s) — the non-split pattern.
    const CUE_3TRACK: &str = "\
PERFORMER \"Test Artist\"
TITLE \"Test Album\"
FILE \"Album.flac\" WAVE
  TRACK 01 AUDIO
    TITLE \"Song One\"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE \"Song Two\"
    INDEX 01 00:03:00
  TRACK 03 AUDIO
    TITLE \"Song Three\"
    INDEX 01 00:06:00
";

    /// Per-track FILE entries — the already-split pattern (ignored).
    const CUE_SPLIT: &str = "\
PERFORMER \"Test Artist\"
TITLE \"Split Album\"
FILE \"01. Song A.flac\" WAVE
  TRACK 01 AUDIO
    TITLE \"Song A\"
    INDEX 01 00:00:00
FILE \"02. Song B.flac\" WAVE
  TRACK 02 AUDIO
    TITLE \"Song B\"
    INDEX 01 00:00:00
";

    /// A 10s whole-album file plus its three-track cue.
    async fn non_split_fixture(tag: &str) -> CueFixture {
        let f = CueFixture::new(tag).await;
        make_audio_full(&f.root.join("Album.flac"), "Album", "Test Artist", "Test Album", 10);
        fs::write(f.root.join("Album.cue"), CUE_3TRACK).unwrap();
        f
    }

    /// Segment rows (title, artist, start, end) ordered by start.
    async fn segment_rows(pool: &SqlitePool) -> Vec<(Option<String>, Option<String>, i64, i64)> {
        sqlx::query_as(
            "SELECT t.title, t.artist, s.start_ms, s.end_ms FROM track_segments s \
             JOIN logical_tracks t ON t.id = s.track_id ORDER BY s.start_ms",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn cue_non_split_album_indexes_as_segments() {
        let f = non_split_fixture("cueseg").await;
        f.scan().await;

        let segs = segment_rows(&f.pool).await;
        assert_eq!(segs.len(), 3, "one track per cue track");
        assert_eq!(segs[0].0.as_deref(), Some("Song One"));
        assert_eq!(segs[0].1.as_deref(), Some("Test Artist"), "cue album PERFORMER");
        assert_eq!(segs[0].2, 0);
        assert_eq!(segs[0].3, 3000, "ends at the next track's start");
        assert_eq!(segs[1].0.as_deref(), Some("Song Two"));
        assert_eq!(segs[1].2, 3000);
        assert_eq!(segs[1].3, 6000);
        assert_eq!(segs[2].0.as_deref(), Some("Song Three"));
        assert_eq!(segs[2].2, 6000);
        assert!(segs[2].3 > 6000, "final segment ends at the file duration");

        // The album file is detached from any single track.
        let detached: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM file_sources WHERE track_id IS NULL AND rel_path = 'Album.flac'",
        )
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(detached.0, 1, "the non-split file carries a NULL track_id");
        // No whole-album (giant) single track was created.
        let total_tracks: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM logical_tracks")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(total_tracks.0, 3, "only the three segment tracks exist");
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_per_track_files_are_ignored() {
        let f = CueFixture::new("cuesplit").await;
        make_audio_full(&f.root.join("01. Song A.flac"), "Song A", "Test Artist", "Split Album", 2);
        make_audio_full(&f.root.join("02. Song B.flac"), "Song B", "Test Artist", "Split Album", 2);
        fs::write(f.root.join("Split.cue"), CUE_SPLIT).unwrap();
        f.scan().await;

        // Both files index as ordinary single tracks; the cue segments nothing.
        let segs = segment_rows(&f.pool).await;
        assert!(segs.is_empty(), "a per-track-FILE cue must not segment");
        let tracks: Vec<(String,)> = sqlx::query_as(
            "SELECT t.title FROM logical_tracks t JOIN file_sources s ON s.track_id = t.id ORDER BY t.title",
        )
        .fetch_all(&f.pool)
        .await
        .unwrap();
        assert_eq!(tracks.len(), 2, "two single tracks");
        assert_eq!(tracks[0].0, "Song A");
        assert_eq!(tracks[1].0, "Song B");
        let attached: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM file_sources WHERE track_id IS NOT NULL")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(attached.0, 2);
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_uncued_long_file_stays_single_track() {
        let f = CueFixture::new("cueuncued").await;
        // A 12s file with no cue: indexed as one track (live sets / mixes).
        make_audio_full(&f.root.join("Live Set.flac"), "Live Set", "Test Artist", "Live", 12);
        f.scan().await;

        let segs = segment_rows(&f.pool).await;
        assert!(segs.is_empty(), "no cue, no segmentation");
        let tracks: Vec<(i64,)> = sqlx::query_as(
            "SELECT s.duration_ms FROM file_sources s JOIN logical_tracks t ON t.id = s.track_id",
        )
        .fetch_all(&f.pool)
        .await
        .unwrap();
        assert_eq!(tracks.len(), 1, "one single track");
        assert!(tracks[0].0 > 11000, "the long file indexes whole");
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_malformed_falls_back_to_single_track() {
        let f = CueFixture::new("cuebad").await;
        make_audio_full(&f.root.join("Live.flac"), "Live", "Test Artist", "Live", 8);
        // Bad INDEX frame (ss >= 60): unparseable.
        fs::write(
            f.root.join("Live.cue"),
            "FILE \"Live.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 01 99:99:99\n",
        )
        .unwrap();
        f.scan().await;

        let segs = segment_rows(&f.pool).await;
        assert!(segs.is_empty(), "a malformed cue must not segment");
        let attached: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM file_sources WHERE track_id IS NOT NULL AND rel_path = 'Live.flac'",
        )
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(attached.0, 1, "the file indexes as a single track");
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_migration_supersedes_existing_single_track() {
        // The production migration shape: a whole-album file already
        // indexed as one track, then a cue appears; a rescan must segment
        // it and retire the giant track (sourceless, history row intact).
        let f = CueFixture::new("cuemig").await;
        make_audio_full(&f.root.join("Album.flac"), "Album", "Test Artist", "Test Album", 10);
        f.scan().await;
        let giant: (String,) = sqlx::query_as(
            "SELECT track_id FROM file_sources WHERE rel_path = 'Album.flac'",
        )
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert!(sqlx::query_as::<_, (i64,)>("SELECT COUNT(*) FROM track_segments")
            .fetch_one(&f.pool).await.unwrap().0 == 0);

        // The cue shows up after the fact.
        fs::write(f.root.join("Album.cue"), CUE_3TRACK).unwrap();
        f.scan().await;

        let segs = segment_rows(&f.pool).await;
        assert_eq!(segs.len(), 3, "rescan re-derives the album into segments");
        let detached: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM file_sources WHERE track_id IS NULL AND rel_path = 'Album.flac'",
        )
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(detached.0, 1, "the source is detached from the giant track");
        // The giant track is sourceless (retired) but its row survives.
        let giant_sources: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM file_sources WHERE track_id = ?",
        )
        .bind(&giant.0)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(giant_sources.0, 0, "the superseded giant track has no sources");
        let giant_row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM logical_tracks WHERE id = ?")
            .bind(&giant.0)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(giant_row.0, 1, "history row intact (not deleted)");
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_rescan_is_idempotent() {
        let f = non_split_fixture("cueidem").await;
        f.scan().await;
        let first: Vec<(String,)> = sqlx::query_as("SELECT track_id FROM track_segments ORDER BY start_ms")
            .fetch_all(&f.pool)
            .await
            .unwrap();
        assert_eq!(first.len(), 3);

        // Second scan: unchanged + already segmented → no-op, same ids.
        f.scan().await;
        let second: Vec<(String,)> = sqlx::query_as("SELECT track_id FROM track_segments ORDER BY start_ms")
            .fetch_all(&f.pool)
            .await
            .unwrap();
        assert_eq!(first, second, "rescan must not churn segment ids");
        let total: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM logical_tracks")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(total.0, 3, "no duplicate tracks");
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_changed_source_rederives_and_tombstones_old_segments() {
        let f = non_split_fixture("cuechg").await;
        f.scan().await;
        let old_ids: Vec<(String,)> =
            sqlx::query_as("SELECT track_id FROM track_segments ORDER BY start_ms")
                .fetch_all(&f.pool)
                .await
                .unwrap();
        assert_eq!(old_ids.len(), 3);

        // The album file changes (a re-rip with a different duration).
        make_audio_full(&f.root.join("Album.flac"), "Album", "Test Artist", "Test Album", 15);
        f.scan().await;

        // Re-derivation probed the new duration and minted fresh segments.
        let dur: (i64,) = sqlx::query_as(
            "SELECT duration_ms FROM file_sources WHERE rel_path = 'Album.flac'",
        )
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert!(dur.0 > 12000, "the changed file's new duration was probed");
        let new_ids: Vec<(String,)> =
            sqlx::query_as("SELECT track_id FROM track_segments ORDER BY start_ms")
                .fetch_all(&f.pool)
                .await
                .unwrap();
        assert_eq!(new_ids.len(), 3);
        assert_ne!(old_ids, new_ids, "re-derivation mints fresh segment ids");

        // The old segment set is tombstoned: source association gone,
        // history rows intact (retirement never rewrites history).
        for (id,) in &old_ids {
            let rows: (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM track_segments WHERE track_id = ?",
            )
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
            assert_eq!(rows.0, 0, "old segment lost its source association");
            let alive: (i64,) =
                sqlx::query_as("SELECT COUNT(*) FROM logical_tracks WHERE id = ?")
                    .bind(id)
                    .fetch_one(&f.pool)
                    .await
                    .unwrap();
            assert_eq!(alive.0, 1, "old segment history row intact");
        }
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_dedupe_never_groups_segment_tracks() {
        let f = CueFixture::new("cuededup").await;
        // A non-split album whose first segment is titled "Song One".
        make_audio_full(&f.root.join("Album.flac"), "Album", "Test Artist", "Test Album", 10);
        fs::write(f.root.join("Album.cue"), CUE_3TRACK).unwrap();
        // A split file with metadata identical to that segment.
        make_audio_full(&f.root.join("Song One.flac"), "Song One", "Test Artist", "Test Album", 10);
        f.scan().await;

        // Dedupe buckets sources; a segment track has none pointing at it,
        // so it never enters a group — the metadata twin stays separate
        // (design Decision 4). 3 segments + 1 split track, no merges.
        let track_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM logical_tracks")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(track_count.0, 4, "segment tracks are never auto-grouped");
        let segs = segment_rows(&f.pool).await;
        assert_eq!(segs.len(), 3, "all three segments survive");
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_removed_source_retires_segments() {
        let f = non_split_fixture("cueremove").await;
        f.scan().await;
        let seg_ids: Vec<(String,)> =
            sqlx::query_as("SELECT track_id FROM track_segments")
                .fetch_all(&f.pool)
                .await
                .unwrap();
        assert_eq!(seg_ids.len(), 3);

        // The album file and its cue leave the library.
        fs::remove_file(f.root.join("Album.flac")).unwrap();
        fs::remove_file(f.root.join("Album.cue")).unwrap();
        f.scan().await;

        // The source is marked unavailable (the existing retirement path);
        // the segment history rows survive. Serving retirement is the
        // catalog/queue surface (task 3.3).
        let unavailable: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM file_sources WHERE rel_path = 'Album.flac' AND unavailable_at IS NOT NULL",
        )
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(unavailable.0, 1, "the vanished album source is unavailable");
        for (id,) in &seg_ids {
            let alive: (i64,) =
                sqlx::query_as("SELECT COUNT(*) FROM logical_tracks WHERE id = ?")
                    .bind(id)
                    .fetch_one(&f.pool)
                    .await
                    .unwrap();
            assert_eq!(alive.0, 1, "segment history row intact");
        }
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_splitified_album_rederives_to_single_tracks() {
        // "Split-ified": the single album file is replaced by per-track
        // files. The old segments retire (source unavailable) and the new
        // files index as ordinary singles — re-derived the same way.
        let f = non_split_fixture("cuesplitify").await;
        f.scan().await;
        let seg_ids: Vec<(String,)> =
            sqlx::query_as("SELECT track_id FROM track_segments")
                .fetch_all(&f.pool)
                .await
                .unwrap();
        assert_eq!(seg_ids.len(), 3);

        fs::remove_file(f.root.join("Album.flac")).unwrap();
        fs::remove_file(f.root.join("Album.cue")).unwrap();
        make_audio_full(&f.root.join("01. A.flac"), "A", "Test Artist", "Test Album", 3);
        make_audio_full(&f.root.join("02. B.flac"), "B", "Test Artist", "Test Album", 3);
        f.scan().await;

        let unavailable: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM file_sources WHERE rel_path = 'Album.flac' AND unavailable_at IS NOT NULL",
        )
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(unavailable.0, 1, "the replaced album source is unavailable");
        let singles: Vec<(String,)> = sqlx::query_as(
            "SELECT t.title FROM logical_tracks t JOIN file_sources s ON s.track_id = t.id \
             WHERE s.unavailable_at IS NULL ORDER BY t.title",
        )
        .fetch_all(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            singles,
            vec![("A".to_string(),), ("B".to_string(),)],
            "per-track files index as singles"
        );
        for (id,) in &seg_ids {
            let alive: (i64,) =
                sqlx::query_as("SELECT COUNT(*) FROM logical_tracks WHERE id = ?")
                    .bind(id)
                    .fetch_one(&f.pool)
                    .await
                    .unwrap();
            assert_eq!(alive.0, 1, "retired segment history intact");
        }
        std::fs::remove_dir_all(&f.dir).ok();
    }

    // ------------------------------------------------ catalog/queue exposure

    #[tokio::test]
    async fn cue_segments_surface_in_queue_planning() {
        let f = non_split_fixture("cuequeue").await;
        f.scan().await;

        // The queue-planning loader sees each segment as an ordinary
        // playable track with its OWN segment duration — not the album's.
        let catalog = crate::sequencer::load_catalog(&f.pool).await.unwrap();
        assert_eq!(catalog.len(), 3, "three segment tracks, no giant track");
        let mut dur_of: HashMap<String, i64> = HashMap::new();
        for t in &catalog {
            assert!(t.playable, "{} is playable", t.title.as_deref().unwrap_or("?"));
            assert_eq!(t.artist.as_deref(), Some("Test Artist"), "cue PERFORMER");
            dur_of.insert(t.title.clone().unwrap_or_default(), t.duration_ms);
        }
        assert_eq!(dur_of.get("Song One"), Some(&3000), "segment duration, not the album");
        assert_eq!(dur_of.get("Song Two"), Some(&3000));
        assert!(dur_of.get("Song Three").copied().unwrap_or(0) > 0, "tail segment");
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_segments_surface_in_catalog() {
        let f = non_split_fixture("cuecat").await;
        f.scan().await;

        let (tracks, total) = crate::catalog::list_tracks(&f.pool, 100, 0, None).await.unwrap();
        assert_eq!(total, 3, "no giant track in the catalog");
        assert_eq!(tracks.len(), 3);
        for t in &tracks {
            assert_eq!(t.source_count, 1, "each segment resolves a source");
            assert_eq!(t.available_sources, 1);
            assert_eq!(t.artist.as_deref(), Some("Test Artist"));
        }
        let mut titles: Vec<&str> = tracks.iter().filter_map(|t| t.title.as_deref()).collect();
        titles.sort();
        assert_eq!(titles, vec!["Song One", "Song Three", "Song Two"], "cue titles");
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_superseded_giant_track_is_not_playable() {
        // Migration shape: a whole-album single track is superseded by its
        // segments on rescan. The giant track's row survives (history) but
        // is sourceless — not playable; only the segments are.
        let f = CueFixture::new("cuegiant").await;
        make_audio_full(&f.root.join("Album.flac"), "Album", "Test Artist", "Test Album", 10);
        f.scan().await;
        fs::write(f.root.join("Album.cue"), CUE_3TRACK).unwrap();
        f.scan().await;

        let catalog = crate::sequencer::load_catalog(&f.pool).await.unwrap();
        let playable = catalog.iter().filter(|t| t.playable).count();
        assert_eq!(playable, 3, "only the segments are playable");
        assert!(
            catalog.iter().any(|t| !t.playable && t.title.as_deref() == Some("Album")),
            "the superseded giant track remains (unplayable) as history"
        );
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_segments_score_in_retention() {
        // The retention scan groups sources by track_id; a segmented
        // album file carries NULL track_id, so the grouping must go
        // through the track_sources view (a raw GROUP BY would fail to
        // decode the NULL group, and segments would score signal-less).
        let f = non_split_fixture("cueretention").await;
        f.scan().await;

        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT track_id FROM track_segments")
                .fetch_all(&f.pool)
                .await
                .unwrap();
        let ids: Vec<String> = rows.into_iter().map(|(id,)| id).collect();
        assert_eq!(ids.len(), 3);

        let p = crate::retention::ScoreParams::new(
            &crate::config::Config::default().cache,
            &crate::config::Config::default().sequencer,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64,
        );
        let scores = crate::retention::score_tracks(&f.pool, &ids, &p).await.unwrap();
        assert_eq!(scores.len(), 3, "every segment scores");
        for s in &scores {
            // Freshly added (album file added_at) → nonzero newness.
            assert!(s.score > 0.0, "{} scored > 0", s.track_id);
        }
        std::fs::remove_dir_all(&f.dir).ok();
    }

    #[tokio::test]
    async fn cue_supersession_sweeps_retired_artifacts() {
        // Orphan reclamation (change: cue-segment-tracks, task 5.1):
        // superseding a giant track reclaims its cache artifacts —
        // registry row + file — the moment segments replace it.
        let f = CueFixture::new("cuesweep").await;
        make_audio_full(&f.root.join("Album.flac"), "Album", "Test Artist", "Test Album", 10);
        f.scan().await;
        let giant: (String,) = sqlx::query_as(
            "SELECT track_id FROM file_sources WHERE rel_path = 'Album.flac'",
        )
        .fetch_one(&f.pool)
        .await
        .unwrap();

        // A warmed artifact for the giant track (registry row + file).
        let cache_dir = f.dir.join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let version = "ab".repeat(32);
        let key = format!("{}-192-{version}", giant.0);
        let art_path = cache_dir.join(format!("{key}.ogg"));
        std::fs::write(&art_path, b"x").unwrap();
        crate::warmcache::insert_artifact(
            &f.pool,
            &crate::warmcache::ArtifactRow {
                cache_key: key,
                track_id: giant.0.clone(),
                quality: 192,
                source_version: version,
                size_bytes: 1,
                path: art_path.to_string_lossy().to_string(),
                warmed_at: 0,
                last_served_at: None,
            },
        )
        .await
        .unwrap();

        // The cue appears → rescan segments the album, superseding the giant.
        fs::write(f.root.join("Album.cue"), CUE_3TRACK).unwrap();
        f.scan().await;

        let rows: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM cache_artifacts WHERE track_id = ?")
            .bind(&giant.0)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(rows.0, 0, "the giant's registry row is reclaimed");
        assert!(!art_path.exists(), "the giant's artifact file is reclaimed");
        // The segments themselves are untouched (nothing warmed for them).
        let segs: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM track_segments")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(segs.0, 3);
        std::fs::remove_dir_all(&f.dir).ok();
    }

    /// Untagged 2s sine-wave flac (no metadata at all).
    fn write_untagged(path: &Path) {
        let status = Command::new("ffmpeg")
            .args([
                "-v", "error", "-y", "-f", "lavfi",
                "-i", "sine=frequency=440:duration=2",
                path.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn untagged_files_derive_metadata_from_directory_structure() {
        // Change: metadata-completion — the indexer fills empty fields
        // from the library path + filename; tags always win (design
        // Decisions 3–5). Shapes mirror the real /Volumes/music tree.
        let dir = std::env::temp_dir().join(format!("locast-derive-{}", Uuid::new_v4()));
        let root = dir.join("r");
        let a = root.join("Mötörhead (mp3)/01 - Studio albums/1992 - March Or Die [ESCA-5641]");
        let b = root.join("Iron Maiden/X");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        write_untagged(&a.join("11. March Or Die.flac"));
        // Partial tags: title+artist present, album empty.
        let status = Command::new("ffmpeg")
            .args([
                "-v", "error", "-y", "-f", "lavfi",
                "-i", "sine=frequency=550:duration=2",
                "-metadata", "title=Partial Title",
                "-metadata", "artist=Partial Artist",
                b.join("01. Partial.flac").to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success());

        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg = RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: WatcherMode::Off,
            poll_interval_secs: 300,
        };
        let report = scan_root(&pool, &cfg).await;
        assert_eq!(report.added, 2);

        let rows: Vec<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT artist, album, title FROM logical_tracks ORDER BY title",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        // Fully untagged: everything derived from dirs + filename.
        assert_eq!(
            rows[0],
            (
                Some("Mötörhead".to_string()),
                Some("March Or Die".to_string()),
                Some("March Or Die".to_string())
            ),
            "untagged file derives artist/album/title from its path"
        );
        // Tagged fields win; only the empty album is derived.
        assert_eq!(
            rows[1],
            (
                Some("Partial Artist".to_string()),
                Some("X".to_string()),
                Some("Partial Title".to_string())
            ),
            "tags beat derivation; empty fields still derive"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn rescan_heals_incomplete_rows_and_preserves_manual_edits() {
        // Design Decision 5: the re-probe trigger covers all three
        // display fields, and stored values are never overwritten.
        let dir = std::env::temp_dir().join(format!("locast-heal-{}", Uuid::new_v4()));
        let root = dir.join("r");
        let album_dir = root.join("Stone Sour - Discography/Albums/2013 - House Of Fear");
        fs::create_dir_all(&album_dir).unwrap();
        write_untagged(&album_dir.join("05. Hesitate.flac"));

        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg = RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: WatcherMode::Off,
            poll_interval_secs: 300,
        };
        let r1 = scan_root(&pool, &cfg).await;
        assert_eq!(r1.added, 1);
        let id: (String,) = sqlx::query_as("SELECT id FROM logical_tracks")
            .fetch_one(&pool)
            .await
            .unwrap();
        let fields = || async {
            sqlx::query_as::<_, (Option<String>, Option<String>, Option<String>)>(
                "SELECT artist, album, title FROM logical_tracks WHERE id = ?",
            )
            .bind(&id.0)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        assert_eq!(
            fields().await,
            (
                Some("Stone Sour".to_string()),
                Some("House Of Fear".to_string()),
                Some("Hesitate".to_string())
            )
        );

        // Legacy incomplete row: artist lost → rescan must re-probe + heal.
        sqlx::query("UPDATE logical_tracks SET artist = NULL WHERE id = ?")
            .bind(&id.0)
            .execute(&pool)
            .await
            .unwrap();
        let r2 = scan_root(&pool, &cfg).await;
        assert_eq!(
            (r2.updated, r2.added, r2.unchanged),
            (1, 0, 0),
            "an empty display field re-probes the row"
        );
        assert_eq!(fields().await.0.as_deref(), Some("Stone Sour"), "artist healed");

        // Manual edit (non-empty) survives: fast path, no overwrite.
        sqlx::query("UPDATE logical_tracks SET artist = 'Hand Fixed' WHERE id = ?")
            .bind(&id.0)
            .execute(&pool)
            .await
            .unwrap();
        let r3 = scan_root(&pool, &cfg).await;
        assert_eq!(
            (r3.updated, r3.unchanged),
            (0, 1),
            "a complete row stays on the unchanged fast path"
        );
        assert_eq!(fields().await.0.as_deref(), Some("Hand Fixed"), "manual edit kept");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn untagged_files_get_filename_derived_titles() {
        // Real-library finding: live bootlegs without tags indexed as
        // NULL-title tracks and surfaced as "Unknown title" queue rows.
        let dir = std::env::temp_dir().join(format!("locast-untagged-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        for name in ["07. Zodiac Lung.flac", "bare bootleg.flac"] {
            let status = Command::new("ffmpeg")
                .args([
                    "-v", "error", "-y", "-f", "lavfi",
                    "-i", "sine=frequency=440:duration=2",
                    root.join(name).to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(status.success());
        }

        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg = RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: WatcherMode::Off,
            poll_interval_secs: 300,
        };
        let report = scan_root(&pool, &cfg).await;
        assert_eq!(report.added, 2);

        let titles: Vec<(Option<String>,)> = sqlx::query_as(
            "SELECT title FROM logical_tracks ORDER BY title",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let flat: Vec<Option<String>> = titles.into_iter().map(|(t,)| t).collect();
        assert_eq!(
            flat,
            vec![Some("Zodiac Lung".to_string()), Some("bare bootleg".to_string())],
            "titles must fall back to the filename stem, never NULL"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn concurrent_scans_of_one_root_serialize_without_races() {
        // Real-library finding: a poll-triggered scan overlapping the
        // startup scan raced the check-then-insert (UNIQUE-constraint
        // skips + orphaned source-less tracks). SCAN_GUARD serializes;
        // two concurrent scan_root calls must produce a consistent
        // catalog with zero skips and no orphan rows.
        let dir = std::env::temp_dir().join(format!("locast-scanrace-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        for i in 0..6 {
            make_audio(&root.join(format!("t{i}.flac")), &format!("T{i}"), &format!("A{i}"));
        }

        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg = RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: WatcherMode::Off,
            poll_interval_secs: 300,
        };

        let (ra, rb) = tokio::join!(scan_root(&pool, &cfg), scan_root(&pool, &cfg));
        assert_eq!(ra.skipped + rb.skipped, 0, "no UNIQUE-constraint skips");
        assert_eq!(ra.added + rb.added, 6, "every file added exactly once");

        let (sources, orphans): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM file_sources), \
             (SELECT COUNT(*) FROM logical_tracks t \
              WHERE NOT EXISTS (SELECT 1 FROM file_sources f WHERE f.track_id = t.id))",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(sources, 6);
        assert_eq!(orphans, 0, "no orphaned source-less tracks");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn scan_reflects_add_change_remove() {
        let dir = std::env::temp_dir().join(format!("locast-scan2-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        make_audio(&root.join("one.flac"), "One", "A");

        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg = RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: WatcherMode::Off,
            poll_interval_secs: 300,
        };

        let r1 = scan_root(&pool, &cfg).await;
        assert_eq!(r1.added, 1);

        // Add.
        make_audio(&root.join("two.flac"), "Two", "B");
        let r2 = scan_root(&pool, &cfg).await;
        assert_eq!(r2.added, 1);
        assert_eq!(r2.unchanged, 1);

        // Change: re-encode one.flac longer (size+mtime change, still probeable).
        Command::new("ffmpeg")
            .args([
                "-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=880:duration=3",
                root.join("one.flac").to_str().unwrap(),
            ])
            .status()
            .unwrap();
        let r3 = scan_root(&pool, &cfg).await;
        assert_eq!(r3.updated, 1, "changed file updated");
        assert_eq!(r3.unchanged, 1);

        // Remove: source marked unavailable, row kept.
        fs::remove_file(root.join("two.flac")).unwrap();
        scan_root(&pool, &cfg).await;
        let rows: Vec<(Option<i64>,)> = sqlx::query_as(
            "SELECT unavailable_at FROM file_sources WHERE rel_path = 'two.flac'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].0.is_some(), "removed source marked unavailable");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn scheduler_watcher_and_poll_detect_changes() {
        let dir = std::env::temp_dir().join(format!("locast-scan3-{}", Uuid::new_v4()));
        let native = dir.join("n");
        let poll = dir.join("p");
        fs::create_dir_all(&native).unwrap();
        fs::create_dir_all(&poll).unwrap();

        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let roots = vec![
            RootConfig {
                path: native.clone(),
                kind: crate::config::RootKind::Local,
                watcher: WatcherMode::Native,
                poll_interval_secs: 300,
            },
            RootConfig {
                path: poll.clone(),
                kind: crate::config::RootKind::Nas,
                watcher: WatcherMode::Poll,
                poll_interval_secs: 1,
            },
        ];
        let shutdown = Arc::new(AtomicBool::new(false));
        spawn_rescan_scheduler(
            pool.clone(),
            roots,
            3600,
            shutdown.clone(),
            crate::config::EnrichmentConfig::default(),
            None,
        );
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;

        make_audio(&native.join("w.flac"), "W", "W");
        make_audio(&poll.join("p.flac"), "P", "P");

        let found = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                let count: (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM file_sources WHERE unavailable_at IS NULL",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                if count.0 >= 2 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        })
        .await
        .is_ok();
        shutdown.store(true, Ordering::Relaxed);
        assert!(found, "watcher/poll rescans should pick up added files");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Recovery must not depend on content changing (task-5.2 drill
    /// round 4b): a Degraded root rescans on the poll tick even when the
    /// snapshot is unchanged; the clean scan clears the state. Without
    /// the forced rescan, a static library behind a cache-served identical
    /// listing never diffs and the root stays Degraded until the hourly
    /// scheduled rescan.
    #[tokio::test]
    async fn degraded_root_rescans_without_snapshot_change() {
        let dir = std::env::temp_dir().join(format!("locast-recover-{}", Uuid::new_v4()));
        let poll = dir.join("p");
        fs::create_dir_all(&poll).unwrap();
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let roots = vec![RootConfig {
            path: poll.clone(),
            kind: crate::config::RootKind::Nas,
            watcher: WatcherMode::Poll,
            poll_interval_secs: 1,
        }];
        crate::indexer::set_health_for_test(&poll, crate::indexer::RootHealth::Degraded);
        let shutdown = Arc::new(AtomicBool::new(false));
        spawn_rescan_scheduler(
            pool.clone(),
            roots,
            3600,
            shutdown.clone(),
            crate::config::EnrichmentConfig::default(),
            None,
        );
        let recovered = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if crate::indexer::root_health(&poll).state == crate::indexer::RootHealth::Ok {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        })
        .await
        .is_ok();
        shutdown.store(true, Ordering::Relaxed);
        assert!(
            recovered,
            "a degraded root must rescan without a snapshot change"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    // --- library-availability-resilience: walk-health marking gate + --------
    // --- recovery flag reset on unchanged re-discovery ----------------------

    fn avail_root_cfg(root: &Path) -> crate::config::RootConfig {
        crate::config::RootConfig {
            path: root.to_path_buf(),
            kind: crate::config::RootKind::Local,
            watcher: crate::config::WatcherMode::Off,
            poll_interval_secs: 300,
        }
    }

    async fn flagged_sources(pool: &SqlitePool, root: &Path) -> i64 {
        let root_str = root.to_string_lossy().to_string();
        sqlx::query_as::<_, (i64,)>(
            "SELECT COUNT(*) FROM file_sources WHERE root_path = ? AND unavailable_at IS NOT NULL",
        )
        .bind(&root_str)
        .fetch_one(pool)
        .await
        .unwrap()
        .0
    }

    #[tokio::test]
    async fn failed_walk_of_missing_root_leaves_all_sources_unflagged() {
        let dir = std::env::temp_dir().join(format!("locast-avail-missing-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        make_audio(&root.join("a.flac"), "Song A", "Artist A");
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg_root = avail_root_cfg(&root);

        let report = crate::indexer::scan_root(&pool, &cfg_root).await;
        assert_eq!(report.added, 1);
        assert_eq!(flagged_sources(&pool, &root).await, 0);

        // The root vanishes (mount offline): enumeration cannot happen at all.
        fs::remove_dir_all(&root).unwrap();
        let report = crate::indexer::scan_root(&pool, &cfg_root).await;
        assert!(!report.errors.is_empty(), "enumeration failure is reported");
        assert_eq!(
            flagged_sources(&pool, &root).await,
            0,
            "a failed walk must not mark any source unavailable"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn partial_walk_error_skips_marking_for_the_whole_root() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("locast-avail-partial-{}", Uuid::new_v4()));
        let root = dir.join("r");
        let album = root.join("Album");
        fs::create_dir_all(&album).unwrap();
        make_audio(&album.join("a.flac"), "Song A", "Artist A");
        make_audio(&root.join("b.flac"), "Song B", "Artist B");
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg_root = avail_root_cfg(&root);

        let report = crate::indexer::scan_root(&pool, &cfg_root).await;
        assert_eq!(report.added, 2);

        // One subdirectory becomes unreadable (permission hiccup); the base
        // still enumerates and b.flac is seen — yet the walk as a whole is
        // unhealthy, so nothing of this root may be marked.
        fs::set_permissions(&album, fs::Permissions::from_mode(0o000)).unwrap();
        let report = crate::indexer::scan_root(&pool, &cfg_root).await;
        assert!(!report.errors.is_empty(), "unreadable subdir is reported");
        assert_eq!(
            flagged_sources(&pool, &root).await,
            0,
            "no source of the root is marked while the walk had enumeration errors"
        );

        fs::set_permissions(&album, fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn healthy_walk_still_marks_removed_files() {
        let dir = std::env::temp_dir().join(format!("locast-avail-removed-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        make_audio(&root.join("a.flac"), "Song A", "Artist A");
        make_audio(&root.join("b.flac"), "Song B", "Artist B");
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg_root = avail_root_cfg(&root);

        crate::indexer::scan_root(&pool, &cfg_root).await;
        fs::remove_file(root.join("a.flac")).unwrap();
        let report = crate::indexer::scan_root(&pool, &cfg_root).await;
        assert!(report.errors.is_empty(), "healthy walk has no errors");
        assert_eq!(
            flagged_sources(&pool, &root).await,
            1,
            "an error-free walk still marks genuinely removed files"
        );
        let b_flagged: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM file_sources WHERE rel_path = 'b.flac' AND unavailable_at IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(b_flagged.0, 0, "the surviving file stays available");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn rediscovered_unchanged_file_clears_unavailable_flag() {
        let dir = std::env::temp_dir().join(format!("locast-avail-reset-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        make_audio(&root.join("a.flac"), "Song A", "Artist A");
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg_root = avail_root_cfg(&root);

        crate::indexer::scan_root(&pool, &cfg_root).await;
        sqlx::query("UPDATE file_sources SET unavailable_at = 12345 WHERE rel_path = 'a.flac'")
            .execute(&pool)
            .await
            .unwrap();

        // File untouched on disk: the scan re-discovers it unchanged.
        let report = crate::indexer::scan_root(&pool, &cfg_root).await;
        assert_eq!(report.unchanged, 1, "still counted as unchanged");
        assert_eq!(report.added, 0);
        assert_eq!(report.updated, 0);
        assert_eq!(
            flagged_sources(&pool, &root).await,
            0,
            "re-discovery clears the stale flag without any file change"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn flagged_changed_file_takes_the_update_path() {
        let dir = std::env::temp_dir().join(format!("locast-avail-changed-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        make_audio(&root.join("a.flac"), "Song A", "Artist A");
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg_root = avail_root_cfg(&root);

        crate::indexer::scan_root(&pool, &cfg_root).await;
        sqlx::query("UPDATE file_sources SET unavailable_at = 12345 WHERE rel_path = 'a.flac'")
            .execute(&pool)
            .await
            .unwrap();

        // File changed while flagged: size/mtime differ → normal re-probe path.
        make_audio_with_extras(&root.join("a.flac"), "Song A", "Artist A", "Test Album", 5, &[]);
        let report = crate::indexer::scan_root(&pool, &cfg_root).await;
        assert_eq!(report.updated, 1, "changed file goes through the update path");
        assert_eq!(flagged_sources(&pool, &root).await, 0, "flag cleared by the update");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn root_health_tracks_scan_outcomes() {
        let dir = std::env::temp_dir().join(format!("locast-health-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        make_audio(&root.join("a.flac"), "Song A", "Artist A");
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg_root = avail_root_cfg(&root);

        // Never scanned → Unknown.
        assert_eq!(
            crate::indexer::root_health(&root).state,
            crate::indexer::RootHealth::Unknown
        );

        // Healthy scan → Ok with timestamps set, persisted for the CLI.
        crate::indexer::scan_root(&pool, &cfg_root).await;
        let h = crate::indexer::root_health(&root);
        assert_eq!(h.state, crate::indexer::RootHealth::Ok);
        let first_ok = h.last_ok_at.expect("last_ok_at set on healthy scan");
        assert!(h.last_scan_at.is_some());
        let persisted = crate::indexer::persisted_root_scan_states(&pool).await;
        let (p_ok, p_scan) = persisted
            .get(root.to_string_lossy().as_ref())
            .expect("root_scan_state row written");
        assert_eq!(*p_ok, Some(first_ok), "persisted last_ok matches memory");
        assert!(p_scan.is_some());

        // Enumeration failure → Degraded; last success preserved.
        fs::remove_dir_all(&root).unwrap();
        crate::indexer::scan_root(&pool, &cfg_root).await;
        let h = crate::indexer::root_health(&root);
        assert_eq!(h.state, crate::indexer::RootHealth::Degraded);
        assert_eq!(h.last_ok_at, Some(first_ok), "last successful scan preserved");
        assert!(h.last_scan_at.expect("last_scan_at set") >= first_ok);

        // Recovered → Ok again with a non-older last success.
        fs::create_dir_all(&root).unwrap();
        make_audio(&root.join("a.flac"), "Song A", "Artist A");
        crate::indexer::scan_root(&pool, &cfg_root).await;
        let h = crate::indexer::root_health(&root);
        assert_eq!(h.state, crate::indexer::RootHealth::Ok);
        assert!(h.last_ok_at.expect("ok again") >= first_ok);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Early degraded signal (task-5.2 drill round 4): the walk flips the
    /// in-memory state on its first enumeration error — without touching
    /// timestamps or persistence (those stay owned by the walk-end path).
    #[test]
    fn early_degraded_mark_flips_state_without_side_facts() {
        let root = std::path::Path::new("/locast-test-early-degraded");
        crate::indexer::mark_root_degraded_now(root, "test");
        let h = crate::indexer::root_health(root);
        assert_eq!(h.state, crate::indexer::RootHealth::Degraded);
        assert!(h.last_ok_at.is_none(), "early mark fabricates no success");
        assert!(h.last_scan_at.is_none(), "early mark fabricates no scan");
    }

    #[tokio::test]
    async fn scan_reports_discovered_track_ids_for_fill() {
        // Change: degraded-mode-caching (Decision 4 trigger 1) — the scan
        // reports exactly which tracks are new/changed so warm-set fill
        // follows library change at trickle pace.
        let dir = std::env::temp_dir().join(format!("locast-discovered-{}", Uuid::new_v4()));
        let root = dir.join("r");
        fs::create_dir_all(&root).unwrap();
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let cfg = RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: WatcherMode::Off,
            poll_interval_secs: 300,
        };

        // Empty root: nothing discovered.
        let r0 = scan_root(&pool, &cfg).await;
        assert!(r0.discovered.is_empty());

        // Fully tagged fixture (untagged files re-probe on every scan by
        // design — metadata-completion Decision 5 — which would mask the
        // unchanged case this test needs).
        let make_tagged = |duration_s: u32| {
            let status = Command::new("ffmpeg")
                .args([
                    "-v", "error", "-y", "-f", "lavfi",
                    "-i", &format!("sine=frequency=440:duration={duration_s}"),
                    "-metadata", "title=Song",
                    "-metadata", "artist=Artist A",
                    "-metadata", "album=Album One",
                    root.join("song.wav").to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(status.success());
        };

        // New file: the track id is reported exactly once.
        make_tagged(1);
        let r1 = scan_root(&pool, &cfg).await;
        assert_eq!(r1.added, 1);
        assert_eq!(r1.discovered.len(), 1, "new track reported for fill");
        let track_id = r1.discovered[0].clone();
        assert!(Uuid::parse_str(&track_id).is_ok(), "a real track id");

        // Unchanged rescan: no discoveries (the fill hook stays quiet).
        let r2 = scan_root(&pool, &cfg).await;
        assert_eq!(r2.unchanged, 1);
        assert!(r2.discovered.is_empty());

        // Changed file: re-reported as an update (same track id).
        make_tagged(2);
        let r3 = scan_root(&pool, &cfg).await;
        assert_eq!(r3.updated, 1);
        assert_eq!(r3.discovered, vec![track_id]);

        std::fs::remove_dir_all(&dir).ok();
    }
}
