//! Admin web surface (design.md Decision 10): the authenticated minimal admin
//! web view for dedupe ambiguity review — side-by-side metadata/sources,
//! suggested groups, merge/split/override (never-auto-group) — plus catalog
//! browse. Account management stays CLI-only.
//!
//! Merge semantics (Decision 3): remap every per-user reference (feedback,
//! selection log, play history, queue, imported-listen rows — imports live in
//! `feedback_events`/`play_history` with `source='import'`) to the target
//! track, attach the merged-away track's file sources, and tombstone the old
//! ID (`merged_into_id`, reserved) so stale references never dangle. Split
//! semantics: create a new logical track and move the chosen sources;
//! references stay with the original.
//!
//! Persistence across rescans (Decision 3/12): tombstoned IDs are excluded
//! from auto-processing, and `dedupe_state` 'manual'/'never_auto_group'
//! tracks are left alone by the dedupe pass, so admin decisions survive.
//!
//! Endpoints follow Decision 14's admin web view surface; the action
//! endpoints are dual-mode: `HX-Request` (htmx) gets a re-rendered review
//! fragment, plain clients get JSON with proper status codes.

use std::time::{SystemTime, UNIX_EPOCH};

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    http::{
        header::{CACHE_CONTROL, CONTENT_TYPE},
        HeaderMap, StatusCode,
    },
    response::{Html, IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use sqlx::{Sqlite, SqlitePool, Transaction};
use uuid::Uuid;

use crate::catalog::{self, SourceView};
use crate::dedupe::{self, SourceInfo};
use crate::session::AdminUser;

/// Valid `logical_tracks.dedupe_state` values (migration 0001).
pub const DEDUPE_STATES: &[&str] = &["auto", "manual", "never_auto_group"];

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

impl AdminError {
    fn status(&self) -> StatusCode {
        match self {
            AdminError::BadRequest(_) => StatusCode::BAD_REQUEST,
            AdminError::NotFound(_) => StatusCode::NOT_FOUND,
            AdminError::Conflict(_) => StatusCode::CONFLICT,
            AdminError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

// ------------------------------------------------------------------ records

#[derive(sqlx::FromRow)]
pub struct TrackMeta {
    id: String,
    artist: Option<String>,
    album: Option<String>,
    title: Option<String>,
    genre: Option<String>,
    year: Option<i64>,
    recording_mbid: Option<String>,
    artist_mbid: Option<String>,
    release_mbid: Option<String>,
    release_group_mbid: Option<String>,
    dedupe_state: String,
    merged_into_id: Option<String>,
}

async fn load_track(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<TrackMeta>> {
    sqlx::query_as::<_, TrackMeta>(
        "SELECT id, artist, album, title, genre, year, recording_mbid, artist_mbid, \
         release_mbid, release_group_mbid, dedupe_state, merged_into_id \
         FROM logical_tracks WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

// ------------------------------------------------------------------- merge

#[derive(Debug, Default)]
pub struct MergeOutcome {
    pub feedback_events: u64,
    pub selection_events: u64,
    pub play_history: u64,
    pub queue_items: u64,
    pub moved_sources: u64,
    pub tombstoned: usize,
}

/// `table` is always one of the fixed internal reference tables; the value is
/// interpolated, never user input.
async fn remap_table(
    tx: &mut Transaction<'_, Sqlite>,
    table: &str,
    from: &str,
    to: &str,
) -> sqlx::Result<u64> {
    // Injection audit: `table` is interpolated from a fixed internal
    // whitelist — callers pass only the literal names of the four per-user
    // reference tables (feedback_events, selection_events, play_history,
    // queue_items); the from/to track ids are bound as parameters.
    let res = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE {table} SET track_id = ? WHERE track_id = ?"
    )))
    .bind(to)
    .bind(from)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected())
}

fn resolve_reviews_sql(track_ids: &[String]) -> String {
    let mut sql = String::from(
        "UPDATE dedupe_review SET status = 'resolved', resolved_at = ?, resolution = ? \
         WHERE status = 'open' AND (",
    );
    for (i, _) in track_ids.iter().enumerate() {
        if i > 0 {
            sql.push_str(" OR ");
        }
        sql.push_str("track_ids LIKE ?");
    }
    sql.push(')');
    sql
}

/// Mark open reviews touching any of `track_ids` resolved (the admin has seen
/// and decided). `track_ids` is a JSON array of UUID-ish ids; ids contain no
/// LIKE wildcards.
async fn resolve_reviews_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    track_ids: &[String],
    resolution: &str,
) -> sqlx::Result<u64> {
    if track_ids.is_empty() {
        return Ok(0);
    }
    let sql = resolve_reviews_sql(track_ids);
    // Injection audit: the SQL skeleton is fixed text plus `?`
    // placeholders (resolve_reviews_sql only appends " OR track_ids LIKE
    // ?"); the track ids are bound as parameters below, never interpolated
    // into the SQL string.
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(now_ms()).bind(resolution);
    for id in track_ids {
        q = q.bind(format!("%\"{id}\"%"));
    }
    Ok(q.execute(&mut **tx).await?.rows_affected())
}

/// Merge donor tracks into the target: remap all per-user references, attach
/// the donors' file sources, tombstone the donors. Atomic per call.
pub async fn merge_tracks(
    pool: &SqlitePool,
    target: &str,
    donors: &[String],
) -> Result<MergeOutcome, AdminError> {
    if donors.is_empty() {
        return Err(AdminError::BadRequest(
            "no donor tracks given".to_string(),
        ));
    }
    let target_meta = load_track(pool, target)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("unknown target track {target}")))?;
    if target_meta.merged_into_id.is_some() {
        return Err(AdminError::Conflict(format!(
            "target {target} is already merged away"
        )));
    }
    for donor in donors {
        if donor == target {
            return Err(AdminError::BadRequest(
                "donor must differ from target".to_string(),
            ));
        }
        let meta = load_track(pool, donor)
            .await?
            .ok_or_else(|| AdminError::NotFound(format!("unknown donor track {donor}")))?;
        if meta.merged_into_id.is_some() {
            return Err(AdminError::Conflict(format!(
                "donor {donor} is already merged away"
            )));
        }
    }

    let mut tx = pool.begin().await?;
    let mut outcome = MergeOutcome::default();
    let mut touched: Vec<String> = vec![target.to_string()];
    for donor in donors {
        // Remap every per-user reference (feedback, selection log, play
        // history, queue). Imported listens ride in feedback_events /
        // play_history with source='import' and are covered by the same
        // remap.
        outcome.feedback_events += remap_table(&mut tx, "feedback_events", donor, target).await?;
        outcome.selection_events +=
            remap_table(&mut tx, "selection_events", donor, target).await?;
        outcome.play_history += remap_table(&mut tx, "play_history", donor, target).await?;
        outcome.queue_items += remap_table(&mut tx, "queue_items", donor, target).await?;
        // Attach the merged-away track's file sources to the target.
        let res = sqlx::query("UPDATE file_sources SET track_id = ? WHERE track_id = ?")
            .bind(target)
            .bind(donor)
            .execute(&mut *tx)
            .await?;
        outcome.moved_sources += res.rows_affected();
        // Tombstone the old ID (reserved, marked merged-into) so stale
        // references never dangle.
        sqlx::query(
            "UPDATE logical_tracks SET merged_into_id = ?, updated_at = ? \
             WHERE id = ? AND merged_into_id IS NULL",
        )
        .bind(target)
        .bind(now_ms())
        .bind(donor)
        .execute(&mut *tx)
        .await?;
        outcome.tombstoned += 1;
        touched.push(donor.clone());
    }
    resolve_reviews_in_tx(&mut tx, &touched, "merged").await?;
    tx.commit().await?;
    Ok(outcome)
}

// ------------------------------------------------------------------- split

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitRequest {
    pub track_id: String,
    #[serde(default, deserialize_with = "one_or_many")]
    pub source_ids: Vec<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub title: Option<String>,
}

#[derive(Debug)]
pub struct SplitOutcome {
    pub new_track_id: String,
    pub moved_sources: u64,
    pub original_sources_left: i64,
}

/// Split: create a new logical track and move the chosen sources onto it.
/// References (feedback/history/queue/imports) stay with the original track
/// (Decision 3). Metadata is copied from the original unless overridden.
pub async fn split_track(
    pool: &SqlitePool,
    req: &SplitRequest,
) -> Result<SplitOutcome, AdminError> {
    if req.source_ids.is_empty() {
        return Err(AdminError::BadRequest(
            "select at least one source to move".to_string(),
        ));
    }
    let orig = load_track(pool, &req.track_id)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("unknown track {}", req.track_id)))?;
    if orig.merged_into_id.is_some() {
        return Err(AdminError::Conflict(format!(
            "track {} is already merged away",
            req.track_id
        )));
    }
    for sid in &req.source_ids {
        let owner: Option<(String,)> =
            sqlx::query_as("SELECT track_id FROM file_sources WHERE id = ?")
                .bind(sid)
                .fetch_optional(pool)
                .await?;
        match owner {
            None => return Err(AdminError::NotFound(format!("unknown source {sid}"))),
            Some((t,)) if t != req.track_id => {
                return Err(AdminError::BadRequest(format!(
                    "source {sid} belongs to another track"
                )));
            }
            _ => {}
        }
    }

    let override_or = |v: &Option<String>, fallback: Option<String>| {
        v.as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or(fallback)
    };
    let artist = override_or(&req.artist, orig.artist.clone());
    let album = override_or(&req.album, orig.album.clone());
    let title = override_or(&req.title, orig.title.clone());

    let mut tx = pool.begin().await?;
    let new_id = Uuid::new_v4().to_string();
    let now = now_ms();
    sqlx::query(
        "INSERT INTO logical_tracks (id, artist, album, title, genre, year, \
         recording_mbid, artist_mbid, release_mbid, release_group_mbid, \
         dedupe_state, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'manual', ?, ?)",
    )
    .bind(&new_id)
    .bind(artist)
    .bind(album)
    .bind(title)
    .bind(orig.genre)
    .bind(orig.year)
    .bind(orig.recording_mbid)
    .bind(orig.artist_mbid)
    .bind(orig.release_mbid)
    .bind(orig.release_group_mbid)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let mut moved = 0u64;
    for sid in &req.source_ids {
        let res = sqlx::query("UPDATE file_sources SET track_id = ? WHERE id = ? AND track_id = ?")
            .bind(&new_id)
            .bind(sid)
            .bind(&req.track_id)
            .execute(&mut *tx)
            .await?;
        moved += res.rows_affected();
    }
    // References stay with the original — no remapping here (Decision 3).
    // Mark the original manual unless a never-auto-group override stands
    // (overrides survive merge/split).
    sqlx::query(
        "UPDATE logical_tracks SET dedupe_state = 'manual', updated_at = ? \
         WHERE id = ? AND dedupe_state = 'auto'",
    )
    .bind(now)
    .bind(&req.track_id)
    .execute(&mut *tx)
    .await?;
    resolve_reviews_in_tx(&mut tx, &[req.track_id.clone()], "split").await?;
    tx.commit().await?;

    let remaining: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM file_sources WHERE track_id = ?")
            .bind(&req.track_id)
            .fetch_one(pool)
            .await?;
    Ok(SplitOutcome {
        new_track_id: new_id,
        moved_sources: moved,
        original_sources_left: remaining.0,
    })
}

// ---------------------------------------------------------------- override

/// Set a track's dedupe state ('auto' | 'manual' | 'never_auto_group'). The
/// never-auto-group override survives later merge/split actions and keeps the
/// track out of automatic grouping on every rescan.
pub async fn set_override(
    pool: &SqlitePool,
    track_id: &str,
    state: &str,
) -> Result<(), AdminError> {
    if !DEDUPE_STATES.contains(&state) {
        return Err(AdminError::BadRequest(format!(
            "state must be one of {DEDUPE_STATES:?}"
        )));
    }
    let mut tx = pool.begin().await?;
    let res = sqlx::query(
        "UPDATE logical_tracks SET dedupe_state = ?, updated_at = ? \
         WHERE id = ? AND merged_into_id IS NULL",
    )
    .bind(state)
    .bind(now_ms())
    .bind(track_id)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        tx.rollback().await.ok();
        return Err(match load_track(pool, track_id).await? {
            None => AdminError::NotFound(format!("unknown track {track_id}")),
            Some(_) => AdminError::Conflict(format!(
                "track {track_id} is already merged away"
            )),
        });
    }
    resolve_reviews_in_tx(&mut tx, &[track_id.to_string()], "override").await?;
    tx.commit().await?;
    Ok(())
}

// ----------------------------------------------------------- review listing

#[derive(sqlx::FromRow)]
struct ReviewRow {
    id: String,
    created_at: i64,
    reason: String,
    track_ids: String,
}

/// Raw review data shared by the HTML view and the JSON endpoint.
pub struct ReviewData {
    pub id: String,
    pub created_at: i64,
    pub reason: String,
    pub tracks: Vec<TrackData>,
}

pub struct TrackData {
    pub meta: TrackMeta,
    pub sources: Vec<SourceInfo>,
}

/// Load open reviews with live (non-tombstoned) track metadata and sources,
/// sorted for stable side-by-side display.
pub async fn load_reviews(
    pool: &SqlitePool,
    local_roots: &[String],
) -> Result<Vec<ReviewData>, AdminError> {
    let rows: Vec<ReviewRow> = sqlx::query_as::<_, ReviewRow>(
        "SELECT id, created_at, reason, track_ids FROM dedupe_review \
         WHERE status = 'open' ORDER BY created_at",
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for row in rows {
        let ids: Vec<String> = serde_json::from_str(&row.track_ids).unwrap_or_default();
        let mut tracks = Vec::new();
        for id in &ids {
            if let Some(meta) = load_track(pool, id).await? {
                if meta.merged_into_id.is_some() {
                    continue; // merged away: never shown as a live candidate
                }
                let sources = dedupe::sources_for_tracks(
                    pool,
                    std::slice::from_ref(id),
                    local_roots,
                )
                .await
                .remove(id)
                .unwrap_or_default();
                tracks.push(TrackData { meta, sources });
            }
        }
        tracks.sort_by(|a, b| {
            (
                a.meta.artist.clone().unwrap_or_default(),
                a.meta.album.clone().unwrap_or_default(),
                a.meta.title.clone().unwrap_or_default(),
            )
                .cmp(&(
                    b.meta.artist.clone().unwrap_or_default(),
                    b.meta.album.clone().unwrap_or_default(),
                    b.meta.title.clone().unwrap_or_default(),
                ))
        });
        out.push(ReviewData {
            id: row.id,
            created_at: row.created_at,
            reason: row.reason,
            tracks,
        });
    }
    Ok(out)
}

/// Suggested groups within one review: tracks sharing normalized
/// artist+title (Decision 3 normalization) are natural merge candidates.
fn suggested_groups(tracks: &[TrackData]) -> String {
    let mut clusters: Vec<(String, String, usize)> = Vec::new(); // (norm artist, norm title, count)
    let mut labels: Vec<(String, String)> = Vec::new();
    for t in tracks {
        if let (Some(a), Some(ti)) = (&t.meta.artist, &t.meta.title) {
            let na = dedupe::normalize(a);
            let nt = dedupe::normalize(ti);
            if let Some(pos) = clusters
                .iter()
                .position(|(x, y, _)| *x == na && *y == nt)
            {
                clusters[pos].2 += 1;
            } else {
                clusters.push((na, nt, 1));
                labels.push((a.clone(), ti.clone()));
            }
        }
    }
    let suggestions: Vec<String> = clusters
        .iter()
        .enumerate()
        .filter(|(_, (_, _, n))| *n >= 2)
        .map(|(i, (_, _, n))| format!("{n} tracks: {} — {}", labels[i].0, labels[i].1))
        .collect();
    if suggestions.is_empty() {
        "no automatic grouping suggestion — compare the metadata above".to_string()
    } else {
        suggestions.join("; ")
    }
}

// -------------------------------------------------------------- view models

pub struct ReviewCard {
    pub id: String,
    pub reason: String,
    pub created: String,
    pub suggested: String,
    pub tracks: Vec<TrackCard>,
}

pub struct TrackCard {
    pub id: String,
    pub artist: String,
    pub album: String,
    pub title: String,
    pub genre: String,
    pub year: String,
    pub mbids: String,
    pub state: String,
    pub donors: Vec<String>,
    pub has_sources: bool,
    pub sources: Vec<SourceCard>,
}

pub struct SourceCard {
    pub id: String,
    pub location: String,
    pub format: String,
    pub encoding: String,
    pub bitrate: String,
    pub duration: String,
    pub size: String,
    pub added: String,
    pub unavailable: bool,
    pub preferred: bool,
}

fn or_dash(v: &Option<String>) -> String {
    v.as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "—".to_string())
}

fn fmt_ms(ms: i64) -> String {
    let total_s = (ms / 1000).max(0);
    format!("{}:{:02}", total_s / 60, total_s % 60)
}

fn fmt_size(bytes: i64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{} KB", bytes / 1_000)
    } else {
        format!("{bytes} B")
    }
}

fn fmt_date(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "—".to_string())
}

fn fmt_datetime(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".to_string())
}

fn fmt_mbids(
    recording: &Option<String>,
    artist: &Option<String>,
    release: &Option<String>,
    release_group: &Option<String>,
) -> String {
    let mut parts = Vec::new();
    if let Some(v) = recording {
        parts.push(format!("rec={v}"));
    }
    if let Some(v) = artist {
        parts.push(format!("artist={v}"));
    }
    if let Some(v) = release {
        parts.push(format!("release={v}"));
    }
    if let Some(v) = release_group {
        parts.push(format!("release-group={v}"));
    }
    if parts.is_empty() {
        "—".to_string()
    } else {
        parts.join(" ")
    }
}

pub fn build_cards(data: &[ReviewData]) -> Vec<ReviewCard> {
    data.iter()
        .map(|rev| {
            let all_ids: Vec<String> = rev.tracks.iter().map(|t| t.meta.id.clone()).collect();
            let tracks: Vec<TrackCard> = rev
                .tracks
                .iter()
                .map(|t| {
                    let donors: Vec<String> = all_ids
                        .iter()
                        .filter(|id| **id != t.meta.id)
                        .cloned()
                        .collect();
                    let preferred =
                        dedupe::preferred_source(t.sources.iter()).map(|s| s.source_id.clone());
                    let sources: Vec<SourceCard> = t
                        .sources
                        .iter()
                        .map(|s| SourceCard {
                            id: s.source_id.clone(),
                            location: format!("{}/{}", s.root_path, s.rel_path),
                            format: or_dash(&s.format),
                            encoding: "—".to_string(),
                            bitrate: s
                                .bitrate
                                .map(|b| format!("{} kbps", b / 1000))
                                .unwrap_or_else(|| "—".to_string()),
                            duration: fmt_ms(s.duration_ms),
                            size: fmt_size(s.size_bytes),
                            added: fmt_date(s.added_at),
                            unavailable: s.unavailable,
                            preferred: preferred.as_deref() == Some(s.source_id.as_str()),
                        })
                        .collect();
                    let has_sources = !sources.is_empty();
                    TrackCard {
                        id: t.meta.id.clone(),
                        artist: or_dash(&t.meta.artist),
                        album: or_dash(&t.meta.album),
                        title: or_dash(&t.meta.title),
                        genre: or_dash(&t.meta.genre),
                        year: t
                            .meta
                            .year
                            .map(|y| y.to_string())
                            .unwrap_or_else(|| "—".to_string()),
                        mbids: fmt_mbids(
                            &t.meta.recording_mbid,
                            &t.meta.artist_mbid,
                            &t.meta.release_mbid,
                            &t.meta.release_group_mbid,
                        ),
                        state: t.meta.dedupe_state.clone(),
                        donors,
                        has_sources,
                        sources,
                    }
                })
                .collect();
            ReviewCard {
                id: rev.id.clone(),
                reason: rev.reason.replace('_', " "),
                created: fmt_datetime(rev.created_at),
                suggested: suggested_groups(&rev.tracks),
                tracks,
            }
        })
        .collect()
}

// ---------------------------------------------------------------- templates

#[derive(Template)]
#[template(path = "admin_review.html")]
struct AdminReviewPage {
    list_fragment: String,
}

#[derive(Template)]
#[template(path = "admin_review_list.html")]
struct AdminReviewList {
    reviews: Vec<ReviewCard>,
    message: String,
    has_message: bool,
}

struct AdminTrackRow {
    id: String,
    artist: String,
    album: String,
    title: String,
    genre: String,
    year: String,
    sources: String,
    state: String,
    mbids: String,
}

#[derive(Template)]
#[template(path = "admin_catalog.html")]
struct AdminCatalogPage {
    tracks: Vec<AdminTrackRow>,
    query: String,
    page_label: String,
    has_prev: bool,
    has_next: bool,
    prev_offset: i64,
    next_offset: i64,
    query_suffix: String,
}

#[derive(Template)]
#[template(path = "admin_catalog_track.html")]
struct AdminCatalogTrackPage {
    track_id: String,
    title_display: String,
    artist: String,
    album: String,
    title: String,
    genre: String,
    year: String,
    state: String,
    mbids: String,
    has_merged_into: bool,
    merged_into: String,
    sources: Vec<SourceCard>,
}

fn render_list(cards: Vec<ReviewCard>, message: String) -> String {
    let has_message = !message.is_empty();
    AdminReviewList {
        reviews: cards,
        message,
        has_message,
    }
    .render()
    .unwrap_or_else(|err| {
        tracing::error!(%err, "review list render failed");
        "<p>render error</p>".to_string()
    })
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ----------------------------------------------------------------- responses

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(CACHE_CONTROL, "no-store".parse().unwrap());
    res
}

fn internal_error() -> Response {
    no_store((StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response())
}

/// Dual-mode action response: htmx swaps only 2xx bodies, so HTML-mode errors
/// come back as 200 fragments carrying the message; plain clients get JSON
/// with proper status codes.
async fn action_response(
    state: &crate::AppState,
    htmx: bool,
    outcome: Result<(String, serde_json::Value), AdminError>,
) -> Response {
    // Reload the review list so the fragment reflects the post-action state.
    let cards = load_reviews(&state.pool, &state.local_roots)
        .await
        .map(|data| build_cards(&data))
        .unwrap_or_default();
    match outcome {
        Ok((message, json_body)) => {
            if htmx {
                no_store(Html(render_list(cards, message)).into_response())
            } else {
                no_store(Json(json_body).into_response())
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "admin action failed");
            if htmx {
                no_store(
                    Html(render_list(cards, format!("error: {err}"))).into_response(),
                )
            } else {
                no_store(
                    (
                        err.status(),
                        Json(serde_json::json!({ "error": err.to_string() })),
                    )
                        .into_response(),
                )
            }
        }
    }
}

fn parse_action_body<T: serde::de::DeserializeOwned>(
    headers: &HeaderMap,
    body: &str,
) -> Result<T, AdminError> {
    let ctype = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if ctype.contains("application/x-www-form-urlencoded") {
        // htmx forms send repeated keys for multi-value fields; normalize to
        // a JSON object (repeated key → array) so one struct serves both the
        // HTML form and the JSON API.
        let value = form_body_to_json(body)?;
        serde_json::from_value(value)
            .map_err(|e| AdminError::BadRequest(format!("form body: {e}")))
    } else {
        serde_json::from_str(body)
            .map_err(|e| AdminError::BadRequest(format!("json body: {e}")))
    }
}

/// Parse an `application/x-www-form-urlencoded` body into (key, value) pairs
/// (`+` decodes to space, percent-decoding applied).
fn parse_form_pairs(body: &str) -> Result<Vec<(String, String)>, AdminError> {
    let mut out = Vec::new();
    for pair in body.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').ok_or_else(|| {
            AdminError::BadRequest(format!("malformed form pair: {pair}"))
        })?;
        let decode = |s: &str| {
            percent_encoding::percent_decode_str(&s.replace('+', " "))
                .decode_utf8()
                .map(|c| c.into_owned())
                .map_err(|e| AdminError::BadRequest(format!("form encoding: {e}")))
        };
        out.push((decode(k)?, decode(v)?));
    }
    Ok(out)
}

/// Form body → JSON object; repeated keys become JSON arrays.
fn form_body_to_json(body: &str) -> Result<serde_json::Value, AdminError> {
    let mut map = serde_json::Map::new();
    for (k, v) in parse_form_pairs(body)? {
        match map.remove(&k) {
            None => {
                map.insert(k, serde_json::json!(v));
            }
            Some(serde_json::Value::String(prev)) => {
                map.insert(k, serde_json::json!([prev, v]));
            }
            Some(serde_json::Value::Array(mut prev)) => {
                prev.push(serde_json::json!(v));
                map.insert(k, serde_json::Value::Array(prev));
            }
            Some(other) => {
                map.insert(k, serde_json::json!([other, v]));
            }
        }
    }
    Ok(serde_json::Value::Object(map))
}

/// Multi-value field accepting a single string or a sequence of strings
/// (htmx form fields vs JSON arrays).
struct OneOrMany;

impl<'de> serde::de::Visitor<'de> for OneOrMany {
    type Value = Vec<String>;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a string or a list of strings")
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(vec![v.to_string()])
    }
    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
        Ok(vec![v])
    }
    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        let mut out = Vec::new();
        while let Some(item) = seq.next_element::<String>()? {
            out.push(item);
        }
        Ok(out)
    }
}

fn one_or_many<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserializer.deserialize_any(OneOrMany)
}

// ----------------------------------------------------------------- handlers

/// `GET /admin` — dedupe ambiguity review page (admin session required).
pub async fn review_page(State(state): State<crate::AppState>, _admin: AdminUser) -> Response {
    match load_reviews(&state.pool, &state.local_roots).await {
        Ok(data) => {
            let fragment = render_list(build_cards(&data), String::new());
            let page = AdminReviewPage {
                list_fragment: fragment,
            };
            match page.render() {
                Ok(html) => no_store(Html(html).into_response()),
                Err(err) => {
                    tracing::error!(%err, "admin review page render failed");
                    internal_error()
                }
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "review load failed");
            internal_error()
        }
    }
}

/// `GET /api/admin/dedupe/review` — JSON review list (Decision 14 surface).
pub async fn review_json(State(state): State<crate::AppState>, _admin: AdminUser) -> Response {
    match load_reviews(&state.pool, &state.local_roots).await {
        Ok(data) => {
            let reviews: Vec<serde_json::Value> = data
                .iter()
                .map(|rev| {
                    let tracks: Vec<serde_json::Value> = rev
                        .tracks
                        .iter()
                        .map(|t| {
                            serde_json::json!({
                                "trackId": t.meta.id,
                                "artist": t.meta.artist,
                                "album": t.meta.album,
                                "title": t.meta.title,
                                "genre": t.meta.genre,
                                "year": t.meta.year,
                                "recordingMbid": t.meta.recording_mbid,
                                "artistMbid": t.meta.artist_mbid,
                                "releaseMbid": t.meta.release_mbid,
                                "releaseGroupMbid": t.meta.release_group_mbid,
                                "dedupeState": t.meta.dedupe_state,
                                "sources": t.sources.iter().map(|s| serde_json::json!({
                                    "sourceId": s.source_id,
                                    "rootPath": s.root_path,
                                    "relPath": s.rel_path,
                                    "format": s.format,
                                    "bitrate": s.bitrate,
                                    "sizeBytes": s.size_bytes,
                                    "durationMs": s.duration_ms,
                                    "addedAt": s.added_at,
                                    "local": s.local,
                                    "unavailable": s.unavailable,
                                })).collect::<Vec<_>>(),
                            })
                        })
                        .collect();
                    serde_json::json!({
                        "reviewId": rev.id,
                        "reason": rev.reason,
                        "createdAt": rev.created_at,
                        "suggestedGroups": suggested_groups(&rev.tracks),
                        "tracks": tracks,
                    })
                })
                .collect();
            no_store(Json(serde_json::json!({ "reviews": reviews })).into_response())
        }
        Err(err) => {
            tracing::error!(error = %err, "review load failed");
            internal_error()
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeForm {
    target_track_id: String,
    #[serde(default, alias = "donorTrackIds", deserialize_with = "one_or_many")]
    donor_track_id: Vec<String>,
}

/// `POST /api/admin/dedupe/merge` — merge donor tracks into the target.
pub async fn merge_handler(
    State(state): State<crate::AppState>,
    _admin: AdminUser,
    headers: HeaderMap,
    body: String,
) -> Response {
    let htmx = headers.contains_key("hx-request");
    let form: MergeForm = match parse_action_body(&headers, &body) {
        Ok(f) => f,
        Err(err) => {
            return action_response(&state, htmx, Err(err)).await;
        }
    };
    let target = form.target_track_id.clone();
    let outcome = merge_tracks(&state.pool, &target, &form.donor_track_id).await;
    let result = outcome.map(|o| {
        (
            format!(
                "merged {} track(s) into {target}: {} feedback, {} selection, {} history, \
                 {} queue events remapped; {} sources attached",
                o.tombstoned,
                o.feedback_events,
                o.selection_events,
                o.play_history,
                o.queue_items,
                o.moved_sources
            ),
            serde_json::json!({
                "ok": true,
                "targetTrackId": target,
                "tombstoned": o.tombstoned,
                "remapped": {
                    "feedbackEvents": o.feedback_events,
                    "selectionEvents": o.selection_events,
                    "playHistory": o.play_history,
                    "queueItems": o.queue_items,
                },
                "movedSources": o.moved_sources,
            }),
        )
    });
    action_response(&state, htmx, result).await
}

/// `POST /api/admin/dedupe/split` — move chosen sources into a new track.
pub async fn split_handler(
    State(state): State<crate::AppState>,
    _admin: AdminUser,
    headers: HeaderMap,
    body: String,
) -> Response {
    let htmx = headers.contains_key("hx-request");
    let form: SplitRequest = match parse_action_body(&headers, &body) {
        Ok(f) => f,
        Err(err) => {
            return action_response(&state, htmx, Err(err)).await;
        }
    };
    let track_id = form.track_id.clone();
    let outcome = split_track(&state.pool, &form).await;
    let result = outcome.map(|o| {
        (
            format!(
                "split {} source(s) into new track {} ({} source(s) left on the original; \
                 references unchanged)",
                o.moved_sources, o.new_track_id, o.original_sources_left
            ),
            serde_json::json!({
                "ok": true,
                "newTrackId": o.new_track_id,
                "movedSources": o.moved_sources,
                "originalSourcesLeft": o.original_sources_left,
                "trackId": track_id,
            }),
        )
    });
    action_response(&state, htmx, result).await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OverrideForm {
    track_id: String,
    state: String,
}

/// `POST /api/admin/dedupe/override` — set dedupe state (never-auto-group).
pub async fn override_handler(
    State(state): State<crate::AppState>,
    _admin: AdminUser,
    headers: HeaderMap,
    body: String,
) -> Response {
    let htmx = headers.contains_key("hx-request");
    let form: OverrideForm = match parse_action_body(&headers, &body) {
        Ok(f) => f,
        Err(err) => {
            return action_response(&state, htmx, Err(err)).await;
        }
    };
    let track_id = form.track_id.clone();
    let state_value = form.state.clone();
    let outcome = set_override(&state.pool, &track_id, &state_value).await;
    let result = outcome.map(|_| {
        (
            format!("track {track_id} marked \"{state_value}\""),
            serde_json::json!({
                "ok": true,
                "trackId": track_id,
                "state": state_value,
            }),
        )
    });
    action_response(&state, htmx, result).await
}

// ------------------------------------------------------------- catalog view

#[derive(Debug, Deserialize)]
pub struct CatalogPageQuery {
    pub q: Option<String>,
    pub offset: Option<i64>,
}

const CATALOG_PAGE_SIZE: i64 = 100;

/// `GET /admin/catalog` — catalog browse (admin view).
pub async fn catalog_page(
    State(state): State<crate::AppState>,
    _admin: AdminUser,
    Query(q): Query<CatalogPageQuery>,
) -> Response {
    let limit = CATALOG_PAGE_SIZE;
    let offset = q.offset.unwrap_or(0).max(0);
    match catalog::list_tracks(&state.pool, limit, offset, q.q.as_deref()).await {
        Ok((tracks, total)) => {
            let rows: Vec<AdminTrackRow> = tracks
                .iter()
                .map(|t| AdminTrackRow {
                    id: t.track_id.clone(),
                    artist: or_dash(&t.artist),
                    album: or_dash(&t.album),
                    title: or_dash(&t.title),
                    genre: or_dash(&t.genre),
                    year: t
                        .year
                        .map(|y| y.to_string())
                        .unwrap_or_else(|| "—".to_string()),
                    sources: format!("{} ({} available)", t.source_count, t.available_sources),
                    state: t.dedupe_state.clone(),
                    mbids: fmt_mbids(
                        &t.recording_mbid,
                        &t.artist_mbid,
                        &t.release_mbid,
                        &t.release_group_mbid,
                    ),
                })
                .collect();
            let query = q.q.clone().unwrap_or_default();
            let end = (offset + limit).min(total);
            let page_label = if total == 0 {
                "no tracks".to_string()
            } else {
                format!("showing {}–{} of {total}", offset + 1, end)
            };
            let query_suffix = if query.trim().is_empty() {
                String::new()
            } else {
                format!("&q={}", url_encode(query.trim()))
            };
            let page = AdminCatalogPage {
                tracks: rows,
                query,
                page_label,
                has_prev: offset > 0,
                has_next: offset + limit < total,
                prev_offset: (offset - limit).max(0),
                next_offset: offset + limit,
                query_suffix,
            };
            match page.render() {
                Ok(html) => no_store(Html(html).into_response()),
                Err(err) => {
                    tracing::error!(%err, "catalog page render failed");
                    internal_error()
                }
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "catalog list failed");
            internal_error()
        }
    }
}

/// `GET /admin/catalog/{id}` — track detail with sources (admin view).
pub async fn catalog_track_page(
    State(state): State<crate::AppState>,
    _admin: AdminUser,
    Path(track_id): Path<String>,
) -> Response {
    match catalog::get_track(&state.pool, &track_id).await {
        Ok(Some(detail)) => {
            let s = &detail.summary;
            let sources: Vec<SourceCard> = detail
                .sources
                .iter()
                .map(|sv: &SourceView| SourceCard {
                    id: sv.source_id.clone(),
                    location: format!("{}/{}", sv.root_path, sv.rel_path),
                    format: or_dash(&sv.format),
                    encoding: or_dash(&sv.encoding),
                    bitrate: sv
                        .bitrate
                        .map(|b| format!("{} kbps", b / 1000))
                        .unwrap_or_else(|| "—".to_string()),
                    duration: fmt_ms(sv.duration_ms),
                    size: fmt_size(sv.size_bytes),
                    added: fmt_date(sv.added_at),
                    unavailable: sv.unavailable,
                    preferred: false,
                })
                .collect();
            let title_display = format!(
                "{} — {}",
                or_dash(&s.artist),
                or_dash(&s.title)
            );
            let page = AdminCatalogTrackPage {
                track_id: s.track_id.clone(),
                title_display,
                artist: or_dash(&s.artist),
                album: or_dash(&s.album),
                title: or_dash(&s.title),
                genre: or_dash(&s.genre),
                year: s
                    .year
                    .map(|y| y.to_string())
                    .unwrap_or_else(|| "—".to_string()),
                state: s.dedupe_state.clone(),
                mbids: fmt_mbids(
                    &s.recording_mbid,
                    &s.artist_mbid,
                    &s.release_mbid,
                    &s.release_group_mbid,
                ),
                has_merged_into: detail.merged_into.is_some(),
                merged_into: detail.merged_into.unwrap_or_default(),
                sources,
            };
            match page.render() {
                Ok(html) => no_store(Html(html).into_response()),
                Err(err) => {
                    tracing::error!(%err, "track page render failed");
                    internal_error()
                }
            }
        }
        Ok(None) => no_store(
            (StatusCode::NOT_FOUND, "unknown track").into_response(),
        ),
        Err(err) => {
            tracing::error!(error = %err, "track read failed");
            internal_error()
        }
    }
}

// ------------------------------------------------- incomplete metadata review

#[derive(Template)]
#[template(path = "admin_metadata.html")]
struct AdminMetadataPage {
    rows: Vec<AdminMetadataRow>,
    page_label: String,
    has_prev: bool,
    has_next: bool,
    prev_offset: i64,
    next_offset: i64,
}

struct AdminMetadataRow {
    id: String,
    artist: String,
    album: String,
    title: String,
    missing: String,
    source: String,
    duration: String,
    // Raw values for the edit-form inputs — the "—" display strings
    // would otherwise be stored verbatim on submit.
    artist_raw: String,
    album_raw: String,
    title_raw: String,
    genre_raw: String,
    year_raw: String,
}

const METADATA_PAGE_SIZE: i64 = 100;

fn field_blank(v: &Option<String>) -> bool {
    !v.as_deref().is_some_and(|s| !s.trim().is_empty())
}

#[derive(Debug, Deserialize)]
pub struct MetadataPageQuery {
    pub offset: Option<i64>,
}

/// `GET /admin/metadata` — "bad metadata" review: tracks still missing
/// artist/album/title after path & filename derivation. Each row is
/// previewable in place and editable (change: metadata-completion,
/// design Decision 7).
pub async fn metadata_page(
    State(state): State<crate::AppState>,
    _admin: AdminUser,
    Query(q): Query<MetadataPageQuery>,
) -> Response {
    let limit = METADATA_PAGE_SIZE;
    let offset = q.offset.unwrap_or(0).max(0);
    match catalog::list_incomplete_metadata(&state.pool, limit, offset).await {
        Ok((tracks, total)) => {
            let raw = |v: &Option<String>| {
                v.as_deref().map(str::trim).unwrap_or("").to_string()
            };
            let rows: Vec<AdminMetadataRow> = tracks
                .iter()
                .map(|t| {
                    let mut missing: Vec<&str> = Vec::new();
                    if field_blank(&t.artist) {
                        missing.push("artist");
                    }
                    if field_blank(&t.album) {
                        missing.push("album");
                    }
                    if field_blank(&t.title) {
                        missing.push("title");
                    }
                    AdminMetadataRow {
                        id: t.track_id.clone(),
                        artist: or_dash(&t.artist),
                        album: or_dash(&t.album),
                        title: or_dash(&t.title),
                        missing: missing.join(", "),
                        source: t
                            .source_path
                            .clone()
                            .unwrap_or_else(|| "—".to_string()),
                        duration: t
                            .duration_ms
                            .map(fmt_ms)
                            .unwrap_or_else(|| "—".to_string()),
                        artist_raw: raw(&t.artist),
                        album_raw: raw(&t.album),
                        title_raw: raw(&t.title),
                        genre_raw: raw(&t.genre),
                        year_raw: t.year.map(|y| y.to_string()).unwrap_or_default(),
                    }
                })
                .collect();
            let end = (offset + limit).min(total);
            let page_label = if total == 0 {
                "no tracks".to_string()
            } else {
                format!("showing {}–{} of {total}", offset + 1, end)
            };
            let page = AdminMetadataPage {
                rows,
                page_label,
                has_prev: offset > 0,
                has_next: offset + limit < total,
                prev_offset: offset.saturating_sub(limit),
                next_offset: offset + limit,
            };
            match page.render() {
                Ok(html) => no_store(Html(html).into_response()),
                Err(err) => {
                    tracing::error!(%err, "metadata page render failed");
                    internal_error()
                }
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "incomplete metadata list failed");
            internal_error()
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct MetadataEditBody {
    pub artist: Option<String>,
    pub album: Option<String>,
    pub title: Option<String>,
    pub genre: Option<String>,
    pub year: Option<i64>,
}

/// Repo-level metadata edit (testable without axum): provided fields
/// overwrite (trimmed), omitted/null fields stay untouched. Empty or
/// whitespace-only values are rejected — edits set values, they never
/// clear (design Decision 5: a cleared field would be re-derived on the
/// next rescan, silently undoing the admin).
pub async fn apply_metadata_edit(
    pool: &SqlitePool,
    track_id: &str,
    body: &MetadataEditBody,
) -> Result<(), AdminError> {
    for (name, value) in [
        ("artist", body.artist.as_deref()),
        ("album", body.album.as_deref()),
        ("title", body.title.as_deref()),
        ("genre", body.genre.as_deref()),
    ] {
        if let Some(v) = value {
            if v.trim().is_empty() {
                return Err(AdminError::BadRequest(format!(
                    "{name} cannot be empty — edits set values, clearing is not supported"
                )));
            }
        }
    }
    let res = sqlx::query(
        "UPDATE logical_tracks SET \
           artist = COALESCE(?, artist), \
           album = COALESCE(?, album), \
           title = COALESCE(?, title), \
           genre = COALESCE(?, genre), \
           year = COALESCE(?, year), \
           updated_at = ? \
         WHERE id = ? AND merged_into_id IS NULL",
    )
    .bind(body.artist.as_deref().map(str::trim))
    .bind(body.album.as_deref().map(str::trim))
    .bind(body.title.as_deref().map(str::trim))
    .bind(body.genre.as_deref().map(str::trim))
    .bind(body.year)
    .bind(now_ms())
    .bind(track_id)
    .execute(pool)
    .await?;
    if res.rows_affected() == 0 {
        // Mirror set_override: distinguish unknown from tombstoned.
        return Err(match load_track(pool, track_id).await? {
            None => AdminError::NotFound(format!("unknown track {track_id}")),
            Some(_) => AdminError::Conflict(format!("track {track_id} is merged away")),
        });
    }
    Ok(())
}

/// `POST /api/admin/metadata/{trackId}` — JSON edit of one track's
/// display fields (admin only). 400 empty value, 404 unknown track,
/// 409 tombstoned track.
pub async fn metadata_edit_handler(
    State(state): State<crate::AppState>,
    _admin: AdminUser,
    Path(track_id): Path<String>,
    Json(body): Json<MetadataEditBody>,
) -> Response {
    match apply_metadata_edit(&state.pool, &track_id, &body).await {
        Ok(()) => no_store(
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "trackId": track_id })),
            )
                .into_response(),
        ),
        Err(err) => no_store((err.status(), err.to_string()).into_response()),
    }
}

// ---------------------------------------------------------------------------
// Enrollment tokens in the admin web view (enrollment-qr design D7): the
// issuance endpoint sits behind the same AdminUser extractor as the rest
// of the admin surface (three-factor session). The QR renders server-side
// as SVG from the qrcode module matrix — no image crate; the browser
// displays it and rasterizes it for the clipboard.
// ---------------------------------------------------------------------------

/// SVG QR code for an enrollment URL (white quiet-zone background, dark
/// modules, crisp edges). None when the URL cannot be encoded.
pub fn qr_svg(url: &str) -> Option<String> {
    let qr = qrcode::QrCode::new(url.as_bytes()).ok()?;
    const QUIET: usize = 4;
    let size = qr.width() + QUIET * 2;
    let mut rects = String::new();
    for y in 0..qr.width() {
        for x in 0..qr.width() {
            if qr[(x, y)] == qrcode::Color::Dark {
                rects.push_str(&format!(
                    "<rect x=\"{}\" y=\"{}\" width=\"1\" height=\"1\"/>",
                    x + QUIET,
                    y + QUIET
                ));
            }
        }
    }
    Some(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {size} {size}\" \
         shape-rendering=\"crispEdges\"><rect width=\"{size}\" height=\"{size}\" \
         fill=\"#ffffff\"/><g fill=\"#000000\">{rects}</g></svg>"
    ))
}

#[derive(Template)]
#[template(path = "admin_enrollment.html")]
struct AdminEnrollmentPage;

/// `GET /admin/enrollment` — enrollment token issuance form (admin web).
pub async fn enrollment_page(_admin: AdminUser) -> Response {
    match AdminEnrollmentPage.render() {
        Ok(html) => no_store(Html(html).into_response()),
        Err(err) => {
            tracing::error!(%err, "admin enrollment page render failed");
            internal_error()
        }
    }
}

#[derive(Deserialize)]
pub struct IssueEnrollmentBody {
    pub login: String,
}

/// `POST /api/admin/enrollment/issue` — issue a single-use enrollment
/// token for `login`; returns it with the enrollment URL and its SVG QR.
pub async fn issue_enrollment_token(
    State(state): State<crate::AppState>,
    _admin: AdminUser,
    Json(body): Json<IssueEnrollmentBody>,
) -> Response {
    let login = body.login.trim();
    let user: Option<(String,)> =
        match sqlx::query_as("SELECT id FROM users WHERE login = ?")
            .bind(login)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(row) => row,
            Err(err) => {
                tracing::error!(%err, "enrollment issuance lookup failed");
                return internal_error();
            }
        };
    let Some((user_id,)) = user else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("unknown login {login}") })),
        )
            .into_response();
    };
    match crate::auth::issue_enrollment_token(&state.pool, &user_id).await {
        Ok((token, _)) => {
            let url = crate::enrollment_url(&state.config, &token);
            match qr_svg(&url) {
                Some(svg) => (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "login": login,
                        "url": url,
                        "svg": svg,
                    })),
                )
                    .into_response(),
                None => {
                    tracing::error!(url = %url, "enrollment QR rendering failed");
                    internal_error()
                }
            }
        }
        Err(err) => {
            tracing::error!(%err, "enrollment token issuance failed");
            internal_error()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    async fn test_pool() -> SqlitePool {
        let dir = std::env::temp_dir().join(format!("locast-admin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::db::connect(dir.join("a.db").to_str().unwrap())
            .await
            .unwrap()
    }

    async fn add_track(pool: &SqlitePool, id: &str, artist: &str, album: &str, title: &str) {
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, genre, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'Genre', 0, 0)",
        )
        .bind(id)
        .bind(artist)
        .bind(album)
        .bind(title)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn add_source(pool: &SqlitePool, id: &str, track_id: &str, rel_path: &str) {
        sqlx::query(
            "INSERT INTO file_sources (id, track_id, root_path, rel_path, size_bytes, mtime, \
             duration_ms, added_at) \
             VALUES (?, ?, '/root', ?, 1000, 0, 60000, 0)",
        )
        .bind(id)
        .bind(track_id)
        .bind(rel_path)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_references(pool: &SqlitePool, user: &str, track_id: &str) {
        sqlx::query(
            "INSERT INTO feedback_events (id, user_id, track_id, type, client_ts, received_ts) \
             VALUES (?, ?, ?, 'like', 1, 1)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(user)
        .bind(track_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO feedback_events (id, user_id, track_id, type, source, client_ts, received_ts) \
             VALUES (?, ?, ?, 'like', 'import', 1, 1)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(user)
        .bind(track_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO selection_events (user_id, track_id, picked_at) VALUES (?, ?, 1)")
            .bind(user)
            .bind(track_id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO play_history (id, user_id, track_id, kind, event_ts) \
             VALUES (?, ?, ?, 'completed', 1)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(user)
        .bind(track_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO queue_items (id, user_id, track_id, position, created_at) \
             VALUES (?, ?, ?, 1, 0)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(user)
        .bind(track_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn count_refs(pool: &SqlitePool, track_id: &str) -> i64 {
        let mut total = 0i64;
        for table in ["feedback_events", "selection_events", "play_history", "queue_items"] {
            // Literal SQL per table (fixed whitelist — sqlx 0.9 requires
            // &'static str or an audited AssertSqlSafe for dynamic strings).
            let sql: &'static str = match table {
                "feedback_events" => "SELECT COUNT(*) FROM feedback_events WHERE track_id = ?",
                "selection_events" => "SELECT COUNT(*) FROM selection_events WHERE track_id = ?",
                "play_history" => "SELECT COUNT(*) FROM play_history WHERE track_id = ?",
                "queue_items" => "SELECT COUNT(*) FROM queue_items WHERE track_id = ?",
                _ => unreachable!("fixed whitelist"),
            };
            let row: (i64,) = sqlx::query_as(sql)
                .bind(track_id)
                .fetch_one(pool)
                .await
                .unwrap();
            total += row.0;
        }
        total
    }

    /// Enroll all three admin factors (password + TOTP + passkey) so the
    /// AdminUser gate admits the account (Decision 8).
    async fn enroll_admin_factors(pool: &SqlitePool, user_id: &str) {
        sqlx::query(
            "INSERT INTO user_passwords (user_id, password_hash, updated_at) VALUES (?, 'h', 0)",
        )
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO user_totp (user_id, secret, updated_at) VALUES (?, 'SECRET', 0)")
            .bind(user_id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO webauthn_credentials (id, user_id, credential_id, public_key, created_at) \
             VALUES (?, ?, ?, ?, 0)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(user_id)
        .bind(vec![1u8])
        .bind(vec![2u8])
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn merge_remaps_references_attaches_sources_tombstones_and_never_dangles() {
        let pool = test_pool().await;
        let user = crate::auth::create_user(&pool, "u1", "user").await.unwrap();
        add_track(&pool, "target", "Artist", "Album", "Song").await;
        add_track(&pool, "donor", "Artist", "Album", "Song").await;
        add_source(&pool, "s-target", "target", "a.flac").await;
        add_source(&pool, "s-donor", "donor", "b.flac").await;
        seed_references(&pool, &user, "donor").await;
        // Open review containing both tracks.
        sqlx::query(
            "INSERT INTO dedupe_review (id, created_at, reason, track_ids) \
             VALUES ('r1', 0, 'duration_conflict', '[\"target\",\"donor\"]')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let outcome = merge_tracks(&pool, "target", &["donor".to_string()])
            .await
            .unwrap();
        assert_eq!(outcome.tombstoned, 1);
        assert_eq!(outcome.moved_sources, 1);
        assert_eq!(outcome.feedback_events, 2, "client + imported feedback remapped");
        assert_eq!(outcome.selection_events, 1);
        assert_eq!(outcome.play_history, 1);
        assert_eq!(outcome.queue_items, 1);

        // Tombstoned ID never dangles: no references remain to the donor.
        assert_eq!(count_refs(&pool, "donor").await, 0);
        // Donor's sources attached to the target.
        let sources: Vec<(String,)> =
            sqlx::query_as("SELECT id FROM file_sources WHERE track_id = 'target' ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(sources.len(), 2);
        // Old ID reserved as merged-into.
        let merged: (Option<String>,) =
            sqlx::query_as("SELECT merged_into_id FROM logical_tracks WHERE id = 'donor'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(merged.0.as_deref(), Some("target"));
        // Review resolved.
        let status: (String,) =
            sqlx::query_as("SELECT status FROM dedupe_review WHERE id = 'r1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status.0, "resolved");
    }

    #[tokio::test]
    async fn merge_rejects_invalid_targets_and_donors() {
        let pool = test_pool().await;
        add_track(&pool, "a", "X", "Y", "Z").await;
        add_track(&pool, "b", "X", "Y", "Z").await;
        // Unknown track.
        assert!(matches!(
            merge_tracks(&pool, "missing", &["a".into()]).await,
            Err(AdminError::NotFound(_))
        ));
        // Donor == target.
        assert!(matches!(
            merge_tracks(&pool, "a", &["a".into()]).await,
            Err(AdminError::BadRequest(_))
        ));
        // Tombstoned target.
        merge_tracks(&pool, "b", &["a".into()]).await.unwrap();
        assert!(matches!(
            merge_tracks(&pool, "b", &["a".into()]).await,
            Err(AdminError::Conflict(_))
        ));
        // Tombstoned donor.
        add_track(&pool, "c", "X", "Y", "Z").await;
        assert!(matches!(
            merge_tracks(&pool, "c", &["a".into()]).await,
            Err(AdminError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn split_moves_sources_and_keeps_references_with_original() {
        let pool = test_pool().await;
        let user = crate::auth::create_user(&pool, "u1", "user").await.unwrap();
        add_track(&pool, "orig", "Artist", "Album", "Song").await;
        add_source(&pool, "s1", "orig", "a.flac").await;
        add_source(&pool, "s2", "orig", "b.flac").await;
        seed_references(&pool, &user, "orig").await;

        let outcome = split_track(
            &pool,
            &SplitRequest {
                track_id: "orig".into(),
                source_ids: vec!["s2".into()],
                artist: None,
                album: None,
                title: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.moved_sources, 1);
        assert_eq!(outcome.original_sources_left, 1);

        // New track exists with copied metadata and manual state.
        let new_meta = load_track(&pool, &outcome.new_track_id).await.unwrap().unwrap();
        assert_eq!(new_meta.dedupe_state, "manual");
        assert_eq!(new_meta.artist.as_deref(), Some("Artist"));
        // s2 moved, s1 stayed.
        let owner: (String,) =
            sqlx::query_as("SELECT track_id FROM file_sources WHERE id = 's2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(owner.0, outcome.new_track_id);
        let owner: (String,) =
            sqlx::query_as("SELECT track_id FROM file_sources WHERE id = 's1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(owner.0, "orig");
        // References stay with the original.
        assert_eq!(count_refs(&pool, "orig").await, 5);
        // Original marked manual so the dedupe pass will not re-merge.
        let orig_meta = load_track(&pool, "orig").await.unwrap().unwrap();
        assert_eq!(orig_meta.dedupe_state, "manual");
    }

    #[tokio::test]
    async fn override_survives_split_and_validates_state() {
        let pool = test_pool().await;
        add_track(&pool, "t", "A", "B", "C").await;
        add_source(&pool, "s1", "t", "a.flac").await;
        add_source(&pool, "s2", "t", "b.flac").await;

        // Invalid state rejected.
        assert!(matches!(
            set_override(&pool, "t", "bogus").await,
            Err(AdminError::BadRequest(_))
        ));
        set_override(&pool, "t", "never_auto_group").await.unwrap();
        // Override survives a later split (Decision 3).
        split_track(
            &pool,
            &SplitRequest {
                track_id: "t".into(),
                source_ids: vec!["s2".into()],
                artist: None,
                album: None,
                title: None,
            },
        )
        .await
        .unwrap();
        let meta = load_track(&pool, "t").await.unwrap().unwrap();
        assert_eq!(meta.dedupe_state, "never_auto_group");
        // Tombstoned track cannot be overridden.
        add_track(&pool, "d", "A", "B", "C").await;
        merge_tracks(&pool, "t", &["d".into()]).await.unwrap();
        assert!(matches!(
            set_override(&pool, "d", "auto").await,
            Err(AdminError::Conflict(_))
        ));
    }

    fn make_audio(path: &std::path::Path, title: &str, artist: &str, album: &str, duration_s: u32) {
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-v", "error", "-y", "-f", "lavfi",
                "-i", &format!("sine=frequency=440:duration={duration_s}"),
                "-metadata", &format!("title={title}"),
                "-metadata", &format!("artist={artist}"),
                "-metadata", &format!("album={album}"),
                "-metadata", "genre=Test Genre",
                "-metadata", "date=2020",
                path.to_str().unwrap(),
            ])
            .status()
            .expect("ffmpeg available");
        assert!(status.success());
    }

    #[tokio::test]
    async fn admin_actions_persist_across_rescans() {
        let dir = std::env::temp_dir().join(format!("locast-admin-rescan-{}", Uuid::new_v4()));
        let root = dir.join("r");
        std::fs::create_dir_all(&root).unwrap();
        // Clean cluster: auto-merges on first scan.
        make_audio(&root.join("x.flac"), "Same Song", "Band", "Album", 2);
        make_audio(&root.join("y.flac"), "Same Song", "Band", "Album", 3);
        // Suffix significance: stays separate.
        make_audio(&root.join("live.flac"), "Same Song (Live)", "Band", "Album", 2);
        // Duration conflict pair: review opened, then manually merged.
        make_audio(&root.join("c1.flac"), "Conflict", "Band C", "Al", 2);
        make_audio(&root.join("c2.flac"), "Conflict", "Band C", "Al", 20);

        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let roots = vec![crate::config::RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: crate::config::WatcherMode::Off,
            poll_interval_secs: 300,
        }];
        crate::indexer::scan_all_roots(&pool, &roots, &crate::config::EnrichmentConfig::default(), None).await;

        // Locate the auto-merged cluster track (the only one with 2 sources).
        let merged: (String,) = sqlx::query_as(
            "SELECT t.id FROM logical_tracks t JOIN file_sources s ON s.track_id = t.id \
             WHERE t.merged_into_id IS NULL GROUP BY t.id HAVING COUNT(*) = 2",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let merged_id = merged.0;
        let sources: Vec<(String,)> = sqlx::query_as(
            "SELECT id FROM file_sources WHERE track_id = ? ORDER BY rel_path",
        )
        .bind(&merged_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(sources.len(), 2);

        // 1) Split one source out of the merged track.
        let split = split_track(
            &pool,
            &SplitRequest {
                track_id: merged_id.clone(),
                source_ids: vec![sources[1].0.clone()],
                artist: None,
                album: None,
                title: None,
            },
        )
        .await
        .unwrap();

        // 2) Merge the conflict pair.
        let conflict: Vec<(String,)> = sqlx::query_as(
            "SELECT id FROM logical_tracks WHERE title = 'Conflict' AND merged_into_id IS NULL \
             ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(conflict.len(), 2);
        merge_tracks(&pool, &conflict[0].0, &[conflict[1].0.clone()])
            .await
            .unwrap();

        // 3) Never-auto-group the live variant.
        let live: (String,) = sqlx::query_as(
            "SELECT id FROM logical_tracks WHERE title = 'Same Song (Live)'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        set_override(&pool, &live.0, "never_auto_group").await.unwrap();

        // Rescan everything: no file changed, but the dedupe pass runs again.
        crate::indexer::scan_all_roots(&pool, &roots, &crate::config::EnrichmentConfig::default(), None).await;

        // Split persists: the moved source is still on the new track.
        let owner: (String,) = sqlx::query_as("SELECT track_id FROM file_sources WHERE id = ?")
            .bind(&sources[1].0)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(owner.0, split.new_track_id, "split undone by rescan");
        let owner: (String,) = sqlx::query_as("SELECT track_id FROM file_sources WHERE id = ?")
            .bind(&sources[0].0)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(owner.0, merged_id);

        // Merge persists: donor still tombstoned, target owns both sources.
        let tomb: (Option<String>,) = sqlx::query_as(
            "SELECT merged_into_id FROM logical_tracks WHERE id = ?",
        )
        .bind(&conflict[1].0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(tomb.0.as_deref(), Some(conflict[0].0.as_str()));
        let n: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM file_sources WHERE track_id = ?")
            .bind(&conflict[0].0)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n.0, 2);

        // Override persists.
        let state: (String,) =
            sqlx::query_as("SELECT dedupe_state FROM logical_tracks WHERE id = ?")
                .bind(&live.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state.0, "never_auto_group");

        // No review reopened for the decided pairs.
        let open: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM dedupe_review WHERE status = 'open'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(open.0, 0, "resolved decisions must not reopen");

        std::fs::remove_dir_all(&dir).ok();
    }

    // ------------------------------------------------------------- router

    fn test_state(pool: SqlitePool) -> crate::AppState {
        let cache_dir =
            std::env::temp_dir().join(format!("locast-admin-cache-{}", uuid::Uuid::new_v4()));
        crate::AppState {
            pool,
            roots: vec![],
            config: crate::config::Config::default(),
            local_roots: vec![],
            webauthn: None,
            auth_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            import_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_cache: std::sync::Arc::new(
                crate::stream::StreamCache::new(&cache_dir, 64 * 1024 * 1024, 2, "opus", "ogg", 600)
                    .unwrap(),
            ),
        }
    }

    fn request_with_cookie(
        uri: &str,
        method: &str,
        cookie: Option<String>,
        body: Option<String>,
    ) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(cookie) = cookie {
            builder =
                builder.header("cookie", format!("{}={}", crate::session::COOKIE_NAME, cookie));
        }
        match body {
            Some(body) => builder
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        }
    }

    async fn status_of(app: axum::Router, req: Request<Body>) -> axum::http::StatusCode {
        app.oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn auth_gates_admin_and_catalog_endpoints() {
        let pool = test_pool().await;
        let admin = crate::auth::create_user(&pool, "root", "admin").await.unwrap();
        let user = crate::auth::create_user(&pool, "lee", "user").await.unwrap();
        let admin_session = crate::session::create_session(&pool, &admin, 30, 5).await.unwrap();
        let user_session = crate::session::create_session(&pool, &user, 30, 5).await.unwrap();
        let state = test_state(pool.clone());
        let app = crate::router(state);

        // Unauthenticated → 401 on auth-protected surfaces.
        for uri in ["/api/catalog/tracks", "/admin", "/api/admin/dedupe/review"] {
            assert_eq!(
                status_of(app.clone(), request_with_cookie(uri, "GET", None, None)).await,
                axum::http::StatusCode::UNAUTHORIZED,
                "{uri} must require auth"
            );
        }
        // Admin without all three factors enrolled → 403 (Decision 8).
        assert_eq!(
            status_of(
                app.clone(),
                request_with_cookie("/admin", "GET", Some(admin_session.clone()), None)
            )
            .await,
            axum::http::StatusCode::FORBIDDEN,
            "admin web access requires all three factors"
        );
        // Enroll the remaining admin factors (password + TOTP + passkey).
        enroll_admin_factors(&pool, &admin).await;
        // Regular user: catalog yes, admin no.
        assert_eq!(
            status_of(
                app.clone(),
                request_with_cookie("/api/catalog/tracks", "GET", Some(user_session.clone()), None)
            )
            .await,
            axum::http::StatusCode::OK
        );
        for uri in ["/api/admin/dedupe/review", "/admin", "/admin/catalog", "/admin/metadata"] {
            assert_eq!(
                status_of(
                    app.clone(),
                    request_with_cookie(uri, "GET", Some(user_session.clone()), None)
                )
                .await,
                axum::http::StatusCode::FORBIDDEN,
                "{uri} must require admin"
            );
        }
        // Admin with all three factors: all yes.
        for uri in ["/api/admin/dedupe/review", "/admin", "/admin/catalog", "/admin/metadata"] {
            assert_eq!(
                status_of(
                    app.clone(),
                    request_with_cookie(uri, "GET", Some(admin_session.clone()), None)
                )
                .await,
                axum::http::StatusCode::OK,
                "{uri} must be reachable for admin"
            );
        }
        // Disabling revokes sessions immediately (Decision 8).
        crate::auth::set_disabled(&pool, "root", true).await.unwrap();
        assert_eq!(
            status_of(
                app.clone(),
                request_with_cookie("/admin", "GET", Some(admin_session.clone()), None)
            )
            .await,
            axum::http::StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn merge_action_endpoint_htmx_and_json_modes() {
        let pool = test_pool().await;
        let admin = crate::auth::create_user(&pool, "root", "admin").await.unwrap();
        enroll_admin_factors(&pool, &admin).await;
        let session = crate::session::create_session(&pool, &admin, 30, 5).await.unwrap();
        add_track(&pool, "t1", "A", "B", "C").await;
        add_track(&pool, "d1", "A", "B", "C").await;
        add_track(&pool, "t2", "A", "B", "C").await;
        add_track(&pool, "d2", "A", "B", "C").await;
        let state = test_state(pool.clone());
        let app = crate::router(state);

        // htmx form POST → 200 fragment mentioning the merge.
        let req = Request::builder()
            .method("POST")
            .uri("/api/admin/dedupe/merge")
            .header("cookie", format!("{}={}", crate::session::COOKIE_NAME, session))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("hx-request", "true")
            .body(Body::from("targetTrackId=t1&donorTrackId=d1"))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        assert_eq!(
            res.headers().get("cache-control").map(|v| v.to_str().unwrap()),
            Some("no-store")
        );
        let body = axum::body::to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("merged"), "fragment should report the merge: {text}");

        // JSON POST with donorTrackIds alias → 200 JSON.
        let req = Request::builder()
            .method("POST")
            .uri("/api/admin/dedupe/merge")
            .header("cookie", format!("{}={}", crate::session::COOKIE_NAME, session))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"targetTrackId":"t2","donorTrackIds":["d2"]}"#))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["ok"], serde_json::json!(true));

        // Stale merge (donor already tombstoned) → 409 JSON.
        let req = Request::builder()
            .method("POST")
            .uri("/api/admin/dedupe/merge")
            .header("cookie", format!("{}={}", crate::session::COOKIE_NAME, session))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"targetTrackId":"t1","donorTrackIds":["d1"]}"#))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::CONFLICT);

        // Malformed body → 400.
        let req = Request::builder()
            .method("POST")
            .uri("/api/admin/dedupe/split")
            .header("cookie", format!("{}={}", crate::session::COOKIE_NAME, session))
            .header("content-type", "application/json")
            .body(Body::from("{not json"))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn catalog_service_lists_reads_and_resolves_tombstones() {
        let pool = test_pool().await;
        add_track(&pool, "t1", "Artist One", "Album", "Song").await;
        add_source(&pool, "s1", "t1", "a.flac").await;
        add_track(&pool, "t2", "Artist Two", "Album2", "Song2").await;
        add_source(&pool, "s2", "t2", "b.flac").await;
        // Tombstone t2 into t1.
        merge_tracks(&pool, "t1", &["t2".into()]).await.unwrap();

        let (tracks, total) = catalog::list_tracks(&pool, 50, 0, None).await.unwrap();
        assert_eq!(total, 1, "tombstoned tracks are not counted");
        assert_eq!(tracks.len(), 1, "tombstoned tracks are not listed");
        assert_eq!(tracks[0].track_id, "t1");
        assert_eq!(tracks[0].source_count, 2);
        assert_eq!(tracks[0].available_sources, 2);

        let detail = catalog::get_track(&pool, "t2").await.unwrap().unwrap();
        assert_eq!(detail.merged_into.as_deref(), Some("t1"));

        assert!(catalog::get_track(&pool, "missing").await.unwrap().is_none());

        let (found, _) = catalog::list_tracks(&pool, 50, 0, Some("artist two")).await.unwrap();
        assert!(found.is_empty(), "tombstoned track not found by search");
        let (found, _) = catalog::list_tracks(&pool, 50, 0, Some("artist one")).await.unwrap();
        assert_eq!(found.len(), 1);
    }

    #[tokio::test]
    async fn catalog_detail_passes_through_caa_cover_id() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, genre, recording_mbid, \
             created_at, updated_at) \
             VALUES ('t1', 'Artist', 'Album', 'Song', 'Genre', \
             '76df3287-6cda-33eb-8e9a-044b5e15ffdd', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Unenriched: no MB metadata cache row → no CAA id.
        let detail = catalog::get_track(&pool, "t1").await.unwrap().unwrap();
        assert_eq!(detail.caa_id, None);
        // Enriched (the task 8.2 row shape): the CAA cover id flows through
        // for client Media Session artwork (task 6.2).
        sqlx::query(
            "INSERT INTO mb_recording_metadata (recording_mbid, artist_credits, genres, \
             tags, caa_id, provenance, refreshed_at) \
             VALUES ('76df3287-6cda-33eb-8e9a-044b5e15ffdd', 'Artist', '[]', '[]', \
             829521842, 'listenbrainz', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let detail = catalog::get_track(&pool, "t1").await.unwrap().unwrap();
        assert_eq!(detail.caa_id, Some(829521842));
    }

    // ------------------------------------------- bad-metadata review tests

    fn json_request(uri: &str, cookie: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("cookie", format!("{}={}", crate::session::COOKIE_NAME, cookie))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    async fn insert_raw_track(pool: &SqlitePool, id: &str, artist: Option<&str>, album: Option<&str>, title: Option<&str>) {
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 0, 0)",
        )
        .bind(id)
        .bind(artist)
        .bind(album)
        .bind(title)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn incomplete_metadata_query_and_page() {
        let pool = test_pool().await;
        add_track(&pool, "t1", "Artist One", "Album", "Song").await; // complete → excluded
        add_source(&pool, "s1", "t1", "a.flac").await;
        insert_raw_track(&pool, "t2", None, Some("Album Two"), Some("Song Two")).await;
        add_source(&pool, "s2", "t2", "live/b.flac").await;
        insert_raw_track(&pool, "t3", Some("Artist Three"), Some("  "), Some(" ")).await;
        insert_raw_track(&pool, "t4", None, None, None).await;
        // Tombstoned + incomplete → excluded.
        merge_tracks(&pool, "t1", &["t4".into()]).await.unwrap();

        let (rows, total) = catalog::list_incomplete_metadata(&pool, 50, 0)
            .await
            .unwrap();
        assert_eq!(total, 2);
        let ids: Vec<&str> = rows.iter().map(|r| r.track_id.as_str()).collect();
        // Filled artist leads; blank-artist rows sort last.
        assert_eq!(ids, vec!["t3", "t2"]);
        assert_eq!(rows[0].source_path, None, "t3 has no source");
        assert_eq!(rows[1].source_path.as_deref(), Some("/root/live/b.flac"));
        assert_eq!(rows[1].duration_ms, Some(60000));

        // Page: auth gates + rendered review rows.
        let admin = crate::auth::create_user(&pool, "root", "admin").await.unwrap();
        enroll_admin_factors(&pool, &admin).await;
        let admin_session = crate::session::create_session(&pool, &admin, 30, 5)
            .await
            .unwrap();
        let user = crate::auth::create_user(&pool, "lee", "user").await.unwrap();
        let user_session = crate::session::create_session(&pool, &user, 30, 5)
            .await
            .unwrap();
        let app = crate::router(test_state(pool.clone()));
        assert_eq!(
            status_of(
                app.clone(),
                request_with_cookie("/admin/metadata", "GET", None, None)
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status_of(
                app.clone(),
                request_with_cookie("/admin/metadata", "GET", Some(user_session), None)
            )
            .await,
            StatusCode::FORBIDDEN
        );
        let res = app
            .clone()
            .oneshot(request_with_cookie(
                "/admin/metadata",
                "GET",
                Some(admin_session),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("Album Two"), "row renders: {text}");
        assert!(text.contains("/root/live/b.flac"), "source location: {text}");
        assert!(
            text.contains("preload=\"none\""),
            "preview must not prefetch (task 6.1)"
        );
        assert!(text.contains("/api/stream/t2?quality=64"), "stream URL");
        assert!(text.contains("artist, album") || text.contains("album"), "missing marker");
    }

    #[tokio::test]
    async fn metadata_edit_endpoint_validates_and_updates() {
        let pool = test_pool().await;
        add_track(&pool, "t1", "Artist One", "Album", "Song").await;
        add_track(&pool, "t2", "Artist Two", "Album2", "Song2").await;
        merge_tracks(&pool, "t1", &["t2".into()]).await.unwrap();
        let admin = crate::auth::create_user(&pool, "root", "admin").await.unwrap();
        enroll_admin_factors(&pool, &admin).await;
        let session = crate::session::create_session(&pool, &admin, 30, 5)
            .await
            .unwrap();
        let app = crate::router(test_state(pool.clone()));

        // Unknown track → 404.
        assert_eq!(
            status_of(
                app.clone(),
                json_request("/api/admin/metadata/nope", &session, r#"{"artist":"X"}"#)
            )
            .await,
            StatusCode::NOT_FOUND
        );
        // Tombstoned track → 409.
        assert_eq!(
            status_of(
                app.clone(),
                json_request("/api/admin/metadata/t2", &session, r#"{"artist":"X"}"#)
            )
            .await,
            StatusCode::CONFLICT
        );
        // Empty / whitespace values → 400 (edits never clear, Decision 5).
        for body in [r#"{"artist":""}"#, r#"{"title":"   "}"#] {
            assert_eq!(
                status_of(app.clone(), json_request("/api/admin/metadata/t1", &session, body))
                    .await,
                StatusCode::BAD_REQUEST,
                "{body}"
            );
        }
        // Malformed JSON → 400.
        assert_eq!(
            status_of(app.clone(), json_request("/api/admin/metadata/t1", &session, "{oops"))
                .await,
            StatusCode::BAD_REQUEST
        );
        // Valid partial edit → 200; provided fields overwrite, the rest
        // stay untouched.
        let res = app
            .clone()
            .oneshot(json_request(
                "/api/admin/metadata/t1",
                &session,
                r#"{"title":"New Song","year":1999}"#,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let row: (String, String, String, Option<i64>) =
            sqlx::query_as("SELECT artist, album, title, year FROM logical_tracks WHERE id = 't1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            row,
            (
                "Artist One".to_string(),
                "Album".to_string(),
                "New Song".to_string(),
                Some(1999)
            )
        );
        // Non-admin → 403.
        let user = crate::auth::create_user(&pool, "lee", "user").await.unwrap();
        let user_session = crate::session::create_session(&pool, &user, 30, 5)
            .await
            .unwrap();
        assert_eq!(
            status_of(
                app,
                json_request("/api/admin/metadata/t1", &user_session, r#"{"artist":"X"}"#)
            )
            .await,
            StatusCode::FORBIDDEN
        );
    }

    /// Untagged 1s sine-wave flac (no metadata at all).
    fn write_sine(path: &std::path::Path) {
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-v", "error", "-y", "-f", "lavfi",
                "-i", "sine=frequency=440:duration=1",
                path.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn metadata_edit_survives_rescan_derivation() {
        // Integration with the real indexer (design Decision 5): manual
        // edits are never replaced by tags or derivation — whether the
        // row re-probes (another field still empty → COALESCE path) or
        // stays on the unchanged fast path.
        let dir = std::env::temp_dir().join(format!("locast-metaedit-{}", Uuid::new_v4()));
        let root = dir.join("r");
        std::fs::create_dir_all(root.join("Band X/Album Y")).unwrap();
        // A: directly under the root — derivation can only reach the title.
        write_sine(&root.join("01. Lonely Song.flac"));
        // B: under a fully derivable structure.
        write_sine(&root.join("Band X/Album Y/02. Rich Song.flac"));

        let pool = test_pool().await;
        let cfg = crate::config::RootConfig {
            path: root.clone(),
            kind: crate::config::RootKind::Local,
            watcher: crate::config::WatcherMode::Off,
            poll_interval_secs: 300,
        };
        let r1 = crate::indexer::scan_root(&pool, &cfg).await;
        assert_eq!(r1.added, 2);
        let id_a: (String,) = sqlx::query_as("SELECT id FROM logical_tracks WHERE title = 'Lonely Song'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let id_b: (String,) = sqlx::query_as("SELECT id FROM logical_tracks WHERE title = 'Rich Song'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let a: (Option<String>, Option<String>, Option<String>) =
            sqlx::query_as("SELECT artist, album, title FROM logical_tracks WHERE id = ?")
                .bind(&id_a.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(a, (None, None, Some("Lonely Song".to_string())));

        // Manual edit on A, then rescan: A re-probes (album still empty)
        // but the hand-fixed artist survives the COALESCE backfill.
        apply_metadata_edit(
            &pool,
            &id_a.0,
            &MetadataEditBody {
                artist: Some("Hand Fixed".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let r2 = crate::indexer::scan_root(&pool, &cfg).await;
        assert_eq!((r2.updated, r2.unchanged), (1, 1), "A re-probes, B stays");
        let artist_a: (Option<String>,) =
            sqlx::query_as("SELECT artist FROM logical_tracks WHERE id = ?")
                .bind(&id_a.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(artist_a.0.as_deref(), Some("Hand Fixed"), "manual edit survives re-probe");

        // Edit on B (all fields filled): fast path, nothing changes.
        apply_metadata_edit(
            &pool,
            &id_b.0,
            &MetadataEditBody {
                album: Some("Hand Album".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let r3 = crate::indexer::scan_root(&pool, &cfg).await;
        // A still re-probes (its album is legitimately empty — nothing
        // under the root to derive one from; the bounded re-probe cost
        // design Decision 5 accepts), B stays on the fast path.
        assert_eq!((r3.updated, r3.unchanged), (1, 1));
        let b: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT artist, album FROM logical_tracks WHERE id = ?")
                .bind(&id_b.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            b,
            (Some("Band X".to_string()), Some("Hand Album".to_string())),
            "derived artist kept, manual album kept"
        );
        let artist_a: (Option<String>,) =
            sqlx::query_as("SELECT artist FROM logical_tracks WHERE id = ?")
                .bind(&id_a.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(artist_a.0.as_deref(), Some("Hand Fixed"), "A's edit survived another re-probe");
        std::fs::remove_dir_all(&dir).ok();
    }
}