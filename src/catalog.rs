//! Catalog listing/read endpoints (design.md Decision 14): a read-only
//! `GET /api/catalog/tracks` (+ detail) for authenticated users, backed by the
//! shared catalog. Tombstoned (merged-away) tracks are never listed; the
//! detail endpoint reports a tombstone instead of dangling. Auth responses
//! are `no-store` (Decision 9).

use axum::{
    extract::{Path, Query, State},
    http::header::CACHE_CONTROL,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::session::AuthUser;

/// One catalog row: a logical track with source counts (active tracks only).
#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct TrackSummary {
    pub track_id: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub title: Option<String>,
    pub genre: Option<String>,
    pub year: Option<i64>,
    pub recording_mbid: Option<String>,
    pub artist_mbid: Option<String>,
    pub release_mbid: Option<String>,
    pub release_group_mbid: Option<String>,
    pub dedupe_state: String,
    pub source_count: i64,
    pub available_sources: i64,
}

/// File source detail for the read endpoint / admin views.
#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct SourceView {
    pub source_id: String,
    pub root_path: String,
    pub rel_path: String,
    pub format: Option<String>,
    pub encoding: Option<String>,
    pub bitrate: Option<i64>,
    pub size_bytes: i64,
    pub duration_ms: i64,
    pub added_at: i64,
    pub unavailable: bool,
}

/// Full track read: metadata + all file sources. `merged_into` is set when the
/// track was tombstoned by a merge (never listed, resolvable for inspection).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackDetail {
    #[serde(flatten)]
    pub summary: TrackSummary,
    pub merged_into: Option<String>,
    pub sources: Vec<SourceView>,
    /// CAA cover image id from the shared MB metadata cache when enriched
    /// (task 8.2 populates it). The client composes Cover Art Archive
    /// artwork URLs from it plus the release MBID for Media Session
    /// metadata (task 6.2); `None` until enrichment lands.
    pub caa_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct CatalogQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub q: Option<String>,
}

/// List active (non-tombstoned) tracks, deterministic order, source counts.
/// `search` (optional) filters artist/album/title with a case-insensitive
/// substring match.
pub async fn list_tracks(
    pool: &SqlitePool,
    limit: i64,
    offset: i64,
    search: Option<&str>,
) -> anyhow::Result<(Vec<TrackSummary>, i64)> {
    let like = search.map(|s| format!("%{}%", s.trim())).filter(|s| s.len() > 2);
    let total: (i64,) = match &like {
        Some(pat) => sqlx::query_as(
            "SELECT COUNT(*) FROM logical_tracks t \
             WHERE t.merged_into_id IS NULL \
               AND (t.artist LIKE ? OR t.album LIKE ? OR t.title LIKE ?)",
        )
        .bind(pat)
        .bind(pat)
        .bind(pat)
        .fetch_one(pool)
        .await?,
        None => sqlx::query_as(
            "SELECT COUNT(*) FROM logical_tracks WHERE merged_into_id IS NULL",
        )
        .fetch_one(pool)
        .await?,
    };
    let base = "SELECT t.id AS track_id, t.artist, t.album, t.title, t.genre, t.year, \
         t.recording_mbid, t.artist_mbid, t.release_mbid, t.release_group_mbid, \
         t.dedupe_state, \
         (SELECT COUNT(*) FROM track_sources s WHERE s.track_id = t.id) AS source_count, \
         (SELECT COUNT(*) FROM track_sources s WHERE s.track_id = t.id \
           AND s.unavailable_at IS NULL) AS available_sources \
         FROM logical_tracks t ";
    let order = "ORDER BY t.artist IS NULL, t.artist COLLATE NOCASE, \
         t.album IS NULL, t.album COLLATE NOCASE, \
         t.title IS NULL, t.title COLLATE NOCASE, t.id LIMIT ? OFFSET ?";
    let tracks: Vec<TrackSummary> = match &like {
        // Injection audit: `base`/`order` are fixed module-internal SQL
        // fragments (no user input); the search pattern is bound as a
        // parameter.
        Some(pat) => sqlx::query_as::<_, TrackSummary>(sqlx::AssertSqlSafe(format!(
            "{base}WHERE t.merged_into_id IS NULL \
             AND (t.artist LIKE ? OR t.album LIKE ? OR t.title LIKE ?) {order}"
        )))
        .bind(pat)
        .bind(pat)
        .bind(pat)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?,
        None => sqlx::query_as::<_, TrackSummary>(sqlx::AssertSqlSafe(format!(
            "{base}WHERE t.merged_into_id IS NULL {order}"
        )))
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?,
    };
    Ok((tracks, total.0))
}

/// One row of the admin "bad metadata" review list (change:
/// metadata-completion): a live track missing at least one display field,
/// plus its first available source for location display.
#[derive(Debug, sqlx::FromRow)]
pub struct IncompleteTrack {
    pub track_id: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub title: Option<String>,
    pub genre: Option<String>,
    pub year: Option<i64>,
    pub source_path: Option<String>,
    pub duration_ms: Option<i64>,
}

/// Tracks with an empty (NULL or whitespace) artist, album, or title —
/// the review queue for path/filename derivation leftovers. Tombstoned
/// tracks are excluded; blanks sort last within each field's group so
/// populated rows lead, then a stable id tiebreak.
pub async fn list_incomplete_metadata(
    pool: &SqlitePool,
    limit: i64,
    offset: i64,
) -> anyhow::Result<(Vec<IncompleteTrack>, i64)> {
    // Fixed fragments only (no user input reaches the SQL text).
    const WHERE_INCOMPLETE: &str = "WHERE t.merged_into_id IS NULL \
       AND (TRIM(COALESCE(t.artist, '')) = '' \
         OR TRIM(COALESCE(t.album, '')) = '' \
         OR TRIM(COALESCE(t.title, '')) = '')";
    const ORDER_INCOMPLETE: &str = "ORDER BY (TRIM(COALESCE(t.artist, '')) = '') ASC, \
       COALESCE(t.artist, '') COLLATE NOCASE, \
       (TRIM(COALESCE(t.album, '')) = '') ASC, \
       COALESCE(t.album, '') COLLATE NOCASE, \
       (TRIM(COALESCE(t.title, '')) = '') ASC, \
       COALESCE(t.title, '') COLLATE NOCASE, t.id";
    let total: (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM logical_tracks t {WHERE_INCOMPLETE}"
    )))
    .fetch_one(pool)
    .await?;
    let tracks: Vec<IncompleteTrack> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT t.id AS track_id, t.artist, t.album, t.title, t.genre, t.year, \
         (SELECT s.root_path || '/' || s.rel_path FROM track_sources s \
           WHERE s.track_id = t.id AND s.unavailable_at IS NULL \
           ORDER BY s.rel_path LIMIT 1) AS source_path, \
         (SELECT MAX(s.duration_ms) FROM track_sources s WHERE s.track_id = t.id) AS duration_ms \
         FROM logical_tracks t {WHERE_INCOMPLETE} {ORDER_INCOMPLETE} \
         LIMIT ? OFFSET ?"
    )))
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok((tracks, total.0))
}

/// Read one track with its sources. Returns `None` only for unknown ids;
/// tombstoned tracks resolve with `merged_into` set (no dangling references).
pub async fn get_track(pool: &SqlitePool, track_id: &str) -> anyhow::Result<Option<TrackDetail>> {
    let summary: Option<TrackSummary> = sqlx::query_as::<_, TrackSummary>(
        "SELECT t.id AS track_id, t.artist, t.album, t.title, t.genre, t.year, \
         t.recording_mbid, t.artist_mbid, t.release_mbid, t.release_group_mbid, \
         t.dedupe_state, \
         (SELECT COUNT(*) FROM track_sources s WHERE s.track_id = t.id) AS source_count, \
         (SELECT COUNT(*) FROM track_sources s WHERE s.track_id = t.id \
           AND s.unavailable_at IS NULL) AS available_sources \
         FROM logical_tracks t WHERE t.id = ?",
    )
    .bind(track_id)
    .fetch_optional(pool)
    .await?;
    let Some(summary) = summary else {
        return Ok(None);
    };
    let merged_row = sqlx::query_as::<_, (Option<String>,)>(
        "SELECT merged_into_id FROM logical_tracks WHERE id = ?",
    )
    .bind(track_id)
    .fetch_optional(pool)
    .await?;
    let merged_into = merged_row.and_then(|(m,)| m);
    let sources: Vec<SourceView> = sqlx::query_as::<_, SourceView>(
        "SELECT s.source_id, s.root_path, s.rel_path, s.format, s.encoding, s.bitrate, \
         s.size_bytes, s.duration_ms, s.added_at, \
         (s.unavailable_at IS NOT NULL) AS unavailable \
         FROM track_sources s WHERE s.track_id = ? ORDER BY s.rel_path",
    )
    .bind(track_id)
    .fetch_all(pool)
    .await?;
    // CAA cover id passthrough for client artwork (task 6.2): the shared
    // MB metadata cache is empty until enrichment (task 8.2) lands, so
    // this is `None` for most tracks today.
    let caa_row = sqlx::query_as::<_, (Option<i64>,)>(
        "SELECT m.caa_id FROM logical_tracks t \
         LEFT JOIN mb_recording_metadata m ON m.recording_mbid = t.recording_mbid \
         WHERE t.id = ?",
    )
    .bind(track_id)
    .fetch_optional(pool)
    .await?;
    Ok(Some(TrackDetail {
        summary,
        merged_into,
        sources,
        caa_id: caa_row.and_then(|(c,)| c),
    }))
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(CACHE_CONTROL, "no-store".parse().unwrap());
    res
}

/// `GET /api/catalog/tracks` — authenticated users only (Decision 14).
pub async fn list_handler(
    State(state): State<crate::AppState>,
    _user: AuthUser,
    Query(q): Query<CatalogQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let offset = q.offset.unwrap_or(0).max(0);
    match list_tracks(&state.pool, limit, offset, q.q.as_deref()).await {
        Ok((tracks, total)) => no_store(
            Json(serde_json::json!({
                "tracks": tracks,
                "total": total,
                "limit": limit,
                "offset": offset,
            }))
            .into_response(),
        ),
        Err(err) => {
            tracing::error!(error = %err, "catalog list failed");
            no_store(
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": "catalog listing failed" })),
                )
                    .into_response(),
            )
        }
    }
}

/// `GET /api/catalog/tracks/{trackId}` — authenticated users only.
pub async fn get_handler(
    State(state): State<crate::AppState>,
    _user: AuthUser,
    Path(track_id): Path<String>,
) -> Response {
    match get_track(&state.pool, &track_id).await {
        Ok(Some(detail)) => no_store(Json(detail).into_response()),
        Ok(None) => no_store(
            (
                axum::http::StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": "unknown track" })),
            )
                .into_response(),
        ),
        Err(err) => {
            tracing::error!(error = %err, "catalog read failed");
            no_store(
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": "catalog read failed" })),
                )
                    .into_response(),
            )
        }
    }
}