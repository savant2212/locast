//! Per-user queue materialization/refill and the pinned queue/advance
//! endpoints (design.md Decisions 6 + 14).
//!
//! One **shared server-owned per-user queue**: `queue_depth` upcoming tracks
//! plus a now-playing row (`queue_items.state`: playing/upcoming/done; done
//! rows are transient — playback history lives in `play_history`). Refill
//! runs on consume (advance) and skip; feedback that changes upcoming
//! entries (dislike, skip) keeps the head stable, evicts the affected
//! entries, and recomputes only the tail (limits prefetch waste).
//!
//! Picks come from the pure [`crate::sequencer::FeedbackRadioStrategy`]:
//! the service loads the raw inputs (scoped via `repo`), selects, appends
//! each pick to the append-only `selection_events` log (pick-based windows
//! read that log), and materializes queue rows. The RNG seed is
//! [`selection_seed`](crate::sequencer::selection_seed)(user, sequence) —
//! per user + selection sequence.
//!
//! `POST /api/me/queue/advance` is idempotent per now-playing track: the
//! playing→done transition is a single atomic guarded UPDATE, so a stale
//! advance (old track id — e.g. from a second device that lagged) is
//! rejected with `409` and the client refetches the queue. A successful
//! advance records the completed play (client event UUID as the play id,
//! client timestamp) and refills the tail.
//!
//! Responses are `no-store` (Decision 9).

use std::collections::HashSet;

use axum::extract::State;
use axum::http::header::CACHE_CONTROL;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::config::SequencerConfig;
use crate::repo::{self, PlayRecord};
use crate::sequencer::{
    self, FeedbackRadioStrategy, SelectionContext, UserEvents,
};
use crate::session::AuthUser;

/// Selections fetched for the strategy's pick-based windows (share cap
/// window 50, adaptation windows, streak counters).
const SELECTION_LOG_FETCH: i64 = 128;

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(CACHE_CONTROL, "no-store".parse().unwrap());
    res
}

fn error(status: StatusCode, message: &str) -> Response {
    no_store((status, Json(serde_json::json!({ "error": message }))).into_response())
}

// ------------------------------------------------------- degraded planning

/// Planning inputs for queue materialization (change:
/// degraded-mode-caching, task 5.1): what `refill` needs beyond
/// pool/user/sequencer config to plan from the cached set while a root
/// is degraded. Root health itself is read from the indexer's global
/// state machine (`indexer::root_health`) — deliberately not threaded.
pub struct PlanningCtx<'a> {
    /// Configured library roots (health probed per source root).
    pub roots: &'a [crate::config::RootConfig],
    /// Local roots as path strings (preferred-source ordering).
    pub local_roots: &'a [String],
    /// The default quality rung the warm set holds.
    pub default_rung: u32,
}

impl<'a> PlanningCtx<'a> {
    /// Build from the app state.
    pub fn from_state(state: &'a crate::AppState) -> Self {
        Self {
            roots: &state.roots,
            local_roots: &state.local_roots,
            default_rung: state.config.quality.default_level,
        }
    }

    /// Any configured root currently **Degraded**? The trigger for
    /// playable-now restriction + unplayable-upcoming replacement
    /// (design Decision 6). `Unknown`/`Ok` roots never trigger it.
    pub fn any_root_degraded(&self) -> bool {
        self.roots.iter().any(|r| {
            crate::indexer::root_health(&r.path).state == crate::indexer::RootHealth::Degraded
        })
    }
}

/// The subset of `track_ids` playable-now (design Decision 6): the
/// preferred source's root is not Degraded (the normal serving path
/// applies), **or** the registry holds an artifact at the default rung
/// whose `source_version` matches the catalogued fingerprint. Catalog
/// state only — no filesystem access (Decision 3 order) — so the answer
/// is stable while a mount is down.
async fn playable_now_set(
    pool: &SqlitePool,
    track_ids: &[String],
    p: &PlanningCtx<'_>,
) -> anyhow::Result<HashSet<String>> {
    let mut out = HashSet::new();
    if track_ids.is_empty() {
        return Ok(out);
    }
    // Registry artifacts at the default rung: (track, fingerprint).
    let cached: HashSet<(String, String)> = sqlx::query_as::<_, (String, String)>(
        "SELECT track_id, source_version FROM cache_artifacts WHERE quality = ?",
    )
    .bind(p.default_rung as i64)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    for id in track_ids {
        // Segment-aware (change: cue-segment-tracks): segment tracks
        // resolve to their shared album file, so planning sees them as
        // playable like ordinary tracks.
        let Some(preferred) =
            crate::dedupe::resolve_playable_source(pool, p.local_roots, id).await
        else {
            continue; // no available source per catalog state
        };
        let root_degraded =
            crate::indexer::root_health(std::path::Path::new(&preferred.root_path)).state
                == crate::indexer::RootHealth::Degraded;
        if !root_degraded {
            out.insert(id.clone());
            continue;
        }
        // Degraded root: playable only from a matching cached artifact.
        let version = crate::stream::source_version(&preferred);
        if cached.contains(&(id.clone(), version)) {
            out.insert(id.clone());
        }
    }
    Ok(out)
}

/// Replace unplayable upcoming entries (task 5.1): evict upcoming queue
/// items whose track is not playable-now, so the refill can bring in
/// cached-set tracks. The now-playing head stays (Decision 6's
/// tail-recompute rule). Returns the number evicted.
async fn replace_unplayable_upcoming(
    pool: &SqlitePool,
    user_id: &str,
    p: &PlanningCtx<'_>,
) -> anyhow::Result<usize> {
    let items = repo::get_queue(pool, user_id).await?;
    let upcoming: Vec<String> = items
        .iter()
        .filter(|i| i.state == "upcoming")
        .map(|i| i.track_id.clone())
        .collect();
    if upcoming.is_empty() {
        return Ok(0);
    }
    let playable = playable_now_set(pool, &upcoming, p).await?;
    let mut evicted = 0;
    for track_id in upcoming {
        // Upcoming-scoped delete: a track may hold an upcoming row *and*
        // a playing row (the strategy can repeat a track within one
        // batch); the head must survive the replacement pass (Decision
        // 6), so never touch non-upcoming rows here.
        if !playable.contains(&track_id)
            && repo::evict_upcoming_item(pool, user_id, &track_id).await?
        {
            evicted += 1;
        }
    }
    Ok(evicted)
}

/// Restrict the catalog to the playable-now set (task 5.1): the
/// preference machinery (inclination, genre floor, discovery,
/// cooldowns) operates within the restricted set unchanged.
async fn restrict_playable_now(
    pool: &SqlitePool,
    catalog: Vec<sequencer::CatalogTrack>,
    p: &PlanningCtx<'_>,
) -> anyhow::Result<Vec<sequencer::CatalogTrack>> {
    let ids: Vec<String> = catalog.iter().map(|t| t.id.clone()).collect();
    let playable = playable_now_set(pool, &ids, p).await?;
    Ok(catalog
        .into_iter()
        .filter(|t| playable.contains(&t.id))
        .collect())
}

// ------------------------------------------------------------- materialize

/// Materialize/refill the acting user's queue up to `queue_depth` upcoming
/// tracks. Returns the number of picks appended. Idempotent: a full queue
/// appends nothing.
async fn refill(
    pool: &SqlitePool,
    user_id: &str,
    cfg: &SequencerConfig,
    planning: &PlanningCtx<'_>,
) -> anyhow::Result<usize> {
    let mut existing = repo::get_queue(pool, user_id).await?;
    // Degraded-mode planning (task 5.1): while any root is degraded,
    // replace unplayable upcoming entries before sizing the top-up.
    if planning.any_root_degraded() {
        let replaced = replace_unplayable_upcoming(pool, user_id, planning).await?;
        if replaced > 0 {
            existing = repo::get_queue(pool, user_id).await?;
        }
    }
    let upcoming = existing.iter().filter(|i| i.state == "upcoming").count() as i64;
    // Target: queue_depth upcoming tracks plus a now-playing row (the
    // playing slot is an extra pick when the queue is empty).
    let has_playing = existing.iter().any(|i| i.state == "playing");
    let need = (cfg.queue_depth as i64 - upcoming).max(0) as usize
        + if has_playing { 0 } else { 1 };
    if need == 0 {
        return Ok(0);
    }
    let catalog = sequencer::load_catalog(pool).await?;
    // Degraded-mode planning (task 5.1): restrict candidates to the
    // playable-now set; an empty cached set yields the explicit
    // degraded/empty state (the handler reports it) instead of picks
    // that would 503.
    let catalog = if planning.any_root_degraded() {
        restrict_playable_now(pool, catalog, planning).await?
    } else {
        catalog
    };
    if catalog.is_empty() {
        return Ok(0);
    }
    // Tail recompute excludes tracks already in the queue (they stay put —
    // head stable; a re-selection could only duplicate an entry).
    let queued: std::collections::BTreeSet<String> =
        existing.iter().map(|i| i.track_id.clone()).collect();
    let catalog: Vec<sequencer::CatalogTrack> = catalog
        .into_iter()
        .filter(|t| !queued.contains(&t.id))
        .collect();
    if catalog.is_empty() {
        return Ok(0);
    }
    let feedback = repo::feedback_events(pool, user_id, None).await?;
    // Plays matter for signals (completed) and the recent-repeat side.
    let plays = repo::play_outcomes(pool, user_id, 0).await?;
    let selections = repo::recent_selections(pool, user_id, SELECTION_LOG_FETCH).await?;
    // Taste-only imported listens (Decision 13): genre-level positives
    // from cached metadata — a pure DB read.
    let taste_genres =
        crate::imports::load_taste_genre_weights(
            pool, user_id, &cfg, crate::auth::now_ms_public(),
        )
        .await
        .unwrap_or_default();
    let events = UserEvents {
        feedback: &feedback,
        plays: &plays,
        selections: &selections,
        taste_genres: &taste_genres,
    };
    // Seed: per user + selection sequence (the log length at selection
    // time; appends below extend it).
    let sequence = selections.last().map(|s| s.seq).unwrap_or(0);
    // Cached similar-artist hints (Decision 12): a pure DB read — the
    // sequencing path never calls external APIs.
    let similar = sequencer::load_similar_artists(pool).await.ok();
    let ctx = SelectionContext {
        now_ms: crate::auth::now_ms_public(),
        count: need,
        seed: sequencer::selection_seed(user_id, sequence),
        similar: similar.as_ref(),
        degraded: planning.any_root_degraded(),
    };
    let strategy = FeedbackRadioStrategy::new(cfg.clone());
    let picks = strategy.select(&catalog, &events, &ctx)?;

    let mut position = repo::max_queue_position(pool, user_id).await?;
    let mut appended = 0;
    for (i, pick) in picks.iter().enumerate() {
        // Pick-based windows read the selection log: every materialized
        // pick is logged (Decision 6 "window basis").
        repo::append_selection(pool, user_id, &pick.track_id, &pick.pick_reason).await?;
        let state = if i == 0 && repo::playing_item(pool, user_id).await?.is_none() {
            "playing"
        } else {
            "upcoming"
        };
        position += 1;
        repo::insert_queue_item(pool, user_id, &pick.track_id, position, state, &pick.pick_reason)
            .await?;
        appended += 1;
    }
    Ok(appended)
}

/// Ensure the queue exists and the now-playing invariant holds: an empty
/// queue materializes a playable default (cold start: the strategy's
/// cold-start path needs no feedback); a queue with upcoming rows but no
/// playing row promotes the next one.
async fn ensure_queue(
    pool: &SqlitePool,
    user_id: &str,
    cfg: &SequencerConfig,
    planning: &PlanningCtx<'_>,
) -> anyhow::Result<()> {
    let items = repo::get_queue(pool, user_id).await?;
    if items.is_empty() {
        refill(pool, user_id, cfg, planning).await?;
        return Ok(());
    }
    if !items.iter().any(|i| i.state == "playing")
        && items.iter().any(|i| i.state == "upcoming")
    {
        repo::promote_next_playing(pool, user_id).await?;
    }
    Ok(())
}

/// Decision 4 queue-head fast lane (task 3.2): pre-warm the first two
/// **upcoming** tracks at the default rung, so playback (and the
/// client's prefetch) hits a warm cache. Fire-and-forget via
/// [`StreamCache::prewarm`](crate::stream::StreamCache::prewarm):
/// already Ready/in-flight keys are no-ops, so repeated refills (or
/// queue polls) never duplicate jobs; a Failed key was dropped by its
/// job, so the next call retries. Tracks without a reachable source are
/// skipped (a degraded root re-pre-warms on later refills).
///
/// Deliberately **not** gated by `[cache] warm_enabled`: that switch
/// governs the background reservoir trickle, while this hook moves
/// imminent-playback transcode work earlier — the same work the on-demand
/// stream path would do, minus the user-visible latency.
///
/// The hook is detached: spawned, never awaited by its callers. Its
/// source-reachability checks run on the blocking pool and can outlive
/// the request during a library outage — a best-effort warm must never
/// gate a response, or an outage turns every queue GET/skip into a
/// gateway timeout (task-5.2 drill, round 2).
pub fn prewarm_head(state: crate::AppState, user_id: &str) {
    let user_id = user_id.to_string();
    tokio::spawn(async move {
        prewarm_head_inner(&state, &user_id).await;
    });
}

async fn prewarm_head_inner(state: &crate::AppState, user_id: &str) {
    let items = match repo::get_queue(&state.pool, user_id).await {
        Ok(items) => items,
        Err(e) => {
            tracing::error!(error = %e, "prewarm: queue read failed");
            return;
        }
    };
    let rung = state.config.quality.default_level;
    let heads: Vec<String> = items
        .iter()
        .filter(|i| i.state == "upcoming")
        .take(2)
        .map(|i| i.track_id.clone())
        .collect();
    for track_id in heads {
        // Catalog-only resolution (Decision 3 order); no mount access.
        let Some(source) =
            crate::warmset::resolve_source(&state.pool, &state.local_roots, &track_id).await
        else {
            continue;
        };
        let key = crate::stream::StreamCache::key(&track_id, rung, &source.source_version);
        state.stream_cache.prewarm(&key, &source, rung);
    }
}

// ---------------------------------------------------------------- handlers

/// `GET /api/me/queue` — now playing + upcoming with `pickReason` sets and
/// the chosen quality (Decision 14 pinned payload).
pub async fn get_queue_handler(
    State(state): State<crate::AppState>,
    user: AuthUser,
) -> Response {
    let cfg = state.config.sequencer.clone();
    let planning = PlanningCtx::from_state(&state);
    if let Err(e) = ensure_queue(&state.pool, &user.0.id, &cfg, &planning).await {
        tracing::error!(error = %e, "queue ensure failed");
        return error(StatusCode::INTERNAL_SERVER_ERROR, "queue unavailable");
    }
    // Decision 4 fast lane: cold start (or promotion) may have changed
    // the head — pre-warm the upcoming #1/#2 (no-ops otherwise).
    prewarm_head(state.clone(), &user.0.id);
    let items = match repo::get_queue(&state.pool, &user.0.id).await {
        Ok(items) => items,
        Err(e) => {
            tracing::error!(error = %e, "queue read failed");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "queue unavailable");
        }
    };
    let quality = state.config.quality.default_level;
    let now_playing = items.iter().find(|i| i.state == "playing");
    let upcoming: Vec<serde_json::Value> = items
        .iter()
        .filter(|i| i.state == "upcoming")
        .map(|i| {
            serde_json::json!({
                "trackId": i.track_id,
                "pickReason": i.pick_reason,
                "quality": quality,
            })
        })
        .collect();
    no_store(
        Json(serde_json::json!({
            "nowPlaying": now_playing
                .map(|i| serde_json::json!({ "trackId": i.track_id })),
            "upcoming": upcoming,
            "queueDepth": upcoming.len(),
            // Explicit degraded state (task 5.1): the queue is planned
            // from the cached set while a root is degraded — an empty
            // queue in this mode is intentional, not a failure.
            "degraded": planning.any_root_degraded(),
        }))
        .into_response(),
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvanceBody {
    event_id: String,
    client_timestamp: i64,
    track_id: String,
}

/// `POST /api/me/queue/advance` — natural completion of the now-playing
/// track. `{ eventId, clientTimestamp, trackId }`; `trackId` must equal the
/// current now-playing track (stale advance → `409`, client refetches).
pub async fn advance_handler(
    State(state): State<crate::AppState>,
    user: AuthUser,
    Json(body): Json<AdvanceBody>,
) -> Response {
    if uuid::Uuid::parse_str(&body.event_id).is_err() {
        return error(StatusCode::BAD_REQUEST, "eventId must be a UUID");
    }
    let cfg = state.config.sequencer.clone();
    let planning = PlanningCtx::from_state(&state);
    match advance(&state.pool, &user.0.id, &body, &cfg, &planning).await {
        Ok(now_playing) => {
            // Decision 4 fast lane: promotion + tail refill shifted the
            // head — pre-warm the new upcoming #1/#2.
            prewarm_head(state.clone(), &user.0.id);
            no_store(
                Json(serde_json::json!({
                    "ok": true,
                    "nowPlaying": now_playing
                        .map(|t| serde_json::json!({ "trackId": t })),
                }))
                .into_response(),
            )
        }
        Err(AdvanceError::Stale) => error(
            StatusCode::CONFLICT,
            "stale advance: trackId is not the current now-playing track; refetch the queue",
        ),
        Err(AdvanceError::Internal(e)) => {
            tracing::error!(error = %e, "queue advance failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, "advance failed")
        }
    }
}

enum AdvanceError {
    Stale,
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for AdvanceError {
    fn from(e: anyhow::Error) -> Self {
        AdvanceError::Internal(e)
    }
}

impl From<sqlx::Error> for AdvanceError {
    fn from(e: sqlx::Error) -> Self {
        AdvanceError::Internal(e.into())
    }
}

/// Atomic advance: guarded playing→done transition (stale → `Stale`), done
/// rows dropped, next upcoming promoted, completed play recorded (client
/// event UUID as the play id), tail refilled.
async fn advance(
    pool: &SqlitePool,
    user_id: &str,
    body: &AdvanceBody,
    cfg: &SequencerConfig,
    planning: &PlanningCtx<'_>,
) -> Result<Option<String>, AdvanceError> {
    // Canonical duration for the completed-play record (null when the
    // track is unknown/unprobed). Segment tracks resolve through the
    // track_sources view to their own segment length.
    let duration: Option<(Option<i64>,)> = sqlx::query_as(
        "SELECT (SELECT MAX(duration_ms) FROM track_sources WHERE track_id = ?)",
    )
    .bind(&body.track_id)
    .fetch_optional(pool)
    .await?;
    let duration_ms = duration.and_then(|(d,)| d).filter(|d| *d > 0);

    let now_playing;
    {
        let mut tx = pool.begin().await?;
        if !repo::advance_playing(&mut *tx, user_id, &body.track_id).await? {
            // Stale: not the current now-playing track (a second device
            // cannot double-advance — Decision 14).
            return Err(AdvanceError::Stale);
        }
        repo::delete_done_items(&mut *tx, user_id).await?;
        repo::promote_next_playing(&mut *tx, user_id).await?;
        let promoted = repo::playing_item_with(&mut *tx, user_id).await?;
        // The completed playback outcome (native play; the client event
        // UUID dedupes a replayed advance).
        repo::record_play(
            &mut *tx,
            user_id,
            &PlayRecord {
                track_id: body.track_id.clone(),
                kind: "completed",
                position_ms: None,
                duration_ms,
                event_ts: body.client_timestamp,
                source: "client",
                import_job_id: None,
                id: Some(body.event_id.clone()),
            },
        )
        .await?;
        tx.commit().await?;
        now_playing = promoted.map(|i| i.track_id);
    }
    // Refill the tail back to queue_depth (consume triggers refill).
    refill(pool, user_id, cfg, planning).await?;
    Ok(now_playing)
}

// ------------------------------------------------------- feedback hooks
//
// Feedback that changes upcoming entries keeps the head stable, evicts the
// affected entries, and recomputes only the tail (Decision 6). These hooks
// are idempotent, so replayed (deduped) feedback events may call them
// again safely.

/// Skip: evict the track from the queue (playing or upcoming), repair the
/// now-playing invariant, and refill (skip triggers refill).
pub async fn on_skip(
    pool: &SqlitePool,
    user_id: &str,
    track_id: &str,
    cfg: &SequencerConfig,
    planning: &PlanningCtx<'_>,
) -> anyhow::Result<()> {
    repo::evict_queue_item(pool, user_id, track_id).await?;
    // Degraded roots replan before the head is promoted (task-5.2 drill
    // round 4): promoting first would carry a stale unplayable upcoming
    // pick into now-playing even though the refill is about to evict it.
    // replace_unplayable_upcoming is idempotent, so refill's own call
    // still runs unchanged for the non-degraded path.
    if planning.any_root_degraded() {
        replace_unplayable_upcoming(pool, user_id, planning).await?;
    }
    let items = repo::get_queue(pool, user_id).await?;
    if !items.iter().any(|i| i.state == "playing")
        && items.iter().any(|i| i.state == "upcoming")
    {
        repo::promote_next_playing(pool, user_id).await?;
    }
    refill(pool, user_id, cfg, planning).await?;
    Ok(())
}

/// Dislike: hard-excluded from selection; evict it from upcoming (the
/// now-playing track stays until advanced or skipped) and refill.
pub async fn on_dislike(
    pool: &SqlitePool,
    user_id: &str,
    track_id: &str,
    cfg: &SequencerConfig,
    planning: &PlanningCtx<'_>,
) -> anyhow::Result<()> {
    if repo::evict_upcoming_item(pool, user_id, track_id).await? {
        refill(pool, user_id, cfg, planning).await?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    /// Real clock: the service injects `now_ms_public()` at selection time,
    /// so test fixtures must live on the same timeline (3-day windows,
    /// decay, recency).
    fn now() -> i64 {
        crate::auth::now_ms_public()
    }

    struct Ctx {
        pool: SqlitePool,
        app: axum::Router,
    }

    async fn ctx(catalog_tracks: usize) -> Ctx {
        let dir = std::env::temp_dir().join(format!("locast-q-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("q.db").to_str().unwrap())
            .await
            .unwrap();
        let config = crate::config::Config::default();
        let state = crate::AppState {
            pool: pool.clone(),
            roots: vec![],
            config,
            local_roots: vec![],
            webauthn: None,
            auth_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            import_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_cache: std::sync::Arc::new(
                crate::stream::StreamCache::new(&dir.join("cache"), 64 * 1024 * 1024, 2, "opus", "ogg", 600)
                    .unwrap(),
            ),
        };
        let app = crate::router(state);
        // A playable catalog: distinct artists, one genre, recent sources.
        for i in 0..catalog_tracks {
            sqlx::query(
                "INSERT INTO logical_tracks (id, artist, album, title, genre, year, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, 'Rock', 2020, 0, 0)",
            )
            .bind(format!("t{i}"))
            .bind(format!("A{i}"))
            .bind(format!("Al{i}"))
            .bind(format!("Ti{i}"))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO file_sources (id, track_id, root_path, rel_path, format, \
                 encoding, bitrate, size_bytes, mtime, fingerprint, duration_ms, added_at) \
                 VALUES (?, ?, '/r', ?, 'flac', 'flac', 0, 1000, 0, NULL, 60000, ?)",
            )
            .bind(format!("s{i}"))
            .bind(format!("t{i}"))
            .bind(format!("f{i}.flac"))
            .bind(now() - 5 * 86_400_000)
            .execute(&pool)
            .await
            .unwrap();
        }
        Ctx { pool, app }
    }

    async fn user_cookie(c: &Ctx, login: &str) -> String {
        let user_id = crate::auth::create_user(&c.pool, login, "user").await.unwrap();
        crate::session::create_session(&c.pool, &user_id, 30, 5)
            .await
            .unwrap()
    }

    async fn request(
        c: &Ctx,
        method: &str,
        uri: &str,
        cookie: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", format!("locast_session={cookie}"));
        }
        let req = builder
            .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
            .unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, value)
    }

    async fn get_queue(c: &Ctx, cookie: &str) -> serde_json::Value {
        let (status, value) = request(c, "GET", "/api/me/queue", Some(cookie), None).await;
        assert_eq!(status, StatusCode::OK, "queue: {value}");
        value
    }

    fn now_playing(value: &serde_json::Value) -> String {
        value["nowPlaying"]["trackId"].as_str().unwrap().to_string()
    }

    fn upcoming_ids(value: &serde_json::Value) -> Vec<String> {
        value["upcoming"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["trackId"].as_str().unwrap().to_string())
            .collect()
    }

    async fn advance(c: &Ctx, cookie: &str, track_id: &str) -> (StatusCode, serde_json::Value) {
        request(
            c,
            "POST",
            "/api/me/queue/advance",
            Some(cookie),
            Some(serde_json::json!({
                "eventId": uuid::Uuid::new_v4().to_string(),
                "clientTimestamp": now(),
                "trackId": track_id,
            })),
        )
        .await
    }

    #[tokio::test]
    async fn cold_start_produces_a_playable_queue() {
        // Fresh user, no feedback/plays/selections: the queue materializes
        // on first read with a now-playing track + queue_depth upcoming.
        let c = ctx(20).await;
        let cookie = user_cookie(&c, "alice").await;
        let value = get_queue(&c, &cookie).await;
        assert!(value["nowPlaying"].is_object(), "cold start must play");
        assert_eq!(value["queueDepth"], 12);
        assert_eq!(upcoming_ids(&value).len(), 12);
        // Pinned shape: pickReason sets + chosen quality per entry.
        let first = &value["upcoming"][0];
        assert!(first["pickReason"].is_array());
        assert!(first["quality"].is_number());
        // The selection log recorded every materialized pick.
        let user_id: (String,) =
            sqlx::query_as("SELECT id FROM users WHERE login = 'alice'")
                .fetch_one(&c.pool)
                .await
                .unwrap();
        let n: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM selection_events WHERE user_id = ?")
            .bind(&user_id.0)
            .fetch_one(&c.pool)
            .await
            .unwrap();
        assert_eq!(n.0, 13, "13 picks logged (playing + 12 upcoming)");
    }

    #[tokio::test]
    async fn empty_catalog_queue_is_null_not_dangling() {
        let c = ctx(0).await;
        let cookie = user_cookie(&c, "alice").await;
        let value = get_queue(&c, &cookie).await;
        assert!(value["nowPlaying"].is_null());
        assert_eq!(value["queueDepth"], 0);
        assert_eq!(value["upcoming"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn continuous_advance_with_refill() {
        let c = ctx(20).await;
        let cookie = user_cookie(&c, "alice").await;
        let q1 = get_queue(&c, &cookie).await;
        let first = now_playing(&q1);

        // Advance: completed play recorded, next track promoted, tail
        // refilled to depth, no duplicate track re-entering the queue.
        let (status, value) = advance(&c, &cookie, &first).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["ok"], true);
        let q2 = get_queue(&c, &cookie).await;
        let second = now_playing(&q2);
        assert_ne!(second, first);
        assert_eq!(q2["queueDepth"], 12, "tail refilled");

        // The completed play landed in play_history with the client event.
        let plays: Vec<(String, String)> = sqlx::query_as(
            "SELECT kind, id FROM play_history WHERE user_id = (SELECT id FROM users WHERE login = 'alice')",
        )
        .fetch_all(&c.pool)
        .await
        .unwrap();
        assert_eq!(plays.len(), 1);
        assert_eq!(plays[0].0, "completed");

        // Advance again: the queue keeps flowing.
        let (status, _) = advance(&c, &cookie, &second).await;
        assert_eq!(status, StatusCode::OK);
        let q3 = get_queue(&c, &cookie).await;
        assert_eq!(q3["queueDepth"], 12);
        let third = now_playing(&q3);
        assert_ne!(third, second);
        assert_ne!(third, first);
    }

    #[tokio::test]
    async fn stale_and_double_advance_are_rejected() {
        let c = ctx(20).await;
        let alice = user_cookie(&c, "alice").await;
        // Two devices read the same queue.
        let qa = get_queue(&c, &alice).await;
        let qb = get_queue(&c, &alice).await;
        let shared = now_playing(&qa);
        assert_eq!(shared, now_playing(&qb));

        // Device A advances; device B's (stale) advance is rejected 409.
        let (status, _) = advance(&c, &alice, &shared).await;
        assert_eq!(status, StatusCode::OK);
        let (status, value) = advance(&c, &alice, &shared).await;
        assert_eq!(status, StatusCode::CONFLICT, "{value}");
        assert!(value["error"].is_string());

        // An unrelated track id is stale too.
        let (status, _) = advance(&c, &alice, "t19").await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Malformed event id: 400.
        let (status, _) = request(
            &c,
            "POST",
            "/api/me/queue/advance",
            Some(&alice),
            Some(serde_json::json!({
                "eventId": "not-a-uuid",
                "clientTimestamp": now(),
                "trackId": now_playing(&get_queue(&c, &alice).await),
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn queues_are_independent_per_user() {
        let c = ctx(20).await;
        let alice = user_cookie(&c, "alice").await;
        let bob = user_cookie(&c, "bob").await;
        let qa = get_queue(&c, &alice).await;
        let qb = get_queue(&c, &bob).await;
        let alice_playing = now_playing(&qa);

        // Alice advances; Bob's queue is untouched.
        let (status, _) = advance(&c, &alice, &alice_playing).await;
        assert_eq!(status, StatusCode::OK);
        let qb2 = get_queue(&c, &bob).await;
        assert_eq!(now_playing(&qb2), now_playing(&qb));
        // Bob can still advance his own now-playing track.
        let (status, _) = advance(&c, &bob, &now_playing(&qb2)).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn skip_advances_the_queue_and_dislike_evicts_upcoming() {
        let c = ctx(20).await;
        let cookie = user_cookie(&c, "alice").await;
        let q1 = get_queue(&c, &cookie).await;
        let playing = now_playing(&q1);
        let upcoming = upcoming_ids(&q1);

        // Skip the now-playing track: it leaves the queue, the next
        // track is promoted, and the tail refills.
        let (status, _) = request(
            &c,
            "POST",
            "/api/me/feedback",
            Some(&cookie),
            Some(serde_json::json!({
                "eventId": uuid::Uuid::new_v4().to_string(),
                "clientTimestamp": now(),
                "trackId": playing,
                "type": "skip",
                "listenedPositionMs": 5000,
                "durationMs": 60000,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let q2 = get_queue(&c, &cookie).await;
        assert_ne!(now_playing(&q2), playing, "skip must advance");
        assert!(!upcoming_ids(&q2).contains(&playing), "skipped track evicted");
        assert_eq!(q2["queueDepth"], 12);

        // Dislike an upcoming track: evicted from upcoming, tail refilled;
        // the head (now playing) is untouched.
        let target = upcoming_ids(&q2)[0].clone();
        let (status, _) = request(
            &c,
            "POST",
            "/api/me/feedback",
            Some(&cookie),
            Some(serde_json::json!({
                "eventId": uuid::Uuid::new_v4().to_string(),
                "clientTimestamp": now(),
                "trackId": target,
                "type": "dislike",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let q3 = get_queue(&c, &cookie).await;
        assert_eq!(now_playing(&q3), now_playing(&q2), "head stays stable");
        assert!(!upcoming_ids(&q3).contains(&target), "disliked track evicted");
        assert_eq!(q3["queueDepth"], 12);
        let _ = upcoming;
    }

    #[tokio::test]
    async fn queue_endpoints_require_auth() {
        let c = ctx(20).await;
        let (status, _) = request(&c, "GET", "/api/me/queue", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = request(
            &c,
            "POST",
            "/api/me/queue/advance",
            None,
            Some(serde_json::json!({
                "eventId": uuid::Uuid::new_v4().to_string(),
                "clientTimestamp": now(),
                "trackId": "t0",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn queue_head_prewarm_warms_exactly_the_head_tracks() {
        // Change: degraded-mode-caching task 3.2 — refilling the queue
        // pre-warms exactly the upcoming #1/#2 at the default rung on the
        // fast lane, and repeated refills never duplicate jobs. Real
        // files: the pre-warm jobs actually transcode.
        let dir = std::env::temp_dir().join(format!("locast-prewarm-{}", uuid::Uuid::new_v4()));
        let root = dir.join("music");
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(&root).unwrap();
        let pool = crate::db::connect(dir.join("q.db").to_str().unwrap())
            .await
            .unwrap();
        for i in 0..5 {
            crate::testkit::seed_playable_track(
                &pool,
                &root,
                &format!("t{i}"),
                &format!("s{i}"),
                &format!("song{i}.wav"),
                &format!("Track {i}"),
                // Distinct artists: the radio strategy caps same-artist
                // floods, which would starve the queue below the head.
                &format!("Artist {i}"),
                1,
            )
            .await;
        }
        let cache = std::sync::Arc::new(
            crate::stream::StreamCache::new(&cache_dir, 64 * 1024 * 1024, 2, "opus", "ogg", 600)
                .unwrap()
                .with_registry(pool.clone()),
        );
        let state = crate::AppState {
            pool: pool.clone(),
            roots: vec![],
            config: crate::config::Config::default(),
            local_roots: vec![root.to_string_lossy().to_string()],
            webauthn: None,
            auth_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            import_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_cache: std::sync::Arc::clone(&cache),
        };
        let c = Ctx {
            pool: pool.clone(),
            app: crate::router(state),
        };
        let cookie = user_cookie(&c, "prewarm-user").await;

        // First queue read: cold start materializes the queue; the hook
        // pre-warms exactly the two head upcoming tracks (rung 192).
        let value = get_queue(&c, &cookie).await;
        assert!(value["upcoming"].as_array().unwrap().len() >= 2);
        let heads: Vec<String> = sqlx::query_as(
            "SELECT track_id FROM queue_items WHERE state = 'upcoming' \
             ORDER BY position LIMIT 2",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(id,): (String,)| id)
        .collect();
        assert_eq!(heads.len(), 2);

        // Both head artifacts land (registry + transcode jobs ran).
        let start = std::time::Instant::now();
        loop {
            let (n, _) = crate::warmcache::stats(&pool).await.unwrap();
            if n >= 2 {
                break;
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(15),
                "prewarm artifacts never landed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(cache.jobs_started(), 2, "exactly two pre-warm jobs");
        let mut warmed: Vec<String> = sqlx::query_as("SELECT track_id FROM cache_artifacts")
            .fetch_all(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|(id,): (String,)| id)
            .collect();
        let mut expected = heads.clone();
        warmed.sort();
        expected.sort();
        assert_eq!(warmed, expected, "exactly the head tracks pre-warm");

        // Repeated queue reads: the head is stable ⇒ every pre-warm call
        // is a no-op (Ready key) — no duplicate jobs, no tail-track
        // artifacts.
        let _ = get_queue(&c, &cookie).await;
        let _ = get_queue(&c, &cookie).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(
            cache.jobs_started(),
            2,
            "repeated refills do not duplicate jobs"
        );
        let (n, _) = crate::warmcache::stats(&pool).await.unwrap();
        assert_eq!(n, 2, "no tail-track artifacts appeared");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Degraded refills relax the variety windows (task-5.2 drill round
    /// 4b): the cached set is small and taste-concentrated, and the
    /// repeat/cooldown windows fed by normal usage (the user's
    /// played-and-skipped favorites — exactly the warmed tracks) can
    /// exhaust it entirely, leaving the queue empty during an outage.
    /// With the relaxation the degraded refill still picks from the
    /// cached set; playability and dislikes still gate.
    #[tokio::test]
    async fn degraded_refill_relaxes_variety_windows() {
        let dir = std::env::temp_dir().join(format!("locast-relax-{}", uuid::Uuid::new_v4()));
        let root = dir.join("music");
        std::fs::create_dir_all(&root).unwrap();
        let pool = crate::db::connect(dir.join("q.db").to_str().unwrap())
            .await
            .unwrap();
        // t0/t1 share artist A (the taste-concentrated cached set);
        // t2/t3 are artist B (no cached artifacts).
        for (t, artist) in [("t0", "A"), ("t1", "A"), ("t2", "B"), ("t3", "B")] {
            sqlx::query(
                "INSERT INTO logical_tracks (id, artist, album, title, genre, year, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, 'Rock', 2020, 0, 0)",
            )
            .bind(t)
            .bind(artist)
            .bind(format!("Al{t}"))
            .bind(format!("Ti{t}"))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO file_sources (id, track_id, root_path, rel_path, format, \
                 encoding, bitrate, size_bytes, mtime, fingerprint, duration_ms, added_at) \
                 VALUES (?, ?, ?, ?, 'flac', 'flac', 0, 1000, 0, NULL, 60000, ?)",
            )
            .bind(format!("s{t}"))
            .bind(t)
            .bind(root.to_string_lossy().to_string())
            .bind(format!("f{t}.flac"))
            .bind(now() - 5 * 86_400_000)
            .execute(&pool)
            .await
            .unwrap();
        }
        let cache = std::sync::Arc::new(
            crate::stream::StreamCache::new(&dir.join("cache"), 64 * 1024 * 1024, 2, "opus", "ogg", 600)
                .unwrap(),
        );
        let state = crate::AppState {
            pool: pool.clone(),
            roots: vec![crate::config::RootConfig {
                path: root.clone(),
                kind: crate::config::RootKind::Local,
                watcher: crate::config::WatcherMode::Off,
                poll_interval_secs: 300,
            }],
            config: crate::config::Config::default(),
            local_roots: vec![root.to_string_lossy().to_string()],
            webauthn: None,
            auth_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            import_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_cache: std::sync::Arc::clone(&cache),
        };
        let c = Ctx {
            pool: pool.clone(),
            app: crate::router(state),
        };
        let cookie = user_cookie(&c, "relax-user").await;
        let uid: (String,) =
            sqlx::query_as("SELECT id FROM users WHERE login = 'relax-user'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let uid = uid.0;

        // Warm artifacts for the whole cached set (t0/t1), fingerprinted
        // the way the serving path computes them.
        let local_roots = vec![root.to_string_lossy().to_string()];
        for t in ["t0", "t1"] {
            let by_track =
                crate::dedupe::sources_for_tracks(&pool, &[t.to_string()], &local_roots).await;
            let chosen = crate::dedupe::preferred_source(by_track.get(t).unwrap()).unwrap();
            let version = crate::stream::source_version(chosen);
            crate::warmcache::insert_artifact(
                &pool,
                &crate::warmcache::ArtifactRow {
                    cache_key: format!("{t}-192-{version}"),
                    track_id: t.to_string(),
                    quality: 192,
                    source_version: version,
                    size_bytes: 10,
                    path: format!("/cache/{t}.ogg"),
                    warmed_at: crate::auth::now_ms_public(),
                    last_served_at: None,
                },
            )
            .await
            .unwrap();
        }

        // Exhaustion history: every variety window covers t0/t1 —
        // recently selected (pick windows + artist cooldowns on artist A)
        // and played today (days window).
        crate::repo::append_selection(&pool, &uid, "t0", &["test".to_string()])
            .await
            .unwrap();
        crate::repo::append_selection(&pool, &uid, "t1", &["test".to_string()])
            .await
            .unwrap();
        for t in ["t0", "t1"] {
            crate::repo::record_play(
                &pool,
                &uid,
                &crate::repo::PlayRecord {
                    track_id: t.to_string(),
                    kind: "completed",
                    position_ms: None,
                    duration_ms: None,
                    event_ts: now(),
                    source: "client",
                    import_job_id: None,
                    id: None,
                },
            )
            .await
            .unwrap();
        }

        crate::indexer::set_health_for_test(&root, crate::indexer::RootHealth::Degraded);

        let q = get_queue(&c, &cookie).await;
        assert_eq!(q["degraded"], true);
        let depth = q["queueDepth"].as_i64().unwrap_or(0);
        assert!(
            depth >= 1,
            "degraded refill must pick from the cached set despite the exhaustion history: {q}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn degraded_root_plans_from_the_cached_set() {
        // Change: degraded-mode-caching task 5.1 — e2e with a simulated
        // degraded root: picks are cache-only, stale upcoming entries
        // get replaced, and an empty cached set yields the explicit
        // degraded state instead of retry loops.
        //
        // Catalog: 20 SQL-only tracks (the ctx() pattern) — the radio
        // strategy hard-excludes tracks inside the recent-selection
        // window, so a small catalog exhausts to zero picks after one
        // pass; 20 keeps every phase's arithmetic honest. No source
        // files exist, so head pre-warm (task 3.2) skips them
        // (unreachable) and no background job can perturb the test;
        // playable-now reads catalog + registry state only anyway.
        let dir = std::env::temp_dir().join(format!("locast-degraded-{}", uuid::Uuid::new_v4()));
        let root = dir.join("music");
        std::fs::create_dir_all(&root).unwrap();
        let pool = crate::db::connect(dir.join("q.db").to_str().unwrap())
            .await
            .unwrap();
        for i in 0..20 {
            sqlx::query(
                "INSERT INTO logical_tracks (id, artist, album, title, genre, year, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, 'Rock', 2020, 0, 0)",
            )
            .bind(format!("t{i}"))
            .bind(format!("A{i}"))
            .bind(format!("Al{i}"))
            .bind(format!("Ti{i}"))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO file_sources (id, track_id, root_path, rel_path, format, \
                 encoding, bitrate, size_bytes, mtime, fingerprint, duration_ms, added_at) \
                 VALUES (?, ?, ?, ?, 'flac', 'flac', 0, 1000, 0, NULL, 60000, ?)",
            )
            .bind(format!("s{i}"))
            .bind(format!("t{i}"))
            .bind(root.to_string_lossy().to_string())
            .bind(format!("f{i}.flac"))
            .bind(now() - 5 * 86_400_000)
            .execute(&pool)
            .await
            .unwrap();
        }
        let cache = std::sync::Arc::new(
            crate::stream::StreamCache::new(&dir.join("cache"), 64 * 1024 * 1024, 2, "opus", "ogg", 600)
                .unwrap(),
        );
        let state = crate::AppState {
            pool: pool.clone(),
            roots: vec![crate::config::RootConfig {
                path: root.clone(),
                kind: crate::config::RootKind::Local,
                watcher: crate::config::WatcherMode::Off,
                poll_interval_secs: 300,
            }],
            config: crate::config::Config::default(),
            local_roots: vec![root.to_string_lossy().to_string()],
            webauthn: None,
            auth_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            import_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_cache: std::sync::Arc::clone(&cache),
        };
        let c = Ctx {
            pool: pool.clone(),
            app: crate::router(state),
        };
        let cookie = user_cookie(&c, "degraded-user").await;

        // Cold start: twelve upcoming (queue_depth) + now playing.
        let q1 = get_queue(&c, &cookie).await;
        assert_eq!(q1["queueDepth"], 12);
        assert_eq!(q1["degraded"], false);

        // Warm artifacts for t0/t1 at the default rung, fingerprinted
        // exactly the way the serving path computes them.
        let local_roots = vec![root.to_string_lossy().to_string()];
        for t in ["t0", "t1"] {
            let by_track =
                crate::dedupe::sources_for_tracks(&pool, &[t.to_string()], &local_roots).await;
            let chosen = crate::dedupe::preferred_source(by_track.get(t).unwrap()).unwrap();
            let version = crate::stream::source_version(chosen);
            crate::warmcache::insert_artifact(
                &pool,
                &crate::warmcache::ArtifactRow {
                    cache_key: format!("{t}-192-{version}"),
                    track_id: t.to_string(),
                    quality: 192,
                    source_version: version,
                    size_bytes: 10,
                    path: format!("/cache/{t}.ogg"),
                    warmed_at: crate::auth::now_ms_public(),
                    last_served_at: None,
                },
            )
            .await
            .unwrap();
        }

        // Simulate the outage: the root's health state machine flips.
        crate::indexer::set_health_for_test(&root, crate::indexer::RootHealth::Degraded);

        // A skip triggers refill: unplayable upcoming entries are
        // replaced, new picks are cache-only, the flag surfaces.
        let skipped = q1["upcoming"][0]["trackId"].as_str().unwrap().to_string();
        let (status, _) = request(
            &c,
            "POST",
            "/api/me/feedback",
            Some(&cookie),
            Some(serde_json::json!({
                "eventId": uuid::Uuid::new_v4().to_string(),
                "clientTimestamp": now(),
                "trackId": skipped,
                "type": "skip",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let q2 = get_queue(&c, &cookie).await;
        assert_eq!(q2["degraded"], true);
        let upcoming: Vec<String> = q2["upcoming"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["trackId"].as_str().unwrap().to_string())
            .collect();
        assert!(
            upcoming.iter().all(|t| t == "t0" || t == "t1"),
            "cache-only picks: {upcoming:?}"
        );
        // Head stable: now-playing survives the degradation (Decision 6).
        assert_eq!(
            q2["nowPlaying"]["trackId"], q1["nowPlaying"]["trackId"],
            "head stable while playing"
        );

        // Empty cached set: artifacts drop; the next refill leaves only
        // the stable head and the queue reports the explicit
        // degraded/empty state — a well-formed 200 with the flag set,
        // not a retry loop.
        sqlx::query("DELETE FROM cache_artifacts")
            .execute(&pool)
            .await
            .unwrap();
        let head = q2["nowPlaying"]["trackId"].as_str().unwrap().to_string();
        let next_up = q2["upcoming"][0]["trackId"].as_str().unwrap().to_string();
        let (status, _) = request(
            &c,
            "POST",
            "/api/me/feedback",
            Some(&cookie),
            Some(serde_json::json!({
                "eventId": uuid::Uuid::new_v4().to_string(),
                "clientTimestamp": now(),
                "trackId": next_up,
                "type": "skip",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let q3 = get_queue(&c, &cookie).await;
        assert_eq!(q3["queueDepth"], 0, "no playable picks remain");
        assert_eq!(q3["degraded"], true, "explicit degraded state");
        assert_eq!(q3["nowPlaying"]["trackId"], head, "head still stable");

        // Recovery: the root is healthy again — the next advance refills
        // from the full catalog (Decision 6: the queue re-widens).
        crate::indexer::set_health_for_test(&root, crate::indexer::RootHealth::Ok);
        let (status, _) = request(
            &c,
            "POST",
            "/api/me/queue/advance",
            Some(&cookie),
            Some(serde_json::json!({
                "eventId": uuid::Uuid::new_v4().to_string(),
                "clientTimestamp": now(),
                "trackId": head,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let q4 = get_queue(&c, &cookie).await;
        assert_eq!(q4["degraded"], false);
        assert!(
            q4["queueDepth"].as_u64().unwrap() >= 1,
            "refilled from the full catalog"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
