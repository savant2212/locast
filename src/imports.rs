//! ListenBrainz history import (design.md Decision 13, task 9.1).
//!
//! `POST /api/me/imports/listenbrainz` spools an authenticated
//! multipart ZIP upload to a temp file under strict streaming limits,
//! creates a per-user import job, and returns `202 { job_id }`; a
//! background worker then streams `listens/**/*.jsonl` with caps on
//! upload size, entry count, uncompressed bytes, and line length.
//!
//! Identity comes exclusively from the authenticated session — the
//! archive's `user.json` is informational and is never read for
//! attribution. There is no admin import endpoint.
//!
//! Job state machine: `queued → processing → done | failed`
//! (`GET /api/me/imports/{job_id}` reports counts + error details).
//! Listen → signal mapping (dedupe, imported completed-play positives,
//! taste-only retention) is task 9.2 and plugs into `run_job`.

use std::path::{Path, PathBuf};

use axum::extract::State;
use axum::extract::Multipart;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use sqlx::SqlitePool;

use anyhow::Context;

use crate::config::ImportsConfig;
use crate::session::AuthUser;

/// Spool directory: `<db_dir>/imports-spool`. Uploads land here as
/// `<job_id>.zip` and are deleted when the job finishes.
pub fn spool_dir(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("imports-spool")
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    res
}

fn error(status: StatusCode, message: &str) -> Response {
    no_store(
        (
            status,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response(),
    )
}

/// `POST /api/me/imports/listenbrainz` — multipart ZIP upload.
pub async fn upload_handler(
    State(state): State<crate::AppState>,
    user: AuthUser,
    mut multipart: Multipart,
) -> Response {
    // Upload rate limit (design: 5 imports/hour/user by default).
    if !state.import_limiter.allow(&user.0.id) {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "import rate limit exceeded — try again later",
        );
    }

    let cfg = state.config.imports.clone();
    let max_upload = cfg.max_upload_mb.saturating_mul(1024 * 1024);
    let dir = spool_dir(&state.config.db_path);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::error!(error = %e, "import spool dir unavailable");
        return error(StatusCode::INTERNAL_SERVER_ERROR, "import unavailable");
    }
    let id = uuid::Uuid::new_v4().to_string();
    let spool = dir.join(format!("{id}.zip"));

    // Spool the first file part to the temp file, enforcing the upload
    // byte cap while streaming (never buffer the whole upload).
    let spooled: Option<Result<u64, Response>> = loop {
        match multipart.next_field().await {
            Ok(Some(mut field)) => {
                if field.file_name().is_none() {
                    continue; // ignore non-file form fields
                }
                match spool_field(&mut field, &spool, max_upload).await {
                    Ok(size) => break Some(Ok(size)),
                    Err(resp) => {
                        let _ = std::fs::remove_file(&spool);
                        break Some(Err(resp));
                    }
                }
            }
            Ok(None) => break None,
            Err(e) => {
                tracing::debug!(error = %e, "malformed multipart body");
                let _ = std::fs::remove_file(&spool);
                return error(StatusCode::BAD_REQUEST, "malformed multipart body");
            }
        }
    };
    // Outcome of the spool loop: empty upload, spool error response,
    // or success. The spool file is cleaned up on every failure path.
    match spooled {
        Some(Ok(0)) => {
            let _ = std::fs::remove_file(&spool);
            return error(StatusCode::BAD_REQUEST, "empty upload");
        }
        Some(Ok(_)) => {}
        Some(Err(resp)) => return resp,
        None => {
            let _ = std::fs::remove_file(&spool);
            return error(
                StatusCode::BAD_REQUEST,
                "no file field in the upload",
            );
        }
    }

    // Job row: attribution is the session user, full stop.
    let now = now_ms();
    if let Err(e) = sqlx::query(
        "INSERT INTO import_jobs (id, user_id, state, total_listens, imported, \
         matched, taste_only, created_at, updated_at) \
         VALUES (?, ?, 'queued', 0, 0, 0, 0, ?, ?)",
    )
    .bind(&id)
    .bind(&user.0.id)
    .bind(now)
    .bind(now)
    .execute(&state.pool)
    .await
    {
        tracing::error!(error = %e, "import job insert failed");
        let _ = std::fs::remove_file(&spool);
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "import job could not be created",
        );
    }

    // Asynchronous processing (design Decision 13): 202 + poll URL.
    let pool = state.pool.clone();
    let worker_id = id.clone();
    tokio::spawn(async move {
        process_job(pool, worker_id, spool, cfg).await;
    });

    no_store(
        (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "job_id": id,
                "state": "queued",
                "status_url": format!("/api/me/imports/{id}"),
            })),
        )
            .into_response(),
    )
}

/// Stream one multipart field to `spool` with a hard byte cap.
async fn spool_field(
    field: &mut axum::extract::multipart::Field<'_>,
    spool: &Path,
    max_upload: u64,
) -> Result<u64, Response> {
    use std::io::Write;
    let mut file = std::fs::File::create(spool).map_err(|_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "import spool unavailable",
        )
    })?;
    let mut total = 0u64;
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                total = total.saturating_add(chunk.len() as u64);
                if total > max_upload {
                    return Err(error(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "upload exceeds the configured size limit",
                    ));
                }
                if let Err(e) = file.write_all(&chunk) {
                    tracing::error!(error = %e, "import spool write failed");
                    return Err(error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "import spool unavailable",
                    ));
                }
            }
            Ok(None) => return Ok(total),
            Err(e) => {
                tracing::debug!(error = %e, "multipart field read failed");
                return Err(error(StatusCode::BAD_REQUEST, "malformed upload"));
            }
        }
    }
}

/// `GET /api/me/imports/{job_id}` — own jobs only; foreign/unknown
/// job ids are indistinguishable from missing ones (404).
pub async fn status_handler(
    State(state): State<crate::AppState>,
    user: AuthUser,
    axum::extract::Path(job_id): axum::extract::Path<String>,
) -> Response {
    if uuid::Uuid::parse_str(&job_id).is_err() {
        return error(StatusCode::NOT_FOUND, "import job not found");
    }
    let row = sqlx::query_as::<
        _,
        (String, i64, i64, i64, i64, Option<String>),
    >(
        "SELECT state, total_listens, imported, matched, taste_only, error \
         FROM import_jobs WHERE id = ? AND user_id = ?",
    )
    .bind(&job_id)
    .bind(&user.0.id)
    .fetch_optional(&state.pool)
    .await;
    match row {
        Ok(Some((state, total, imported, matched, taste_only, err))) => no_store(
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "job_id": job_id,
                    "state": state,
                    "total_listens": total,
                    "imported": imported,
                    "matched": matched,
                    "taste_only": taste_only,
                    "error": err,
                })),
            )
                .into_response(),
        ),
        Ok(None) => error(StatusCode::NOT_FOUND, "import job not found"),
        Err(e) => {
            tracing::error!(error = %e, "import job read failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "import job unavailable",
            )
        }
    }
}

/// Background worker: `queued → processing → done | failed`, then the
/// spool file is removed. Errors become the job's `error` detail.
async fn process_job(pool: SqlitePool, job_id: String, spool: PathBuf, cfg: ImportsConfig) {
    let result = run_job(&pool, &job_id, &spool, &cfg).await;
    let now = now_ms();
    let res = match result {
        Ok(outcome) => {
            sqlx::query(
                "UPDATE import_jobs SET state = 'done', total_listens = ?, imported = ?, \
                 matched = ?, taste_only = ?, updated_at = ? \
                 WHERE id = ?",
            )
            .bind(outcome.total as i64)
            .bind(outcome.inserted as i64)
            .bind(outcome.matched as i64)
            .bind(outcome.taste_only as i64)
            .bind(now)
            .bind(&job_id)
            .execute(&pool)
            .await
        }
        Err(e) => {
            tracing::warn!(job_id = %job_id, error = %e, "import job failed");
            sqlx::query(
                "UPDATE import_jobs SET state = 'failed', error = ?, updated_at = ? WHERE id = ?",
            )
            .bind(e.to_string())
            .bind(now)
            .bind(&job_id)
            .execute(&pool)
            .await
        }
    };
    if let Err(e) = res {
        tracing::error!(job_id = %job_id, error = %e, "import job update failed");
    }
    let _ = std::fs::remove_file(&spool);
}

/// Per-job import outcome (all counts are job-local: a re-upload adds
/// zero — the rows are dedupe-registry hits, not new listens).
#[derive(Debug, Default)]
pub struct JobOutcome {
    /// Well-formed listen lines seen (dedupe key present).
    pub total: u64,
    /// Newly recorded listens (dedupe applied).
    pub inserted: u64,
    /// Of the inserted: linked to a logical track.
    pub matched: u64,
    /// Of the inserted: taste-only (no local match).
    pub taste_only: u64,
}

/// One parsed JSONL listen. `listened_at` is the float epoch rounded
/// to integer seconds (the dedupe basis, Decision 13).
#[derive(Debug, Clone)]
struct ListenImport {
    listened_at: i64,
    recording_msid: String,
    artist_name: Option<String>,
    recording_name: Option<String>,
    release_name: Option<String>,
    recording_mbid: Option<String>,
    track_duration_ms: Option<i64>,
}

/// Parse one JSONL line. Malformed JSON fails the job; valid JSON
/// without a dedupe key (`listened_at` + `recording_msid`) is skipped
/// (not a listen record). Field layout is lenient: ListenBrainz nests
/// listen fields under `track_metadata`; flat shapes are accepted too.
fn parse_listen(line: &[u8], name: &str, lineno: u64) -> anyhow::Result<Option<ListenImport>> {
    let v: serde_json::Value = serde_json::from_slice(line)
        .map_err(|e| anyhow::anyhow!("{name} line {lineno}: malformed JSONL ({e})"))?;
    let tm = v.get("track_metadata").unwrap_or(&v);
    let Some(listened_at) = v.get("listened_at").and_then(|x| x.as_f64()) else {
        return Ok(None);
    };
    let Some(msid) = tm.get("recording_msid").and_then(|x| x.as_str()) else {
        return Ok(None);
    };
    let str_field =
        |key: &str| tm.get(key).and_then(|x| x.as_str()).map(|s| s.to_string());
    Ok(Some(ListenImport {
        listened_at: listened_at.round() as i64,
        recording_msid: msid.to_string(),
        artist_name: str_field("artist_name"),
        recording_name: str_field("track_name"),
        release_name: str_field("release_name"),
        recording_mbid: tm
            .get("recording_mbid")
            .and_then(|x| x.as_str())
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .map(|u| u.to_string()),
        track_duration_ms: tm.get("duration").and_then(|x| x.as_i64()).filter(|d| *d > 0),
    }))
}

/// Normalized `(artist, title)` index for fallback matching, built once
/// per job from the (small, personal-scale) catalog.
struct NormalizedIndex {
    by_key: std::collections::HashMap<(String, String), Vec<(String, Option<i64>)>>,
}

impl NormalizedIndex {
    async fn load(pool: &SqlitePool) -> anyhow::Result<Self> {
        let rows: Vec<(String, Option<String>, Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT t.id, t.artist, t.title, \
              (SELECT MAX(s.duration_ms) FROM track_sources s WHERE s.track_id = t.id) \
             FROM logical_tracks t WHERE t.merged_into_id IS NULL",
        )
        .fetch_all(pool)
        .await?;
        let mut by_key: std::collections::HashMap<
            (String, String),
            Vec<(String, Option<i64>)>,
        > = Default::default();
        for (id, artist, title, dur) in rows {
            if let (Some(a), Some(t)) = (artist, title) {
                by_key
                    .entry((crate::dedupe::normalize(&a), crate::dedupe::normalize(&t)))
                    .or_default()
                    .push((id, dur));
            }
        }
        Ok(Self { by_key })
    }

    /// Unique normalized (artist, title) match; duration-checked within
    /// ±5s when both durations are known. Ambiguous (several tracks) or
    /// absent → no match (taste-only).
    fn match_listen(&self, listen: &ListenImport) -> Option<String> {
        let (Some(a), Some(t)) = (&listen.artist_name, &listen.recording_name) else {
            return None;
        };
        let cands = self
            .by_key
            .get(&(crate::dedupe::normalize(a), crate::dedupe::normalize(t)))?;
        if cands.len() != 1 {
            return None;
        }
        let (id, dur) = &cands[0];
        if let (Some(ld), Some(td)) = (listen.track_duration_ms, dur) {
            if (ld - td).abs() > crate::musicbrainz::DURATION_TOLERANCE_MS {
                return None;
            }
        }
        Some(id.clone())
    }
}

/// Ingest batch size: lines are streamed in bounded batches so memory
/// stays flat regardless of archive size.
const INGEST_BATCH: usize = 500;

/// Stream-parse the spooled archive under all configured limits and
/// ingest every well-formed listen (task 9.2): idempotent dedupe by
/// `(user, round(listened_at), recording_msid)`, matched listens become
/// imported completed-play positives, taste-only listens stay signals.
async fn run_job(
    pool: &SqlitePool,
    job_id: &str,
    spool: &Path,
    cfg: &ImportsConfig,
) -> anyhow::Result<JobOutcome> {
    sqlx::query("UPDATE import_jobs SET state = 'processing', updated_at = ? WHERE id = ?")
        .bind(now_ms())
        .bind(job_id)
        .execute(pool)
        .await?;
    let (user_id,): (String,) = sqlx::query_as("SELECT user_id FROM import_jobs WHERE id = ?")
        .bind(job_id)
        .fetch_one(pool)
        .await?;

    let file = std::fs::File::open(spool)
        .map_err(|e| anyhow::anyhow!("spool file unreadable: {e}"))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| anyhow::anyhow!("not a valid ZIP archive: {e}"))?;
    if archive.len() > cfg.max_entries {
        anyhow::bail!(
            "archive has {} entries (max {})",
            archive.len(),
            cfg.max_entries
        );
    }

    let index = NormalizedIndex::load(pool).await?;
    let max_uncompressed = cfg.max_uncompressed_mb.saturating_mul(1024 * 1024);
    let mut outcome = JobOutcome::default();
    let mut uncompressed = 0u64;
    // Taste-only listens queued for post-job enrichment.
    let mut lookups: Vec<crate::enrich::LookupItem> = Vec::new();
    let mut unknown_mbids: Vec<String> = Vec::new();

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| {
            anyhow::anyhow!(
                "entry {i} unreadable (unsupported compression or corrupt): {e}"
            )
        })?;
        if entry.is_dir() {
            continue;
        }
        let name = entry
            .name()
            .map_err(|e| anyhow::anyhow!("entry {i} has a non-UTF8 name: {e}"))?
            .to_string();
        // Only `listens/**/*.jsonl` carries listens; everything else
        // (user.json, metadata caches, …) is ignored — including
        // user.json, which never influences attribution.
        if !(name.starts_with("listens/") && name.ends_with(".jsonl")) {
            continue;
        }
        let remaining = max_uncompressed.saturating_sub(uncompressed);
        let (count, consumed, batch_outcome) = stream_and_ingest(
            &mut entry,
            &name,
            cfg,
            remaining,
            pool,
            &user_id,
            job_id,
            &index,
            &mut lookups,
            &mut unknown_mbids,
        )
        .await?;
        outcome.total += count;
        outcome.inserted += batch_outcome.inserted;
        outcome.matched += batch_outcome.matched;
        uncompressed = uncompressed.saturating_add(consumed);
        if uncompressed > max_uncompressed {
            anyhow::bail!(
                "archive exceeds the {} MiB uncompressed limit",
                cfg.max_uncompressed_mb
            );
        }
    }
    outcome.taste_only = outcome.inserted - outcome.matched;

    if outcome.total == 0 {
        // A ListenBrainz export always has listens; an archive without
        // any is malformed for our purposes.
        anyhow::bail!("no listens/**/*.jsonl entries with valid listens found");
    }

    // Taste-only listens stay taste signals; their unknown identities
    // queue for the batched enrichment path (Decision 12/13): msids
    // without a resolution go through /1/metadata/lookup/, resolved
    // MBIDs without a local track queue for recording metadata (which
    // seeds the genre-level inclination they contribute).
    if !lookups.is_empty() {
        crate::enrich::enqueue_lookups(pool, &lookups).await;
    }
    for mbid in &unknown_mbids {
        let _ = sqlx::query(
            "INSERT INTO enrichment_queue (mbid, kind, state, created_at) \
             VALUES (?, 'recording', 'pending', ?) ON CONFLICT(mbid, kind) DO NOTHING",
        )
        .bind(mbid)
        .bind(now_ms())
        .execute(pool)
        .await;
    }
    if !lookups.is_empty() || !unknown_mbids.is_empty() {
        crate::enrich::signal();
    }
    Ok(outcome)
}

/// Stream one JSONL entry with the line-length cap, ingesting in
/// bounded batches. Returns (listen count, bytes consumed, batch
/// outcome deltas).
#[allow(clippy::too_many_arguments)]
async fn stream_and_ingest(
    entry: &mut (dyn std::io::Read + Send),
    name: &str,
    cfg: &ImportsConfig,
    remaining: u64,
    pool: &SqlitePool,
    user_id: &str,
    job_id: &str,
    index: &NormalizedIndex,
    lookups: &mut Vec<crate::enrich::LookupItem>,
    unknown_mbids: &mut Vec<String>,
) -> anyhow::Result<(u64, u64, JobOutcome)> {
    let mut line: Vec<u8> = Vec::new();
    let mut batch: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut lineno = 0u64;
    let mut consumed = 0u64;
    let mut total = 0u64;
    let mut acc = JobOutcome::default();
    let mut buf = [0u8; 8192];
    loop {
        let n = entry
            .read(&mut buf)
            .map_err(|e| anyhow::anyhow!("{name}: read failed: {e}"))?;
        consumed = consumed.saturating_add(n as u64);
        if consumed > remaining {
            anyhow::bail!(
                "archive exceeds the uncompressed limit while reading {name}"
            );
        }
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if b == b'\n' {
                lineno += 1;
                if !line.iter().all(|c| c.is_ascii_whitespace()) {
                    batch.push((lineno, std::mem::take(&mut line)));
                }
                if batch.len() >= INGEST_BATCH {
                    flush_batch(
                        &mut batch, name, pool, user_id, job_id, index,
                        lookups, unknown_mbids, &mut total, &mut acc,
                    )
                    .await?;
                }
            } else {
                line.push(b);
                if line.len() > cfg.max_line_bytes {
                    anyhow::bail!(
                        "{name} line {lineno} exceeds the {} byte line limit",
                        cfg.max_line_bytes
                    );
                }
            }
        }
    }
    // Trailing line without a final newline.
    if !line.iter().all(|c| c.is_ascii_whitespace()) {
        batch.push((lineno + 1, std::mem::take(&mut line)));
    }
    if !batch.is_empty() {
        flush_batch(
            &mut batch, name, pool, user_id, job_id, index,
            lookups, unknown_mbids, &mut total, &mut acc,
        )
        .await?;
    }
    Ok((total, consumed, acc))
}

/// Ingest one bounded batch of raw lines.
#[allow(clippy::too_many_arguments)]
async fn flush_batch(
    batch: &mut Vec<(u64, Vec<u8>)>,
    name: &str,
    pool: &SqlitePool,
    user_id: &str,
    job_id: &str,
    index: &NormalizedIndex,
    lookups: &mut Vec<crate::enrich::LookupItem>,
    unknown_mbids: &mut Vec<String>,
    total: &mut u64,
    acc: &mut JobOutcome,
) -> anyhow::Result<()> {
    let now = now_ms();
    for (lineno, line) in batch.iter() {
        let Some(listen) = parse_listen(line, name, *lineno)? else {
            continue; // valid JSON without a dedupe key — skipped
        };
        *total += 1;

        // Idempotent dedupe (Decision 13): UNIQUE(user, round(listened_at),
        // recording_msid). A duplicate contributes no signal again.
        let inserted = sqlx::query(
            "INSERT INTO imported_listens (id, user_id, import_job_id, listened_at, \
             recording_msid, artist_name, recording_name, release_name, recording_mbid, \
             track_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?) \
             ON CONFLICT(user_id, listened_at, recording_msid) DO NOTHING",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(user_id)
        .bind(job_id)
        .bind(listen.listened_at)
        .bind(&listen.recording_msid)
        .bind(&listen.artist_name)
        .bind(&listen.recording_name)
        .bind(&listen.release_name)
        .bind(&listen.recording_mbid)
        .bind(now)
        .execute(pool)
        .await?
        .rows_affected()
            > 0;
        if !inserted {
            continue;
        }
        acc.inserted += 1;

        // Match order (Decision 13): recording_mbid from the listen or
        // a previously-resolved msid mapping; fallback to normalized
        // (artist, title[, duration]).
        let mbid = match &listen.recording_mbid {
            Some(m) => Some(m.clone()),
            None => {
                let row: Option<(String,)> = sqlx::query_as(
                    "SELECT recording_mbid FROM msid_mappings WHERE recording_msid = ?",
                )
                .bind(&listen.recording_msid)
                .fetch_optional(pool)
                .await?;
                row.map(|(m,)| m)
            }
        };
        let mut track_id: Option<String> = None;
        if let Some(mbid) = &mbid {
            let row: Option<(String,)> = sqlx::query_as(
                "SELECT id FROM logical_tracks \
                 WHERE recording_mbid = ? AND merged_into_id IS NULL \
                 ORDER BY id LIMIT 1",
            )
            .bind(mbid)
            .fetch_optional(pool)
            .await?;
            track_id = row.map(|(id,)| id);
        }
        if track_id.is_none() {
            track_id = index.match_listen(&listen);
        }

        if let Some(tid) = track_id {
            // Imported completed-play implicit positive (Decision 13):
            // a play_history row the sequencer already consumes with the
            // standard `completed_weight * 2^(-age/30d)` decay — never
            // a like or a skip. Provenance: source='import' + job id.
            sqlx::query(
                "INSERT INTO play_history (id, user_id, track_id, kind, position_ms, \
                 duration_ms, event_ts, source, import_job_id) \
                 VALUES (?, ?, ?, 'completed', NULL, NULL, ?, 'import', ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(user_id)
            .bind(&tid)
            .bind(listen.listened_at.saturating_mul(1000))
            .bind(job_id)
            .execute(pool)
            .await?;
            sqlx::query(
                "UPDATE imported_listens \
                 SET track_id = ?, recording_mbid = COALESCE(recording_mbid, ?) \
                 WHERE user_id = ? AND listened_at = ? AND recording_msid = ?",
            )
            .bind(&tid)
            .bind(&mbid)
            .bind(user_id)
            .bind(listen.listened_at)
            .bind(&listen.recording_msid)
            .execute(pool)
            .await?;
            acc.matched += 1;
            continue;
        }

        // Taste-only: the listen stays a signal. Its identity queues
        // for enrichment — unresolved msids through the lookup path,
        // resolved-but-unknown MBIDs straight to recording metadata.
        match &mbid {
            Some(m) => unknown_mbids.push(m.clone()),
            None => lookups.push(crate::enrich::LookupItem {
                msid: listen.recording_msid.clone(),
                artist_name: listen.artist_name.clone().unwrap_or_default(),
                recording_name: listen.recording_name.clone().unwrap_or_default(),
                release_name: listen.release_name.clone(),
            }),
        }
    }
    batch.clear();
    Ok(())
}

/// `DELETE /api/me/imports` — clear or replace the user's imported
/// history (Decision 13): imported listens and their imported
/// play_history rows go; native client history is untouched. The
/// sequencer recomputes from the remaining data on the next
/// selection. ("Replace" = clear + re-upload.)
pub async fn clear_handler(
    State(state): State<crate::AppState>,
    user: AuthUser,
) -> Response {
    let listens = sqlx::query("DELETE FROM imported_listens WHERE user_id = ?")
        .bind(&user.0.id)
        .execute(&state.pool)
        .await;
    let plays = sqlx::query("DELETE FROM play_history WHERE user_id = ? AND source = 'import'")
        .bind(&user.0.id)
        .execute(&state.pool)
        .await;
    match (listens, plays) {
        (Ok(a), Ok(_)) => no_store(
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "cleared": true,
                    "listens_removed": a.rows_affected(),
                })),
            )
                .into_response(),
        ),
        (Err(e), _) | (_, Err(e)) => {
            tracing::error!(error = %e, "imported history clear failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "imported history could not be cleared",
            )
        }
    }
}

/// Aggregate taste-only imported listens per genre for the sequencer
/// (Decision 13): each listen's recording MBID resolves through the
/// stored binding or an msid mapping; genres come from the cached
/// metadata; the weight mirrors a native completed play
/// (`completed_weight * 2^(-age/30d)`). Listens whose metadata is not
/// cached yet stay dormant until enrichment fills the cache — the
/// aggregate is recomputed on every selection.
pub async fn load_taste_genre_weights(
    pool: &SqlitePool,
    user_id: &str,
    cfg: &crate::config::SequencerConfig,
    now: i64,
) -> anyhow::Result<std::collections::HashMap<String, (f64, f64)>> {
    let rows: Vec<(Option<String>, Option<String>, i64)> = sqlx::query_as(
        "SELECT COALESCE(il.recording_mbid, m.recording_mbid) AS mbid, \
                meta.genres AS genres, il.listened_at \
         FROM imported_listens il \
         LEFT JOIN msid_mappings m ON m.recording_msid = il.recording_msid \
         LEFT JOIN mb_recording_metadata meta \
           ON meta.recording_mbid = COALESCE(il.recording_mbid, m.recording_mbid) \
         WHERE il.user_id = ? AND il.track_id IS NULL",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .context("load_taste_genre_weights")?;
    let mut out: std::collections::HashMap<String, (f64, f64)> =
        std::collections::HashMap::new();
    for (_mbid, genres, listened_at) in rows {
        let Some(genres) = genres else { continue }; // dormant until enriched
        let parsed: Vec<crate::enrich::GenreTag> =
            serde_json::from_str(&genres).unwrap_or_default();
        if parsed.is_empty() {
            continue;
        }
        let w = cfg.completed_weight
            * crate::sequencer::decay(
                now.saturating_sub(listened_at.saturating_mul(1000)),
                cfg.decay_half_life_days,
            );
        let share = 1.0 / parsed.len() as f64;
        for g in parsed {
            let e = out.entry(g.name).or_default();
            e.0 += w * share;
            e.1 += share;
        }
    }
    Ok(out)
}

/// Startup housekeeping (task 9.1): fail jobs left unfinished by a
/// restart and prune stale spool files.
pub async fn startup_sweep(pool: &SqlitePool, db_path: &Path) -> anyhow::Result<()> {
    let res = sqlx::query(
        "UPDATE import_jobs SET state = 'failed', \
         error = 'interrupted by server restart', updated_at = ? \
         WHERE state IN ('queued', 'processing')",
    )
    .bind(now_ms())
    .execute(pool)
    .await;
    if let Err(e) = res {
        tracing::warn!(error = %e, "import startup sweep: job cleanup failed");
    }
    let dir = spool_dir(db_path);
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "zip") {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    /// Build an in-memory ZIP (Stored entries; plain bytes, no codec).
    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut w = zip::ZipWriter::new(&mut buf);
        for (name, data) in entries {
            let opts: zip::write::FileOptions<'_, '_, ()> =
                zip::write::FileOptions::default();
            w.start_file(*name, opts).unwrap();
            std::io::Write::write_all(&mut w, data).unwrap();
        }
        w.finish().unwrap();
        buf.into_inner()
    }

    async fn user_session(c: &crate::testkit::Ctx, name: &str) -> (String, String) {
        let user_id = crate::auth::create_user(&c.pool, name, "user").await.unwrap();
        let session =
            crate::session::create_session(&c.pool, &user_id, 30, 5).await.unwrap();
        (user_id, session)
    }

    /// Poll the job status until it reaches a terminal state.
    async fn wait_job(app: &axum::Router, cookie: &str, job_id: &str) -> serde_json::Value {
        for _ in 0..400 {
            let (status, _, bytes) = crate::testkit::request(
                app,
                "GET",
                &format!("/api/me/imports/{job_id}"),
                Some(cookie),
                None,
                None,
            )
            .await;
            if status == StatusCode::OK {
                let v = crate::testkit::json_of(&bytes);
                let s = v["state"].as_str().unwrap_or("").to_string();
                if s == "done" || s == "failed" {
                    return v;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("import job did not finish");
    }

    async fn job_count(pool: &SqlitePool) -> i64 {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM import_jobs")
            .fetch_one(pool)
            .await
            .unwrap();
        n
    }

    #[tokio::test]
    async fn upload_creates_job_attributes_to_session_and_processes_listens() {
        let c = crate::testkit::ctx().await;
        let (user_id, session) = user_session(&c, "kim").await;

        // Export-shaped archive: user.json trying to attribute the
        // import elsewhere, nested listens JSONL, ignored non-listen
        // entries, and a blank line that must not count.
        let zip = make_zip(&[
            (
                "user.json",
                br#"{"userName": "someone-else"}"#.as_slice(),
            ),
            (
                "listens/2024-01.jsonl",
                br#"{"listened_at": 1700000001.0, "recording_msid": "m1"}
{"listened_at": 1700000002.0, "recording_msid": "m2"}
{"listened_at": 1700000003.0, "recording_msid": "m3"}"#.as_slice(),
            ),
            (
                "listens/2024-02/nested.jsonl",
                br#"{"listened_at": 1700000004.0, "recording_msid": "m4"}

{"listened_at": 1700000005.0, "recording_msid": "m5"}"#.as_slice(),
            ),
            ("metadata_cache.json", b"{}".as_slice()),
        ]);
        let (status, headers, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&session),
            "export.zip",
            &zip,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&bytes));
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        let v = crate::testkit::json_of(&bytes);
        let job_id = v["job_id"].as_str().unwrap().to_string();
        assert_eq!(v["state"], "queued");

        // Background worker finishes the job.
        let done = wait_job(&c.app, &session, &job_id).await;
        assert_eq!(done["state"], "done", "{done}");
        assert_eq!(done["total_listens"], 5, "nested jsonl counted, blanks skipped");

        // Attribution comes from the session, never user.json.
        let (owner,): (String,) =
            sqlx::query_as("SELECT user_id FROM import_jobs WHERE id = ?")
                .bind(&job_id)
                .fetch_one(&c.pool)
                .await
                .unwrap();
        assert_eq!(owner, user_id);

        // Status responses are private too.
        let (status, headers, _) = crate::testkit::request(
            &c.app,
            "GET",
            &format!("/api/me/imports/{job_id}"),
            Some(&session),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");

        // Spool file cleaned up after processing.
        assert!(!c.dir.join("imports-spool").join(format!("{job_id}.zip")).exists());

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn upload_requires_auth_and_respects_origin_checks() {
        let c = crate::testkit::ctx().await;
        let (_user_id, session) = user_session(&c, "kim").await;
        let zip = make_zip(&[("listens/a.jsonl", b"{}\n")]);

        // No session: 401.
        let (status, _, _) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            None,
            "export.zip",
            &zip,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Disallowed Origin (CSRF): rejected before any processing.
        let (status, _, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&session),
            "export.zip",
            &zip,
            Some("https://evil.example"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{}", String::from_utf8_lossy(&bytes));
        assert_eq!(job_count(&c.pool).await, 0);

        // Pinned origin: accepted.
        let (status, _, _) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&session),
            "export.zip",
            &zip,
            Some(crate::testkit::ORIGIN),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn oversized_upload_is_rejected_without_a_job() {
        let c = crate::testkit::ctx_custom(|cfg| cfg.imports.max_upload_mb = 1).await;
        let (_user_id, session) = user_session(&c, "kim").await;
        let big = vec![b'x'; 1_500_000]; // > 1 MiB cap
        let (status, _, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&session),
            "big.zip",
            &big,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(crate::testkit::json_of(&bytes)["error"].is_string());
        assert_eq!(job_count(&c.pool).await, 0, "no job for a rejected upload");

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn malformed_archives_fail_the_job_safely() {
        let c = crate::testkit::ctx().await;
        let (_user_id, session) = user_session(&c, "kim").await;

        // Not a ZIP at all.
        let (status, _, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&session),
            "junk.zip",
            b"this is not a zip archive",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job_id = crate::testkit::json_of(&bytes)["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        let done = wait_job(&c.app, &session, &job_id).await;
        assert_eq!(done["state"], "failed");
        assert!(done["error"].as_str().unwrap().contains("ZIP"));

        // Valid ZIP, malformed JSONL inside listens.
        let zip = make_zip(&[("listens/a.jsonl", b"{not json}\n")]);
        let (_, _, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&session),
            "bad.jsonl.zip",
            &zip,
            None,
        )
        .await;
        let job_id = crate::testkit::json_of(&bytes)["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        let done = wait_job(&c.app, &session, &job_id).await;
        assert_eq!(done["state"], "failed");
        assert!(done["error"].as_str().unwrap().contains("malformed JSONL"));

        // ZIP without any listens: nothing to import.
        let zip = make_zip(&[("user.json", b"{}")]);
        let (_, _, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&session),
            "empty.zip",
            &zip,
            None,
        )
        .await;
        let job_id = crate::testkit::json_of(&bytes)["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        let done = wait_job(&c.app, &session, &job_id).await;
        assert_eq!(done["state"], "failed");

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn entry_count_line_length_and_uncompressed_limits_enforced() {
        // Entry count.
        let c = crate::testkit::ctx_custom(|cfg| cfg.imports.max_entries = 2).await;
        let (_u, session) = user_session(&c, "kim").await;
        let zip = make_zip(&[
            ("user.json", b"{}"),
            ("listens/a.jsonl", b"{\"a\":1}\n"),
            ("listens/b.jsonl", b"{\"b\":1}\n"),
        ]);
        let (_, _, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&session),
            "many.zip",
            &zip,
            None,
        )
        .await;
        let job_id = crate::testkit::json_of(&bytes)["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        let done = wait_job(&c.app, &session, &job_id).await;
        assert_eq!(done["state"], "failed");
        assert!(done["error"].as_str().unwrap().contains("entries"));
        std::fs::remove_dir_all(&c.dir).ok();

        // Line length.
        let c = crate::testkit::ctx_custom(|cfg| cfg.imports.max_line_bytes = 16).await;
        let (_u, session) = user_session(&c, "kim").await;
        let long_line = format!("{}\n", "x".repeat(100));
        let zip = make_zip(&[("listens/a.jsonl", long_line.as_bytes())]);
        let (_, _, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&session),
            "long.zip",
            &zip,
            None,
        )
        .await;
        let job_id = crate::testkit::json_of(&bytes)["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        let done = wait_job(&c.app, &session, &job_id).await;
        assert_eq!(done["state"], "failed");
        assert!(done["error"].as_str().unwrap().contains("line limit"));
        std::fs::remove_dir_all(&c.dir).ok();

        // Uncompressed bytes (1 MiB cap; ~1.2 MiB of listens).
        let c = crate::testkit::ctx_custom(|cfg| cfg.imports.max_uncompressed_mb = 1).await;
        let (_u, session) = user_session(&c, "kim").await;
        let mut data = Vec::new();
        while data.len() < 1_200_000 {
            data.extend_from_slice(b"{\"listened_at\": 1.0, \"recording_msid\": \"m\"}\n");
        }
        let zip = make_zip(&[("listens/a.jsonl", &data)]);
        let (_, _, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&session),
            "fat.zip",
            &zip,
            None,
        )
        .await;
        let job_id = crate::testkit::json_of(&bytes)["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        let done = wait_job(&c.app, &session, &job_id).await;
        assert_eq!(done["state"], "failed");
        assert!(done["error"].as_str().unwrap().contains("uncompressed"));
        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn import_rate_limit_blocks_excess_uploads() {
        let c = crate::testkit::ctx_custom(|cfg| cfg.imports.rate_per_hour = 2).await;
        let (_u, session) = user_session(&c, "kim").await;
        let zip = make_zip(&[("listens/a.jsonl", b"{\"a\":1}\n")]);
        for i in 0..2 {
            let (status, _, _) = crate::testkit::request_multipart(
                &c.app,
                "/api/me/imports/listenbrainz",
                Some(&session),
                "a.zip",
                &zip,
                None,
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "upload {i}");
        }
        let (status, _, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&session),
            "a.zip",
            &zip,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(crate::testkit::json_of(&bytes)["error"].is_string());

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn jobs_are_private_and_there_is_no_admin_import_endpoint() {
        let c = crate::testkit::ctx().await;
        let (_a, alice) = user_session(&c, "alice").await;
        let (_b, bob) = user_session(&c, "bob").await;
        let zip = make_zip(&[("listens/a.jsonl", b"{\"a\":1}\n")]);
        let (_, _, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(&alice),
            "a.zip",
            &zip,
            None,
        )
        .await;
        let job_id = crate::testkit::json_of(&bytes)["job_id"]
            .as_str()
            .unwrap()
            .to_string();

        // Another user's job is indistinguishable from a missing one.
        let (status, _, _) = crate::testkit::request(
            &c.app,
            "GET",
            &format!("/api/me/imports/{job_id}"),
            Some(&bob),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // No admin import endpoint exists (route table has none).
        let (status, _, _) = crate::testkit::request(
            &c.app,
            "POST",
            "/api/admin/imports/listenbrainz",
            Some(&bob),
            Some(serde_json::json!({})),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        std::fs::remove_dir_all(&c.dir).ok();
    }

    // ------------------------------------------- 9.2 signal mapping

    /// One ListenBrainz-shaped listen line (nested track_metadata).
    fn listen_line(msid: &str, artist: &str, title: &str, mbid: Option<&str>, ts: f64) -> String {
        let mut tm = format!(
            r#"{{"recording_msid": "{msid}", "artist_name": "{artist}", "track_name": "{title}""#
        );
        if let Some(m) = mbid {
            tm.push_str(&format!(r#", "recording_mbid": "{m}""#));
        }
        tm.push('}');
        format!(r#"{{"listened_at": {ts}, "track_metadata": {tm}}}"#)
    }

    async fn seed_track(pool: &SqlitePool, id: &str, artist: &str, title: &str, mbid: Option<&str>) {
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, recording_mbid, created_at, updated_at) \
             VALUES (?, ?, 'A', ?, ?, 0, 0)",
        )
        .bind(id)
        .bind(artist)
        .bind(title)
        .bind(mbid)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Upload `lines` as a one-file listens archive; return the finished job.
    async fn import_lines(
        c: &crate::testkit::Ctx,
        session: &str,
        lines: &[String],
    ) -> serde_json::Value {
        let body = lines.join("\n") + "\n";
        let zip = make_zip(&[("listens/2024.jsonl", body.as_bytes())]);
        let (status, _, bytes) = crate::testkit::request_multipart(
            &c.app,
            "/api/me/imports/listenbrainz",
            Some(session),
            "export.zip",
            &zip,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&bytes));
        let job_id = crate::testkit::json_of(&bytes)["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        wait_job(&c.app, session, &job_id).await
    }

    #[tokio::test]
    async fn matched_listen_becomes_imported_completed_play_positive() {
        let c = crate::testkit::ctx().await;
        let (_u, session) = user_session(&c, "kim").await;
        let mbid = uuid::Uuid::new_v4().to_string();
        seed_track(&c.pool, "t1", "Band", "Song", Some(&mbid)).await;

        // Float epoch rounded to integer seconds: 1700000001.7 → ...002.
        let done = import_lines(
            &c,
            &session,
            &[listen_line(&uuid::Uuid::new_v4().to_string(), "Band", "Song", Some(&mbid), 1_700_000_001.7)],
        )
        .await;
        assert_eq!(done["state"], "done", "{done}");
        assert_eq!(done["total_listens"], 1);
        assert_eq!(done["imported"], 1);
        assert_eq!(done["matched"], 1);
        assert_eq!(done["taste_only"], 0);
        let job_id = done["job_id"].as_str().unwrap();

        // The imported positive: a completed play with import provenance,
        // event_ts = round(listened_at) * 1000.
        let (kind, source, ts, job, track): (String, String, i64, Option<String>, Option<String>) =
            sqlx::query_as(
                "SELECT kind, source, event_ts, import_job_id, track_id FROM play_history WHERE user_id = (SELECT user_id FROM import_jobs WHERE id = ?)",
            )
            .bind(job_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
        assert_eq!(kind, "completed");
        assert_eq!(source, "import");
        assert_eq!(ts, 1_700_000_002_000, "float epoch rounded to seconds");
        assert_eq!(job.as_deref(), Some(job_id));
        assert_eq!(track.as_deref(), Some("t1"));

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn msid_mappings_and_normalized_fallback_match_listens() {
        let c = crate::testkit::ctx().await;
        let (_u, session) = user_session(&c, "kim").await;

        // (a) Previously-resolved msid mapping matches without the listen
        // carrying an MBID; the resolution persists on the listen row.
        let mapped = uuid::Uuid::new_v4().to_string();
        let mapped_mbid = uuid::Uuid::new_v4().to_string();
        seed_track(&c.pool, "t-map", "Mapped", "Artist", Some(&mapped_mbid)).await;
        sqlx::query(
            "INSERT INTO msid_mappings (recording_msid, recording_mbid, resolved_at) VALUES (?, ?, 0)",
        )
        .bind(&mapped)
        .bind(&mapped_mbid)
        .execute(&c.pool)
        .await
        .unwrap();

        // (b) Normalized (artist, title) fallback: case/diacritics differ.
        seed_track(&c.pool, "t-norm", "Mötley Crüe", "Same Song", None).await;

        // (c) Ambiguous normalized match stays taste-only.
        seed_track(&c.pool, "t-amb1", "Duo", "Track", None).await;
        seed_track(&c.pool, "t-amb2", "DUO", "track", None).await;

        let done = import_lines(
            &c,
            &session,
            &[
                listen_line(&mapped, "Mapped", "Artist", None, 1_700_000_010.0),
                listen_line(&uuid::Uuid::new_v4().to_string(), "mötley crüe", "SAME SONG", None, 1_700_000_011.0),
                listen_line(&uuid::Uuid::new_v4().to_string(), "Duo", "Track", None, 1_700_000_012.0),
            ],
        )
        .await;
        assert_eq!(done["state"], "done", "{done}");
        assert_eq!(done["imported"], 3);
        assert_eq!(done["matched"], 2, "mapping + normalized fallback match");
        assert_eq!(done["taste_only"], 1, "ambiguous stays taste-only");

        let (mbid_stored,): (Option<String>,) = sqlx::query_as(
            "SELECT recording_mbid FROM imported_listens WHERE recording_msid = ?",
        )
        .bind(&mapped)
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(mbid_stored.as_deref(), Some(mapped_mbid.as_str()), "resolution persisted");

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn taste_only_listens_stay_signals_and_queue_enrichment() {
        let c = crate::testkit::ctx().await;
        let (_u, session) = user_session(&c, "kim").await;
        let unknown_msid = uuid::Uuid::new_v4().to_string();
        let unknown_mbid = uuid::Uuid::new_v4().to_string();

        let done = import_lines(
            &c,
            &session,
            &[
                // No MBID, no mapping, nothing local: lookup path.
                listen_line(&unknown_msid, "Nobody", "Nowhere", None, 1_700_000_020.0),
                // Known MBID but no local track: recording-metadata path.
                listen_line(&uuid::Uuid::new_v4().to_string(), "Remote", "Artist", Some(&unknown_mbid), 1_700_000_021.0),
            ],
        )
        .await;
        assert_eq!(done["state"], "done", "{done}");
        assert_eq!(done["matched"], 0);
        assert_eq!(done["taste_only"], 2);

        // Taste-only listens are stored (signals) with no track link.
        let (n, linked): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), SUM(CASE WHEN track_id IS NOT NULL THEN 1 ELSE 0 END) FROM imported_listens",
        )
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(linked, 0);

        // Unknown msid queued for the lookup path; unknown MBID queued
        // for recording metadata (genre seeding for inclination).
        let (lookups,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM enrichment_queue WHERE kind = 'lookup' AND mbid LIKE ?",
        )
        .bind(format!("%{unknown_msid}%"))
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(lookups, 1);
        let (recordings,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM enrichment_queue WHERE kind = 'recording' AND mbid = ?",
        )
        .bind(&unknown_mbid)
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(recordings, 1);

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn reupload_is_idempotent_by_rounded_listened_at_and_msid() {
        let c = crate::testkit::ctx().await;
        let (_u, session) = user_session(&c, "kim").await;
        let mbid = uuid::Uuid::new_v4().to_string();
        seed_track(&c.pool, "t1", "Band", "Song", Some(&mbid)).await;
        let lines = vec![
            listen_line(&uuid::Uuid::new_v4().to_string(), "Band", "Song", Some(&mbid), 1_700_000_030.0),
            listen_line(&uuid::Uuid::new_v4().to_string(), "Ghost", "Absent", None, 1_700_000_031.0),
            listen_line(&uuid::Uuid::new_v4().to_string(), "Ghost", "Absent", None, 1_700_000_032.0),
        ];

        let first = import_lines(&c, &session, &lines).await;
        assert_eq!(first["state"], "done", "{first}");
        assert_eq!(first["imported"], serde_json::json!(3));
        assert_eq!(first["matched"], serde_json::json!(1));
        assert_eq!(first["taste_only"], serde_json::json!(2));

        // Same archive again: every line is a dedupe hit — zero new
        // signals, zero duplicate play_history rows.
        let second = import_lines(&c, &session, &lines).await;
        assert_eq!(second["state"], "done", "{second}");
        assert_eq!(second["total_listens"], 3);
        assert_eq!(second["imported"], 0);
        assert_eq!(second["matched"], 0);
        assert_eq!(second["taste_only"], 0);
        let (listens,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM imported_listens").fetch_one(&c.pool).await.unwrap();
        assert_eq!(listens, 3);
        let (plays,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM play_history WHERE source = 'import'",
        )
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(plays, 1, "no duplicate imported play signal");

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn lines_without_a_dedupe_key_are_skipped_not_fatal() {
        let c = crate::testkit::ctx().await;
        let (_u, session) = user_session(&c, "kim").await;
        let done = import_lines(
            &c,
            &session,
            &[
                r#"{"some_other_record": true}"#.to_string(), // valid JSON, no dedupe key
                listen_line(&uuid::Uuid::new_v4().to_string(), "Band", "Song", None, 1_700_000_040.0),
            ],
        )
        .await;
        assert_eq!(done["state"], "done", "{done}");
        assert_eq!(done["total_listens"], 1, "keyless line skipped");

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn clear_endpoint_removes_imported_history_only() {
        let c = crate::testkit::ctx().await;
        let (user_id, session) = user_session(&c, "kim").await;
        let mbid = uuid::Uuid::new_v4().to_string();
        seed_track(&c.pool, "t1", "Band", "Song", Some(&mbid)).await;
        import_lines(
            &c,
            &session,
            &[
                listen_line(&uuid::Uuid::new_v4().to_string(), "Band", "Song", Some(&mbid), 1_700_000_050.0),
                listen_line(&uuid::Uuid::new_v4().to_string(), "Ghost", "Absent", None, 1_700_000_051.0),
            ],
        )
        .await;
        // A native client play must survive the clear.
        sqlx::query(
            "INSERT INTO play_history (id, user_id, track_id, kind, event_ts, source) \
             VALUES ('native1', ?, 't1', 'completed', 0, 'client')",
        )
        .bind(&user_id)
        .execute(&c.pool)
        .await
        .unwrap();

        // Unauthenticated clear is rejected.
        let (status, _, _) = crate::testkit::request(&c.app, "DELETE", "/api/me/imports", None, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, headers, bytes) =
            crate::testkit::request(&c.app, "DELETE", "/api/me/imports", Some(&session), None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(crate::testkit::json_of(&bytes)["cleared"], true);

        let (listens,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM imported_listens").fetch_one(&c.pool).await.unwrap();
        assert_eq!(listens, 0);
        let (imported_plays, client_plays): (i64, i64) = sqlx::query_as(
            "SELECT SUM(CASE WHEN source = 'import' THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN source = 'client' THEN 1 ELSE 0 END) \
             FROM play_history",
        )
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(imported_plays, 0);
        assert_eq!(client_plays, 1, "native history untouched");

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn sample_export_shape_imports_with_accurate_counts() {
        // The verified sample-export shape: 2,627 listens carrying
        // 1,336 unique recording MBIDs. 200 of those MBIDs exist as
        // local tracks; the rest stay taste-only and queue for
        // enrichment. Counts must be exact.
        let c = crate::testkit::ctx().await;
        let (_u, session) = user_session(&c, "kim").await;

        const LISTENS: usize = 2_627;
        const MBIDS: usize = 1_336;
        const LOCAL: usize = 200;
        let mbids: Vec<String> = (0..MBIDS).map(|_| uuid::Uuid::new_v4().to_string()).collect();
        let msids: Vec<String> = (0..MBIDS).map(|_| uuid::Uuid::new_v4().to_string()).collect();
        for i in 0..LOCAL {
            seed_track(&c.pool, &format!("t{i}"), &format!("Artist {i}"), &format!("Song {i}"), Some(&mbids[i]))
                .await;
        }
        let lines: Vec<String> = (0..LISTENS)
            .map(|k| {
                let i = k % MBIDS;
                listen_line(
                    &msids[i],
                    &format!("Artist {i}"),
                    &format!("Song {i}"),
                    Some(&mbids[i]),
                    (1_700_000_000 + k as i64) as f64,
                )
            })
            .collect();

        let done = import_lines(&c, &session, &lines).await;
        assert_eq!(done["state"], "done", "{done}");
        assert_eq!(done["total_listens"], serde_json::json!(LISTENS as i64));
        assert_eq!(done["imported"], serde_json::json!(LISTENS as i64));
        // k % 1336 < 200 matches a local track: k in [0,200) ∪ [1336,1536).
        let matched = (0..LISTENS).filter(|k| k % MBIDS < LOCAL).count() as i64;
        assert_eq!(matched, 400, "sanity on the expected match count");
        assert_eq!(done["matched"], serde_json::json!(matched));
        assert_eq!(done["taste_only"], serde_json::json!(LISTENS as i64 - matched));

        // Every taste-only distinct MBID queued exactly once for
        // recording metadata (genre seeding for inclination).
        let (queued,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM enrichment_queue WHERE kind = 'recording'",
        )
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(queued, (MBIDS - LOCAL) as i64);

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn taste_genre_weights_come_from_cached_metadata_with_decay() {
        let c = crate::testkit::ctx().await;
        let (user_id, _session) = user_session(&c, "kim").await;
        // Taste-only listen, resolved through an msid mapping, with the
        // recording's genres cached.
        let msid = uuid::Uuid::new_v4().to_string();
        let mbid = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO imported_listens (id, user_id, listened_at, recording_msid, created_at) \
             VALUES (?, ?, ?, ?, 0)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&user_id)
        .bind(1_700_000_000_i64)
        .bind(&msid)
        .execute(&c.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO msid_mappings (recording_msid, recording_mbid, resolved_at) VALUES (?, ?, 0)",
        )
        .bind(&msid)
        .bind(&mbid)
        .execute(&c.pool)
        .await
        .unwrap();
        let genres = serde_json::to_string(&vec![crate::enrich::GenreTag {
            mbid: None,
            name: "Rock".into(),
            count: 5,
        }])
        .unwrap();
        sqlx::query(
            "INSERT INTO mb_recording_metadata \
               (recording_mbid, artist_credits, genres, tags, provenance, refreshed_at) \
             VALUES (?, '', ?, '[]', 'listenbrainz', 0)",
        )
        .bind(&mbid)
        .bind(&genres)
        .execute(&c.pool)
        .await
        .unwrap();

        let cfg = crate::config::SequencerConfig::default();
        // Exactly one half-life after the listen.
        let now = (1_700_000_000 + 30 * 86400) * 1000;
        let w = crate::imports::load_taste_genre_weights(&c.pool, &user_id, &cfg, now)
            .await
            .unwrap();
        let (weight, events) = w.get("Rock").expect("Rock bucket present");
        let expected = cfg.completed_weight * 0.5; // 2^(-30d/30d)
        assert!((weight - expected).abs() < 1e-9, "{weight} vs {expected}");
        assert!((events - 1.0).abs() < 1e-9);

        std::fs::remove_dir_all(&c.dir).ok();
    }

    #[tokio::test]
    async fn startup_sweep_fails_interrupted_jobs_and_prunes_spool() {
        let c = crate::testkit::ctx().await;
        let (user_id, _session) = user_session(&c, "kim").await;
        let now = now_ms();
        sqlx::query(
            "INSERT INTO import_jobs (id, user_id, state, total_listens, imported, \
             matched, taste_only, created_at, updated_at) \
             VALUES ('j1', ?, 'processing', 0, 0, 0, 0, ?, ?)",
        )
        .bind(&user_id)
        .bind(now)
        .bind(now)
        .execute(&c.pool)
        .await
        .unwrap();
        let spool = c.dir.join("imports-spool");
        std::fs::create_dir_all(&spool).unwrap();
        std::fs::write(spool.join("stale.zip"), b"x").unwrap();

        crate::imports::startup_sweep(&c.pool, std::path::Path::new(&c.dir).join("t.db").as_path())
            .await
            .unwrap();

        let (state, error): (String, Option<String>) = sqlx::query_as(
            "SELECT state, error FROM import_jobs WHERE id = 'j1'",
        )
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(state, "failed");
        assert!(error.unwrap().contains("restart"));
        assert!(!spool.join("stale.zip").exists(), "stale spool pruned");

        std::fs::remove_dir_all(&c.dir).ok();
    }
}
