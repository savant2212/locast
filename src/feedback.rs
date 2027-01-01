//! `POST /api/me/feedback` — feedback event recording (design.md Decision
//! 14). Pinned payload:
//!
//! ```text
//! { eventId: uuid, clientTimestamp: epoch-ms, trackId,
//!   type: "like"|"dislike"|"like_removed"|"dislike_removed"|"skip"|"partial",
//!   listenedPositionMs?: int, durationMs?: int, pickReason?: string[] }
//! ```
//!
//! Recording matrix (design.md Decisions 3 + 14):
//! - `like` / `dislike` / removals → a `feedback_events` row only (not a
//!   playback outcome).
//! - `skip` → a `feedback_events` row carrying the skip context
//!   (`listenedPositionMs` / `durationMs`) **and** a `play_history` row
//!   (`kind = 'skip'`): a skip is a playback outcome and counts for the
//!   recent-repeat side (Decision 3: `play_history` vs `selection_events`).
//! - `partial` → a `feedback_events` row (the event record: UUID dedupe,
//!   client + receipt timestamps, `pickReason` set) **and** a `play_history`
//!   row (`kind = 'partial'`, listened position). It contributes **no
//!   preference signal** — neither completed-play positive nor skip negative
//!   — and counts only for the recent-repeat "played within 3 days" side.
//!
//! Every event is scoped to the session user and deduped by the client event
//! UUID (replays are idempotent no-ops). Feedback for tombstoned (merged)
//! track ids is remapped to the merge target, following the chain, so
//! late-arriving offline events never dangle (Decision 3 / task 2.4 merge
//! semantics). All responses are `no-store` (Decision 9).

use axum::extract::State;
use axum::http::header::CACHE_CONTROL;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::repo::{self, FeedbackEvent, PlayRecord};
use crate::session::AuthUser;

/// The pinned `type` enum (Decision 14 payload + schema CHECK).
const TYPES: [&str; 6] = [
    "like",
    "dislike",
    "like_removed",
    "dislike_removed",
    "skip",
    "partial",
];

/// Maximum tombstone-chain hops followed when resolving a track id (merges
/// cannot re-tombstone an active target, so chains terminate; the guard is
/// belt-and-braces against corrupt data).
const MAX_TOMBSTONE_HOPS: usize = 32;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackBody {
    event_id: String,
    client_timestamp: i64,
    track_id: String,
    #[serde(rename = "type")]
    event_type: String,
    listened_position_ms: Option<i64>,
    duration_ms: Option<i64>,
    pick_reason: Option<Vec<String>>,
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(CACHE_CONTROL, "no-store".parse().unwrap());
    res
}

fn error(status: StatusCode, message: &str) -> Response {
    no_store((status, Json(serde_json::json!({ "error": message }))).into_response())
}

/// Resolve `track_id` to the active logical track it belongs to. Unknown ids
/// resolve to `None`; tombstoned ids follow `merged_into_id` to the target
/// (chains possible: A→B merged, later B→C).
async fn resolve_track(pool: &SqlitePool, track_id: &str) -> anyhow::Result<Option<String>> {
    let mut current = track_id.to_string();
    for _ in 0..MAX_TOMBSTONE_HOPS {
        let row: Option<(Option<String>,)> = sqlx::query_as(
            "SELECT merged_into_id FROM logical_tracks WHERE id = ?",
        )
        .bind(&current)
        .fetch_optional(pool)
        .await?;
        match row {
            None => return Ok(None),
            Some((None,)) => return Ok(Some(current)),
            Some((Some(next),)) => current = next,
        }
    }
    anyhow::bail!("tombstone chain too deep for track {track_id}");
}

enum FeedbackError {
    BadRequest(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for FeedbackError {
    fn from(e: anyhow::Error) -> Self {
        FeedbackError::Internal(e)
    }
}

impl From<sqlx::Error> for FeedbackError {
    fn from(e: sqlx::Error) -> Self {
        FeedbackError::Internal(e.into())
    }
}

async fn handle(
    pool: &SqlitePool,
    user_id: &str,
    body: FeedbackBody,
) -> Result<(bool, String), FeedbackError> {
    if uuid::Uuid::parse_str(&body.event_id).is_err() {
        return Err(FeedbackError::BadRequest(
            "eventId must be a UUID".into(),
        ));
    }
    if !TYPES.contains(&body.event_type.as_str()) {
        return Err(FeedbackError::BadRequest(format!(
            "type must be one of {}",
            TYPES.join("|")
        )));
    }
    let track_id = match resolve_track(pool, &body.track_id).await? {
        Some(t) => t,
        None => {
            return Err(FeedbackError::BadRequest(format!(
                "unknown trackId {}",
                body.track_id
            )))
        }
    };

    let ev = FeedbackEvent {
        event_id: body.event_id.clone(),
        track_id: track_id.clone(),
        event_type: body.event_type.clone(),
        listened_position_ms: body.listened_position_ms,
        duration_ms: body.duration_ms,
        pick_reason: body.pick_reason.clone().unwrap_or_default(),
        client_ts: body.client_timestamp,
        source: "client",
        import_job_id: None,
    };

    match body.event_type.as_str() {
        // Not a playback outcome: the feedback row is the whole record.
        "like" | "dislike" | "like_removed" | "dislike_removed" => {
            let recorded = repo::record_feedback(pool, user_id, &ev).await?;
            Ok((recorded, track_id))
        }
        // Skip and partial are playback outcomes: the feedback record (event
        // UUID dedupe governs both) and the play-history row are one atomic
        // event — write both or neither (Decision 2 ACID).
        "skip" | "partial" => {
            let play = PlayRecord {
                track_id: track_id.clone(),
                // Schema CHECK: play_history kind is completed|partial|skip.
                kind: if body.event_type == "skip" {
                    "skip"
                } else {
                    "partial"
                },
                position_ms: body.listened_position_ms,
                duration_ms: body.duration_ms,
                event_ts: body.client_timestamp,
                source: "client",
                import_job_id: None,
                // The client event UUID doubles as the play row id, so a
                // replayed event cannot produce a second playback outcome.
                id: Some(body.event_id.clone()),
            };
            let mut tx = pool.begin().await?;
            let recorded = repo::record_feedback(&mut *tx, user_id, &ev).await?;
            if recorded {
                repo::record_play(&mut *tx, user_id, &play).await?;
            }
            tx.commit().await?;
            Ok((recorded, track_id))
        }
        _ => unreachable!("type validated above"),
    }
}

/// `POST /api/me/feedback` — session-user scoped, UUID-deduped.
pub async fn feedback_handler(
    State(state): State<crate::AppState>,
    user: AuthUser,
    Json(body): Json<FeedbackBody>,
) -> Response {
    // Captured before `body` moves into `handle` (queue-hook dispatch).
    let body_event_type = body.event_type.clone();
    match handle(&state.pool, &user.0.id, body).await {
        Ok((recorded, track_id)) => {
            // Feedback that changes upcoming entries mutates the queue:
            // head stable, evict affected, recompute tail (Decision 6).
            // The hooks are idempotent, so deduped replays may call them
            // again safely. Errors are logged, not fatal: the feedback is
            // recorded and the queue self-heals on the next read.
            let cfg = &state.config.sequencer;
            let planning = crate::queue::PlanningCtx::from_state(&state);
            match body_event_type.as_str() {
                "skip" => {
                    if let Err(e) =
                        crate::queue::on_skip(&state.pool, &user.0.id, &track_id, cfg, &planning)
                            .await
                    {
                        tracing::error!(error = %e, "queue feedback hook failed");
                    }
                    // Eviction + refill may have shifted the head.
                    crate::queue::prewarm_head(state.clone(), &user.0.id);
                }
                "dislike" => {
                    if let Err(e) =
                        crate::queue::on_dislike(&state.pool, &user.0.id, &track_id, cfg, &planning)
                            .await
                    {
                        tracing::error!(error = %e, "queue feedback hook failed");
                    }
                    // Upcoming eviction + refill may have shifted the head.
                    crate::queue::prewarm_head(state.clone(), &user.0.id);
                }
                _ => {}
            }
            no_store(
                Json(serde_json::json!({ "recorded": recorded })).into_response(),
            )
        }
        Err(FeedbackError::BadRequest(msg)) => error(StatusCode::BAD_REQUEST, &msg),
        Err(FeedbackError::Internal(e)) => {
            tracing::error!(error = %e, "feedback recording failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "feedback recording failed",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    struct Ctx {
        pool: SqlitePool,
        app: axum::Router,
    }

    async fn ctx() -> Ctx {
        let dir = std::env::temp_dir().join(format!("locast-fb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("f.db").to_str().unwrap())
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
        // Two shared-catalog tracks for the scoping/remap tests.
        for id in ["track-1", "track-2"] {
            sqlx::query(
                "INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) \
                 VALUES (?, 'A', 'B', 'C', 0, 0)",
            )
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        }
        Ctx { pool, app }
    }

    async fn user_and_cookie(c: &Ctx, login: &str) -> (String, String) {
        let user_id = crate::auth::create_user(&c.pool, login, "user").await.unwrap();
        let cookie =
            crate::session::create_session(&c.pool, &user_id, 30, 5).await.unwrap();
        (user_id, cookie)
    }

    async fn post_feedback(
        c: &Ctx,
        cookie: Option<&str>,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/api/me/feedback")
            .header("content-type", "application/json");
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", format!("locast_session={cookie}"));
        }
        let req = builder.body(Body::from(body.to_string())).unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let no_store = res
            .headers()
            .get("cache-control")
            .map(|v| v == "no-store")
            .unwrap_or(false);
        assert!(no_store, "feedback responses must be no-store");
        let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, value)
    }

    fn body(event_id: &str, track_id: &str, event_type: &str) -> serde_json::Value {
        serde_json::json!({
            "eventId": event_id,
            "clientTimestamp": 1_700_000_000_000i64,
            "trackId": track_id,
            "type": event_type,
        })
    }

    #[tokio::test]
    async fn like_persists_scoped_to_acting_user() {
        let c = ctx().await;
        let (alice, alice_cookie) = user_and_cookie(&c, "alice").await;
        let (_bob, _bob_cookie) = user_and_cookie(&c, "bob").await;

        let mut payload = body(&uuid::Uuid::new_v4().to_string(), "track-1", "like");
        payload["pickReason"] = serde_json::json!(["familiar"]);
        let (status, value) = post_feedback(&c, Some(&alice_cookie), payload).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["recorded"], serde_json::json!(true));

        // Alice's feedback is visible to Alice …
        let a = repo::feedback_events(&c.pool, &alice, None).await.unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].event_type, "like");
        assert_eq!(a[0].track_id, "track-1");
        assert_eq!(a[0].pick_reason, vec!["familiar".to_string()]);
        assert_eq!(a[0].client_ts, 1_700_000_000_000);
        // … and to nobody else (task 3.3 scoping holds through the API).
        let bob = user_id_of(&c, "bob").await;
        assert!(repo::feedback_events(&c.pool, &bob, None)
            .await
            .unwrap()
            .is_empty());
    }

    async fn user_id_of(c: &Ctx, login: &str) -> String {
        sqlx::query_as::<_, (String,)>("SELECT id FROM users WHERE login = ?")
            .bind(login)
            .fetch_one(&c.pool)
            .await
            .unwrap()
            .0
    }

    #[tokio::test]
    async fn dedupe_by_event_uuid_is_idempotent() {
        let c = ctx().await;
        let (_alice, cookie) = user_and_cookie(&c, "alice").await;
        let event_id = uuid::Uuid::new_v4().to_string();

        let (status, value) =
            post_feedback(&c, Some(&cookie), body(&event_id, "track-1", "like")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["recorded"], serde_json::json!(true));

        // Replay (offline sync retry): success, but nothing recorded twice.
        let (status, value) =
            post_feedback(&c, Some(&cookie), body(&event_id, "track-1", "like")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["recorded"], serde_json::json!(false));

        let alice = user_id_of(&c, "alice").await;
        assert_eq!(repo::feedback_events(&c.pool, &alice, None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn skip_records_context_and_playback_outcome() {
        let c = ctx().await;
        let (alice, cookie) = user_and_cookie(&c, "alice").await;
        let mut payload = body(&uuid::Uuid::new_v4().to_string(), "track-1", "skip");
        payload["listenedPositionMs"] = serde_json::json!(5_000);
        payload["durationMs"] = serde_json::json!(60_000);
        payload["pickReason"] = serde_json::json!(["discovery"]);
        let (status, _) = post_feedback(&c, Some(&cookie), payload).await;
        assert_eq!(status, StatusCode::OK);

        // Feedback row carries the skip context + pick reason.
        let rows = repo::feedback_events(&c.pool, &alice, Some("track-1"))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].event_type, "skip");
        assert_eq!(rows[0].listened_position_ms, Some(5_000));
        assert_eq!(rows[0].duration_ms, Some(60_000));
        assert_eq!(rows[0].pick_reason, vec!["discovery".to_string()]);

        // … and the playback outcome lands in play_history (recent-repeat
        // side, Decision 3) with the same position.
        let plays: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT kind, position_ms FROM play_history WHERE user_id = ? ORDER BY event_ts",
        )
        .bind(&alice)
        .fetch_all(&c.pool)
        .await
        .unwrap();
        assert_eq!(plays.len(), 1);
        assert_eq!(plays[0], ("skip".to_string(), Some(5_000)));
    }

    #[tokio::test]
    async fn partial_records_outcome_without_preference_signal() {
        let c = ctx().await;
        let (alice, cookie) = user_and_cookie(&c, "alice").await;
        let mut payload = body(&uuid::Uuid::new_v4().to_string(), "track-1", "partial");
        payload["listenedPositionMs"] = serde_json::json!(12_000);
        payload["durationMs"] = serde_json::json!(60_000);
        let (status, _) = post_feedback(&c, Some(&cookie), payload).await;
        assert_eq!(status, StatusCode::OK);

        // The abandoned listen is recorded in play_history with its position
        // (recent-repeat side; design.md Decision 3).
        let plays: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT kind, position_ms FROM play_history WHERE user_id = ?",
        )
        .bind(&alice)
        .fetch_all(&c.pool)
        .await
        .unwrap();
        assert_eq!(plays, vec![("partial".to_string(), Some(12_000))]);

        // No preference signal: no like/dislike/skip feedback rows and no
        // completed/skip playback outcomes — only the partial event record.
        let rows = repo::feedback_events(&c.pool, &alice, None).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].event_type, "partial");
        let kinds: Vec<(String,)> =
            sqlx::query_as("SELECT kind FROM play_history WHERE user_id = ? AND kind != 'partial'")
                .bind(&alice)
                .fetch_all(&c.pool)
                .await
                .unwrap();
        assert!(kinds.is_empty(), "partial must create no signal");
    }

    #[tokio::test]
    async fn tombstoned_track_ids_are_remapped_to_the_merge_target() {
        let c = ctx().await;
        let (alice, cookie) = user_and_cookie(&c, "alice").await;
        // track-2 (active) absorbs a tombstoned id, which itself absorbs a
        // second tombstoned id (chain resolution).
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) \
             VALUES ('mid', 'A', 'B', 'C', 0, 0)",
        )
        .execute(&c.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE logical_tracks SET merged_into_id = 'track-2' WHERE id = 'mid'")
            .execute(&c.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) \
             VALUES ('old', 'A', 'B', 'C', 0, 0)",
        )
        .execute(&c.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE logical_tracks SET merged_into_id = 'mid' WHERE id = 'old'")
            .execute(&c.pool)
            .await
            .unwrap();

        // Direct tombstone …
        let (status, _) = post_feedback(
            &c,
            Some(&cookie),
            body(&uuid::Uuid::new_v4().to_string(), "mid", "like"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // … and a chained tombstone both land on the active target.
        let (status, _) = post_feedback(
            &c,
            Some(&cookie),
            body(&uuid::Uuid::new_v4().to_string(), "old", "like"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let rows = repo::feedback_events(&c.pool, &alice, None).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.track_id == "track-2"));
    }

    #[tokio::test]
    async fn validation_and_auth_rejections() {
        let c = ctx().await;
        let (_alice, cookie) = user_and_cookie(&c, "alice").await;

        // Unauthenticated: 401, nothing recorded.
        let (status, _) =
            post_feedback(&c, None, body(&uuid::Uuid::new_v4().to_string(), "track-1", "like"))
                .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Malformed event UUID.
        let (status, value) =
            post_feedback(&c, Some(&cookie), body("not-a-uuid", "track-1", "like")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(value["error"].is_string());

        // Unknown type.
        let (status, _) =
            post_feedback(&c, Some(&cookie), body(&uuid::Uuid::new_v4().to_string(), "track-1", "love")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Unknown track.
        let (status, _) = post_feedback(
            &c,
            Some(&cookie),
            body(&uuid::Uuid::new_v4().to_string(), "no-such-track", "like"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Nothing was recorded by any rejected attempt.
        let alice = user_id_of(&c, "alice").await;
        assert!(repo::feedback_events(&c.pool, &alice, None)
            .await
            .unwrap()
            .is_empty());
    }
}