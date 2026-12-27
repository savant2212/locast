//! Per-user state data access (design.md Decision 14): every feedback,
//! selection-log, play-history, and queue read/write goes through these
//! repository functions, which are scoped to the acting user's id — there
//! are deliberately no unscoped accessors for per-user state, so user A's
//! actions can never read or affect user B's (task 3.3). The shared catalog
//! and MusicBrainz cache live in other modules; this module is the per-user
//! boundary used by the feedback API (4.1), the sequencer (4.2), and the
//! queue service (4.3).
//!
//! Timestamps are epoch millis. `pick_reason` sets are stored as JSON arrays.
//!
//! The API/sequencer consumers of this boundary land with tasks 4.1–4.3, so
//! some items are not yet constructed; the scoped boundary itself exists now.
#![allow(dead_code)]

use anyhow::Context;
use sqlx::{Row, SqlitePool};

/// A client feedback event per the pinned payload shape (Decision 14):
/// client-generated event UUID + client timestamp, scoped to the user.
#[derive(Debug, Clone)]
pub struct FeedbackEvent {
    pub event_id: String,
    pub track_id: String,
    /// like | dislike | like_removed | dislike_removed | skip | partial
    pub event_type: String,
    pub listened_position_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub pick_reason: Vec<String>,
    pub client_ts: i64,
    /// client | import
    pub source: &'static str,
    pub import_job_id: Option<String>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn to_json(v: &[String]) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string())
}

fn from_json(v: &str) -> Vec<String> {
    serde_json::from_str(v).unwrap_or_default()
}

pub(crate) fn pick_reason(row: &sqlx::sqlite::SqliteRow, column: &str) -> Vec<String> {
    row.try_get::<String, _>(column)
        .map(|v| from_json(&v))
        .unwrap_or_default()
}

/// Insert a feedback event scoped to `user_id`. Dedupes by the client event
/// UUID (primary key): returns `false` when the event was already recorded.
/// Accepts a pool reference or an open transaction (skip/partial events pair
/// this write with a `play_history` row atomically).
pub async fn record_feedback<'e, E>(
    executor: E,
    user_id: &str,
    ev: &FeedbackEvent,
) -> anyhow::Result<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    // Dedupe by the client event UUID (design.md Decision 14): the PK makes
    // a replayed event a no-op rather than an error.
    let res = sqlx::query(
        "INSERT INTO feedback_events (id, user_id, track_id, type, listened_position_ms, \
         duration_ms, pick_reason, source, import_job_id, client_ts, received_ts) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(&ev.event_id)
    .bind(user_id)
    .bind(&ev.track_id)
    .bind(&ev.event_type)
    .bind(ev.listened_position_ms)
    .bind(ev.duration_ms)
    .bind(to_json(&ev.pick_reason))
    .bind(ev.source)
    .bind(&ev.import_job_id)
    .bind(ev.client_ts)
    .bind(now_ms())
    .execute(executor)
    .await
    .context("record_feedback")?;
    Ok(res.rows_affected() > 0)
}

/// One stored feedback row (scoped query result).
#[derive(Debug, Clone)]
pub struct FeedbackRow {
    pub event_id: String,
    pub track_id: String,
    pub event_type: String,
    pub listened_position_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub pick_reason: Vec<String>,
    pub client_ts: i64,
    pub received_ts: i64,
    pub source: String,
}

fn feedback_row(row: &sqlx::sqlite::SqliteRow) -> FeedbackRow {
    FeedbackRow {
        event_id: row.get("id"),
        track_id: row.get("track_id"),
        event_type: row.get("type"),
        listened_position_ms: row.get("listened_position_ms"),
        duration_ms: row.get("duration_ms"),
        pick_reason: pick_reason(row, "pick_reason"),
        client_ts: row.get("client_ts"),
        received_ts: row.get("received_ts"),
        source: row.get("source"),
    }
}

/// The acting user's feedback events, ordered by client timestamp (receipt
/// time breaks ties) — newest last. Optionally filtered to one track.
pub async fn feedback_events(
    pool: &SqlitePool,
    user_id: &str,
    track_id: Option<&str>,
) -> anyhow::Result<Vec<FeedbackRow>> {
    let rows = match track_id {
        Some(t) => sqlx::query(
            "SELECT id, track_id, type, listened_position_ms, duration_ms, pick_reason, \
             client_ts, received_ts, source FROM feedback_events \
             WHERE user_id = ? AND track_id = ? ORDER BY client_ts, received_ts, id",
        )
        .bind(user_id)
        .bind(t)
        .fetch_all(pool)
        .await,
        None => sqlx::query(
            "SELECT id, track_id, type, listened_position_ms, duration_ms, pick_reason, \
             client_ts, received_ts, source FROM feedback_events \
             WHERE user_id = ? ORDER BY client_ts, received_ts, id",
        )
        .bind(user_id)
        .fetch_all(pool)
        .await,
    }
    .context("feedback_events")?;
    Ok(rows.iter().map(feedback_row).collect())
}

/// One play-history record: completed | partial | skip with positions.
#[derive(Debug, Clone)]
pub struct PlayRecord {
    pub track_id: String,
    /// completed | partial | skip
    pub kind: &'static str,
    pub position_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub event_ts: i64,
    /// client | import
    pub source: &'static str,
    pub import_job_id: Option<String>,
    /// Client-generated dedupe id (optional for native plays).
    pub id: Option<String>,
}

/// Insert a play-history record scoped to `user_id`. Accepts a pool
/// reference or an open transaction (see `record_feedback`).
pub async fn record_play<'e, E>(
    executor: E,
    user_id: &str,
    rec: &PlayRecord,
) -> anyhow::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let id = rec
        .id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    sqlx::query(
        "INSERT INTO play_history (id, user_id, track_id, kind, position_ms, duration_ms, \
         event_ts, source, import_job_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(&rec.track_id)
    .bind(rec.kind)
    .bind(rec.position_ms)
    .bind(rec.duration_ms)
    .bind(rec.event_ts)
    .bind(rec.source)
    .bind(&rec.import_job_id)
    .execute(executor)
    .await
    .context("record_play")?;
    Ok(())
}

/// The acting user's play history at or after `since_ts` (epoch millis),
/// ordered by event timestamp — the recent-repeat window input (4.2).
pub async fn plays_since(
    pool: &SqlitePool,
    user_id: &str,
    since_ts: i64,
) -> anyhow::Result<Vec<(String, String, i64)>> {
    let rows = sqlx::query(
        "SELECT track_id, kind, event_ts FROM play_history \
         WHERE user_id = ? AND event_ts >= ? ORDER BY event_ts, id",
    )
    .bind(user_id)
    .bind(since_ts)
    .fetch_all(pool)
    .await
    .context("plays_since")?;
    Ok(rows
        .iter()
        .map(|r| (r.get("track_id"), r.get("kind"), r.get("event_ts")))
        .collect())
}

/// One playback outcome row with full signal context (kind, positions,
/// provenance) — the sequencer's input for completed-play positives and
/// recent-repeat windows (Decision 6). Skip/partial rows are included; the
/// sequencer reads only `completed` rows for preference signals (skip signals
/// come from the feedback events, which carry the skip context).
#[derive(Debug, Clone)]
pub struct PlayOutcomeRow {
    pub id: String,
    pub track_id: String,
    /// completed | partial | skip
    pub kind: String,
    pub position_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub event_ts: i64,
    /// client | import
    pub source: String,
}

/// The acting user's playback outcomes at or after `since_ts`, ordered by
/// event timestamp then id (UUID tie-break, immune to sync arrival order).
pub async fn play_outcomes(
    pool: &SqlitePool,
    user_id: &str,
    since_ts: i64,
) -> anyhow::Result<Vec<PlayOutcomeRow>> {
    let rows = sqlx::query(
        "SELECT id, track_id, kind, position_ms, duration_ms, event_ts, source \
         FROM play_history WHERE user_id = ? AND event_ts >= ? \
         ORDER BY event_ts, id",
    )
    .bind(user_id)
    .bind(since_ts)
    .fetch_all(pool)
    .await
    .context("play_outcomes")?;
    Ok(rows
        .iter()
        .map(|r| PlayOutcomeRow {
            id: r.get("id"),
            track_id: r.get("track_id"),
            kind: r.get("kind"),
            position_ms: r.get("position_ms"),
            duration_ms: r.get("duration_ms"),
            event_ts: r.get("event_ts"),
            source: r.get("source"),
        })
        .collect())
}

/// Append a pick to the acting user's append-only selection log. Returns the
/// sequence number. Pick-based windows (4.2) read this log — never queue rows.
pub async fn append_selection(
    pool: &SqlitePool,
    user_id: &str,
    track_id: &str,
    pick_reason: &[String],
) -> anyhow::Result<i64> {
    let res = sqlx::query(
        "INSERT INTO selection_events (user_id, track_id, pick_reason, picked_at) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(user_id)
    .bind(track_id)
    .bind(to_json(pick_reason))
    .bind(now_ms())
    .execute(pool)
    .await
    .context("append_selection")?;
    Ok(res.last_insert_rowid())
}

/// One selection-log entry.
#[derive(Debug, Clone)]
pub struct SelectionRow {
    pub seq: i64,
    pub track_id: String,
    pub pick_reason: Vec<String>,
    pub picked_at: i64,
}

/// The acting user's most recent `limit` selection-log entries, oldest first.
pub async fn recent_selections(
    pool: &SqlitePool,
    user_id: &str,
    limit: i64,
) -> anyhow::Result<Vec<SelectionRow>> {
    let rows = sqlx::query(
        "SELECT seq, track_id, pick_reason, picked_at FROM selection_events \
         WHERE user_id = ? ORDER BY seq DESC LIMIT ?",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .context("recent_selections")?;
    let mut out: Vec<SelectionRow> = rows
        .iter()
        .map(|r| SelectionRow {
            seq: r.get("seq"),
            track_id: r.get("track_id"),
            pick_reason: pick_reason(r, "pick_reason"),
            picked_at: r.get("picked_at"),
        })
        .collect();
    out.reverse(); // oldest first
    Ok(out)
}

/// One queue row.
#[derive(Debug, Clone)]
pub struct QueueItem {
    pub id: String,
    pub track_id: String,
    pub position: i64,
    /// upcoming | playing | done
    pub state: String,
    pub pick_reason: Vec<String>,
}

/// The acting user's queue ordered by position (upcoming + now playing).
pub async fn get_queue(pool: &SqlitePool, user_id: &str) -> anyhow::Result<Vec<QueueItem>> {
    let rows = sqlx::query(
        "SELECT id, track_id, position, state, pick_reason FROM queue_items \
         WHERE user_id = ? ORDER BY position",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .context("get_queue")?;
    Ok(rows
        .iter()
        .map(|r| QueueItem {
            id: r.get("id"),
            track_id: r.get("track_id"),
            position: r.get("position"),
            state: r.get("state"),
            pick_reason: pick_reason(r, "pick_reason"),
        })
        .collect())
}

/// Insert a queue row for the acting user at `position`.
pub async fn insert_queue_item(
    pool: &SqlitePool,
    user_id: &str,
    track_id: &str,
    position: i64,
    state: &str,
    pick_reason: &[String],
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO queue_items (id, user_id, track_id, position, state, pick_reason, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(user_id)
    .bind(track_id)
    .bind(position)
    .bind(state)
    .bind(to_json(pick_reason))
    .bind(now_ms())
    .execute(pool)
    .await
    .context("insert_queue_item")?;
    Ok(())
}

/// Delete the acting user's queue rows from `from_position` onward (tail
/// eviction before recompute, Decision 6).
pub async fn delete_queue_tail(
    pool: &SqlitePool,
    user_id: &str,
    from_position: i64,
) -> anyhow::Result<u64> {
    let res = sqlx::query("DELETE FROM queue_items WHERE user_id = ? AND position >= ?")
        .bind(user_id)
        .bind(from_position)
        .execute(pool)
        .await
        .context("delete_queue_tail")?;
    Ok(res.rows_affected())
}

/// The acting user's now-playing row (at most one; the schema enforces it).
pub async fn playing_item(pool: &SqlitePool, user_id: &str) -> anyhow::Result<Option<QueueItem>> {
    playing_item_with(pool, user_id).await
}

fn queue_item_from_row(r: &sqlx::sqlite::SqliteRow) -> QueueItem {
    QueueItem {
        id: r.get("id"),
        track_id: r.get("track_id"),
        position: r.get("position"),
        state: r.get("state"),
        pick_reason: pick_reason(r, "pick_reason"),
    }
}

/// Atomic advance guard: mark the now-playing row for `track_id` done.
/// Returns `false` when `track_id` is not the current now-playing track
/// (stale advance — Decision 14: the client refetches the queue; a second
/// device can never double-advance). Accepts pool or transaction.
pub async fn advance_playing<'e, E>(
    executor: E,
    user_id: &str,
    track_id: &str,
) -> anyhow::Result<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let res = sqlx::query(
        "UPDATE queue_items SET state = 'done' \
         WHERE user_id = ? AND state = 'playing' AND track_id = ?",
    )
    .bind(user_id)
    .bind(track_id)
    .execute(executor)
    .await
    .context("advance_playing")?;
    Ok(res.rows_affected() > 0)
}

/// Delete the acting user's transient done rows (history lives in
/// `play_history`, not the queue). Accepts pool or transaction.
pub async fn delete_done_items<'e, E>(
    executor: E,
    user_id: &str,
) -> anyhow::Result<u64>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let res = sqlx::query("DELETE FROM queue_items WHERE user_id = ? AND state = 'done'")
        .bind(user_id)
        .execute(executor)
        .await
        .context("delete_done_items")?;
    Ok(res.rows_affected())
}

/// Promote the next upcoming row (lowest position) to now-playing. Accepts
/// pool or transaction.
pub async fn promote_next_playing<'e, E>(executor: E, user_id: &str) -> anyhow::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query(
        "UPDATE queue_items SET state = 'playing' \
         WHERE user_id = ? AND position = ( \
           SELECT MIN(position) FROM queue_items \
           WHERE user_id = ? AND state = 'upcoming')",
    )
    .bind(user_id)
    .bind(user_id)
    .execute(executor)
    .await
    .context("promote_next_playing")?;
    Ok(())
}

/// The now-playing row through any executor (pool or transaction).
pub async fn playing_item_with<'e, E>(
    executor: E,
    user_id: &str,
) -> anyhow::Result<Option<QueueItem>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let row = sqlx::query(
        "SELECT id, track_id, position, state, pick_reason FROM queue_items \
         WHERE user_id = ? AND state = 'playing'",
    )
    .bind(user_id)
    .fetch_optional(executor)
    .await
    .context("playing_item")?;
    Ok(row.map(|r| queue_item_from_row(&r)))
}

/// Evict one upcoming row of the acting user (feedback-driven tail
/// recompute, Decision 6: head stays stable). Returns whether a row was
/// removed.
pub async fn evict_upcoming_item(
    pool: &SqlitePool,
    user_id: &str,
    track_id: &str,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "DELETE FROM queue_items WHERE user_id = ? AND track_id = ? AND state = 'upcoming'",
    )
    .bind(user_id)
    .bind(track_id)
    .execute(pool)
    .await
    .context("evict_upcoming_item")?;
    Ok(res.rows_affected() > 0)
}

/// Evict the acting user's row for `track_id` in any state (skip of the
/// now-playing track). Returns whether a row was removed.
pub async fn evict_queue_item(
    pool: &SqlitePool,
    user_id: &str,
    track_id: &str,
) -> anyhow::Result<bool> {
    let res =
        sqlx::query("DELETE FROM queue_items WHERE user_id = ? AND track_id = ?")
            .bind(user_id)
            .bind(track_id)
            .execute(pool)
            .await
            .context("evict_queue_item")?;
    Ok(res.rows_affected() > 0)
}

/// Number of upcoming rows for the acting user.
pub async fn upcoming_count(pool: &SqlitePool, user_id: &str) -> anyhow::Result<i64> {
    let (n,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM queue_items WHERE user_id = ? AND state = 'upcoming'",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .context("upcoming_count")?;
    Ok(n)
}

/// Highest occupied position for the acting user (-1 when empty): the
/// append point for refill.
pub async fn max_queue_position(pool: &SqlitePool, user_id: &str) -> anyhow::Result<i64> {
    let (p,): (Option<i64>,) = sqlx::query_as(
        "SELECT MAX(position) FROM queue_items WHERE user_id = ?",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .context("max_queue_position")?;
    Ok(p.unwrap_or(-1))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> SqlitePool {
        let dir = std::env::temp_dir().join(format!("locast-repo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("r.db").to_str().unwrap())
            .await
            .unwrap();
        // Two users and a shared catalog track.
        for login in ["alice", "bob"] {
            crate::auth::create_user(&pool, login, "user").await.unwrap();
        }
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) \
             VALUES ('track-1', 'A', 'B', 'C', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    async fn user_id(pool: &SqlitePool, login: &str) -> String {
        sqlx::query_as::<_, (String,)>("SELECT id FROM users WHERE login = ?")
            .bind(login)
            .fetch_one(pool)
            .await
            .unwrap()
            .0
    }

    fn ev(event_id: &str, event_type: &str) -> FeedbackEvent {
        FeedbackEvent {
            event_id: event_id.into(),
            track_id: "track-1".into(),
            event_type: event_type.into(),
            listened_position_ms: None,
            duration_ms: Some(60_000),
            pick_reason: vec!["familiar".into()],
            client_ts: 1_000,
            source: "client",
            import_job_id: None,
        }
    }

    #[tokio::test]
    async fn feedback_is_scoped_and_deduped_by_event_uuid() {
        let pool = test_pool().await;
        let alice = user_id(&pool, "alice").await;
        let bob = user_id(&pool, "bob").await;

        assert!(record_feedback(&pool, &alice, &ev("f1", "like"))
            .await
            .unwrap());
        // Same event UUID again → deduped.
        assert!(!record_feedback(&pool, &alice, &ev("f1", "like"))
            .await
            .unwrap());
        record_feedback(&pool, &bob, &ev("f2", "dislike"))
            .await
            .unwrap();

        let a = feedback_events(&pool, &alice, None).await.unwrap();
        let b = feedback_events(&pool, &bob, None).await.unwrap();
        assert_eq!(a.len(), 1, "alice sees only her own event");
        assert_eq!(a[0].event_id, "f1");
        assert_eq!(a[0].pick_reason, vec!["familiar".to_string()]);
        assert_eq!(b.len(), 1, "bob sees only his own event");
        assert_eq!(b[0].event_id, "f2");
        assert_eq!(b[0].event_type, "dislike");

        // Track-scoped query stays user-scoped too.
        assert_eq!(
            feedback_events(&pool, &alice, Some("track-1")).await.unwrap().len(),
            1
        );
        assert_eq!(
            feedback_events(&pool, &alice, Some("other-track")).await.unwrap().len(),
            0
        );
    }

    #[tokio::test]
    async fn play_history_and_selections_are_scoped() {
        let pool = test_pool().await;
        let alice = user_id(&pool, "alice").await;
        let bob = user_id(&pool, "bob").await;

        record_play(
            &pool,
            &alice,
            &PlayRecord {
                track_id: "track-1".into(),
                kind: "completed",
                position_ms: None,
                duration_ms: Some(60_000),
                event_ts: 500,
                source: "client",
                import_job_id: None,
                id: None,
            },
        )
        .await
        .unwrap();
        record_play(
            &pool,
            &bob,
            &PlayRecord {
                track_id: "track-1".into(),
                kind: "skip",
                position_ms: Some(5_000),
                duration_ms: Some(60_000),
                event_ts: 600,
                source: "client",
                import_job_id: None,
                id: None,
            },
        )
        .await
        .unwrap();
        // Imported listen (provenance) for alice.
        record_play(
            &pool,
            &alice,
            &PlayRecord {
                track_id: "track-1".into(),
                kind: "completed",
                position_ms: None,
                duration_ms: Some(60_000),
                event_ts: 400,
                source: "import",
                import_job_id: Some("job-1".into()),
                id: None,
            },
        )
        .await
        .unwrap();

        let a = plays_since(&pool, &alice, 0).await.unwrap();
        let b = plays_since(&pool, &bob, 0).await.unwrap();
        assert_eq!(a.len(), 2, "alice: import + completed, scoped");
        // Ordered by event timestamp (import at 400 before client play at 500).
        assert_eq!((a[0].2, a[1].2), (400, 500));
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].1, "skip");
        // Since-window filter works per user.
        assert_eq!(plays_since(&pool, &alice, 450).await.unwrap().len(), 1);

        // Selection log: append-only, ordered, scoped.
        append_selection(&pool, &alice, "track-1", &["familiar".into()])
            .await
            .unwrap();
        append_selection(&pool, &alice, "track-1", &["discovery".into()])
            .await
            .unwrap();
        append_selection(&pool, &bob, "track-1", &["familiar".into()])
            .await
            .unwrap();
        let sa = recent_selections(&pool, &alice, 10).await.unwrap();
        let sb = recent_selections(&pool, &bob, 10).await.unwrap();
        assert_eq!(sa.len(), 2);
        assert_eq!(sb.len(), 1);
        assert_eq!(sa[0].pick_reason, vec!["familiar".to_string()]);
        assert_eq!(sa[1].pick_reason, vec!["discovery".to_string()]);
        assert!(sa[1].seq > sa[0].seq, "append-only sequence order");
    }

    #[tokio::test]
    async fn queue_state_is_scoped_and_tail_deletable() {
        let pool = test_pool().await;
        let alice = user_id(&pool, "alice").await;
        let bob = user_id(&pool, "bob").await;

        for (user, track, pos) in [
            (&alice, "track-1", 0i64),
            (&alice, "track-1", 1),
            (&bob, "track-1", 0),
        ] {
            insert_queue_item(&pool, user, track, pos, "upcoming", &["familiar".into()])
                .await
                .unwrap();
        }
        let qa = get_queue(&pool, &alice).await.unwrap();
        let qb = get_queue(&pool, &bob).await.unwrap();
        assert_eq!(qa.len(), 2, "alice's queue only");
        assert_eq!(qb.len(), 1, "bob's queue only");
        assert_eq!(qa[0].position, 0);
        assert_eq!(qa[1].position, 1);
        assert_eq!(qa[0].pick_reason, vec!["familiar".to_string()]);

        // Tail eviction only touches the acting user's rows.
        let deleted = delete_queue_tail(&pool, &alice, 1).await.unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(get_queue(&pool, &alice).await.unwrap().len(), 1);
        assert_eq!(get_queue(&pool, &bob).await.unwrap().len(), 1);
    }
}