//! Server-rendered UI fragments for the PWA views (design.md Decision 11,
//! task 6.1): htmx partial swaps for the player page. Everything here is
//! personal data and therefore `no-store` (Decision 9) — the Service Worker
//! only caches the static, user-agnostic app shell (`templates/index.html`).

use askama::Template;
use axum::extract::State;
use axum::http::header::CACHE_CONTROL;
use axum::response::{Html, IntoResponse, Response};
use sqlx::{Row as _, SqlitePool};

use crate::session::AuthUser;

/// One upcoming queue row for the fragment.
struct QueueRow {
    title: String,
    artist: String,
    pick_reasons: Vec<String>,
}

#[derive(Template)]
#[template(path = "queue_fragment.html")]
struct QueueFragment {
    rows: Vec<QueueRow>,
}

/// `GET /ui/queue` — htmx partial: the acting user's upcoming queue with
/// catalog metadata and `pickReason` badges. The player page swaps it into
/// `#queue-list` (body events `queueLoad` / `refreshQueue` drive the fetch);
/// the now-playing track is owned by the TS controller (task 6.1), so only
/// `upcoming` rows are rendered here.
pub async fn queue_fragment(
    State(state): State<crate::AppState>,
    user: AuthUser,
) -> Response {
    let rows = match load_rows(&state.pool, &user.0.id).await {
        Ok(rows) => rows,
        Err(err) => {
            tracing::error!(error = %err, "queue fragment read failed");
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "queue unavailable",
            )
                .into_response();
        }
    };
    let tpl = QueueFragment { rows };
    match tpl.render() {
        Ok(html) => {
            let mut res = Html(html).into_response();
            res.headers_mut()
                .insert(CACHE_CONTROL, "no-store".parse().unwrap());
            res
        }
        Err(err) => {
            tracing::error!(%err, "queue fragment render failed");
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "internal error",
            )
                .into_response()
        }
    }
}

/// Import status fragment (task 9.3): polls `GET /ui/imports/{job_id}`
/// until the job reaches a terminal state; the terminal renders carry no
/// `hx-*` attributes, so htmx polling stops by itself.
#[derive(Template)]
#[template(path = "import_status_fragment.html")]
struct ImportStatusFragment {
    job_id: String,
    state: String,
    total_listens: i64,
    matched: i64,
    taste_only: i64,
    error: String,
}

/// `GET /ui/imports/{job_id}` — htmx partial: the acting user's import
/// job progress/summary. Foreign or unknown job ids render the same
/// neutral "not found" fragment (no existence leak, polling stops).
pub async fn import_status_fragment(
    State(state): State<crate::AppState>,
    user: AuthUser,
    axum::extract::Path(job_id): axum::extract::Path<String>,
) -> Response {
    let row = if uuid::Uuid::parse_str(&job_id).is_ok() {
        sqlx::query_as::<_, (String, i64, i64, i64, Option<String>)>(
            "SELECT state, total_listens, matched, taste_only, error \
             FROM import_jobs WHERE id = ? AND user_id = ?",
        )
        .bind(&job_id)
        .bind(&user.0.id)
        .fetch_optional(&state.pool)
        .await
    } else {
        Ok(None)
    };
    let tpl = match row {
        Ok(Some((job_state, total, matched, taste_only, error))) => ImportStatusFragment {
            job_id,
            state: job_state,
            total_listens: total,
            matched,
            taste_only,
            error: error.unwrap_or_default(),
        },
        Ok(None) => ImportStatusFragment {
            job_id: String::new(),
            state: "missing".to_string(),
            total_listens: 0,
            matched: 0,
            taste_only: 0,
            error: String::new(),
        },
        Err(err) => {
            tracing::error!(error = %err, "import status fragment read failed");
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "import status unavailable",
            )
                .into_response();
        }
    };
    match tpl.render() {
        Ok(html) => {
            let mut res = Html(html).into_response();
            res.headers_mut()
                .insert(CACHE_CONTROL, "no-store".parse().unwrap());
            res
        }
        Err(err) => {
            tracing::error!(%err, "import status fragment render failed");
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "internal error",
            )
                .into_response()
        }
    }
}

/// Upcoming rows joined with logical-track metadata. A merged-away (or
/// otherwise missing) track row degrades to a placeholder title — the
/// merge handler remaps queue references (task 2.4), so this is
/// belt-and-braces for display only.
async fn load_rows(pool: &SqlitePool, user_id: &str) -> anyhow::Result<Vec<QueueRow>> {
    let rows = sqlx::query(
        "SELECT q.pick_reason, t.title, t.artist \
         FROM queue_items q \
         LEFT JOIN logical_tracks t ON t.id = q.track_id \
         WHERE q.user_id = ? AND q.state = 'upcoming' \
         ORDER BY q.position",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| QueueRow {
            title: r
                .try_get::<Option<String>, _>("title")
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Unknown title".to_string()),
            artist: r
                .try_get::<Option<String>, _>("artist")
                .ok()
                .flatten()
                .unwrap_or_default(),
            pick_reasons: crate::repo::pick_reason(r, "pick_reason"),
        })
        .collect())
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
        let dir = std::env::temp_dir().join(format!("locast-ui-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("ui.db").to_str().unwrap())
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
                crate::stream::StreamCache::new(
                    &dir.join("cache"),
                    64 * 1024 * 1024,
                    2,
                    "opus",
                    "ogg",
                    600,
                )
                .unwrap(),
            ),
        };
        let app = crate::router(state);
        Ctx { pool, app }
    }

    async fn user_with_cookie(c: &Ctx, login: &str) -> (String, String) {
        let user_id = crate::auth::create_user(&c.pool, login, "user").await.unwrap();
        let cookie = crate::session::create_session(&c.pool, &user_id, 30, 5)
            .await
            .unwrap();
        (user_id, cookie)
    }

    /// Seed a logical track with display metadata.
    async fn seed_track(c: &Ctx, id: &str, title: &str, artist: &str) {
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, genre, year, \
             created_at, updated_at) VALUES (?, ?, ?, ?, 'Rock', 2020, 0, 0)",
        )
        .bind(id)
        .bind(artist)
        .bind(format!("Album of {title}"))
        .bind(title)
        .execute(&c.pool)
        .await
        .unwrap();
    }

    async fn get_html(c: &Ctx, uri: &str, cookie: Option<&str>) -> (axum::http::StatusCode, String, axum::http::HeaderMap) {
        let mut builder = Request::builder().method("GET").uri(uri);
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", format!("locast_session={cookie}"));
        }
        let req = builder.body(Body::empty()).unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned(), headers)
    }

    #[tokio::test]
    async fn index_shell_renders_login_and_player_views() {
        let c = ctx().await;
        let (status, html, _) = get_html(&c, "/", None).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        // Static, user-agnostic app shell (Decision 11): both views present,
        // TS toggles them; the queue partial is htmx-wired.
        assert!(html.contains("id=\"login-view\""), "login view: {html}");
        assert!(html.contains("id=\"player-view\""), "player view: {html}");
        assert!(html.contains("hx-get=\"/ui/queue\""), "htmx queue partial");
        assert!(html.contains("/static/app.js"), "TS bundle");
        assert!(html.contains("/static/app.css"), "shell styles");
        assert!(html.contains("/static/htmx.min.js"), "htmx");
        // Import panel (task 9.3): upload form + htmx polling target.
        assert!(html.contains("id=\"import-form\""), "import form");
        assert!(html.contains("id=\"import-job\""), "import polling target");
    }

    #[tokio::test]
    async fn static_assets_revalidate_via_no_cache() {
        // Shell assets sit behind the cache-first SW; a heuristically
        // fresh HTTP cache would stale them across deploys, so the
        // server forces revalidation (device-test finding).
        let c = ctx().await;
        let (status, _, headers) = get_html(&c, "/static/app.js", None).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            headers.get("cache-control").map(|v| v.to_str().unwrap()),
            Some("no-cache"),
            "static assets must revalidate"
        );
    }

    #[tokio::test]
    async fn import_status_fragment_lifecycle() {
        let c = ctx().await;
        let (user_id, cookie) = user_with_cookie(&c, "kim").await;
        let (_other, other_cookie) = user_with_cookie(&c, "bob").await;
        let job_id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO import_jobs (id, user_id, state, total_listens, imported, \
             matched, taste_only, error, created_at, updated_at) \
             VALUES (?, ?, 'processing', 0, 0, 0, 0, NULL, 0, 0)",
        )
        .bind(&job_id)
        .bind(&user_id)
        .execute(&c.pool)
        .await
        .unwrap();

        // Processing: the fragment keeps htmx polling itself.
        let (status, html, headers) =
            get_html(&c, &format!("/ui/imports/{job_id}"), Some(&cookie)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(html.contains(&format!("hx-get=\"/ui/imports/{job_id}\"")), "{html}");
        assert!(html.contains("Importing…"));
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");

        // Done: summary with the three reported counts, polling stops.
        sqlx::query(
            "UPDATE import_jobs SET state = 'done', total_listens = 2627, \
             matched = 400, taste_only = 2227 WHERE id = ?",
        )
        .bind(&job_id)
        .execute(&c.pool)
        .await
        .unwrap();
        let (status, html, _) =
            get_html(&c, &format!("/ui/imports/{job_id}"), Some(&cookie)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(
            html.contains("Imported 2627 listens — 400 matched to library, 2227 used for taste only."),
            "{html}"
        );
        assert!(!html.contains("hx-get"), "terminal state stops polling");

        // Failed: clear error, no polling.
        sqlx::query("UPDATE import_jobs SET state = 'failed', error = 'corrupt archive' WHERE id = ?")
            .bind(&job_id)
            .execute(&c.pool)
            .await
            .unwrap();
        let (_, html, _) = get_html(&c, &format!("/ui/imports/{job_id}"), Some(&cookie)).await;
        assert!(html.contains("Import failed: corrupt archive"), "{html}");
        assert!(!html.contains("hx-get"));

        // Another user's job: same neutral fragment (no existence leak).
        let (_, html, _) =
            get_html(&c, &format!("/ui/imports/{job_id}"), Some(&other_cookie)).await;
        assert!(html.contains("Import job not found."), "{html}");
        assert!(!html.contains("corrupt"));

        // Unauthenticated: 401.
        let (status, _, _) = get_html(&c, &format!("/ui/imports/{job_id}"), None).await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn queue_fragment_requires_auth() {
        let c = ctx().await;
        let (status, _, _) = get_html(&c, "/ui/queue", None).await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn queue_fragment_renders_upcoming_with_metadata_and_reasons() {
        let c = ctx().await;
        let (user_id, cookie) = user_with_cookie(&c, "kim").await;
        seed_track(&c, "t0", "Now Track", "Head Artist").await;
        seed_track(&c, "t1", "Up One", "Artist One").await;
        seed_track(&c, "t2", "Up Two", "Artist Two").await;
        crate::repo::insert_queue_item(&c.pool, &user_id, "t0", 1, "playing", &["familiar".into()])
            .await
            .unwrap();
        crate::repo::insert_queue_item(
            &c.pool,
            &user_id,
            "t1",
            2,
            "upcoming",
            &["familiar".into(), "context-shift".into()],
        )
        .await
        .unwrap();
        crate::repo::insert_queue_item(&c.pool, &user_id, "t2", 3, "upcoming", &["discovery".into()])
            .await
            .unwrap();

        let (status, html, headers) = get_html(&c, "/ui/queue", Some(&cookie)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(
            headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("text/html")),
            "html content type"
        );
        assert_eq!(
            headers.get(CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-store"),
            "personal data is never cached (Decision 9)"
        );
        assert!(html.contains("Up One"), "upcoming title: {html}");
        assert!(html.contains("Artist One"), "upcoming artist: {html}");
        assert!(html.contains("context-shift"), "pick reason badge: {html}");
        assert!(html.contains("discovery"), "pick reason badge: {html}");
        // The now-playing row belongs to the TS controller, not the fragment.
        assert!(!html.contains("Now Track"), "playing row excluded: {html}");
    }

    #[tokio::test]
    async fn queue_fragment_empty_state() {
        let c = ctx().await;
        let (_user_id, cookie) = user_with_cookie(&c, "bo").await;
        let (status, html, _) = get_html(&c, "/ui/queue", Some(&cookie)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(html.contains("Queue is empty"), "empty state: {html}");
    }
}