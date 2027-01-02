//! Locast service entry point: Axum server, Askama-rendered PWA shell,
//! static assets (htmx bundle, TS modules, service worker, manifest),
//! SQLite (WAL) storage layer.

mod admin;
mod auth;
mod backup;
mod catalog;
mod config;
mod cuesheet;
mod db;
mod dedupe;
mod enrich;
#[cfg(test)]
mod e2e;
mod feedback;
mod health;
mod imports;
mod indexer;
mod musicbrainz;
mod pathmeta;
mod queue;
mod ratelimit;
mod repo;
mod retention;
mod sequencer;
mod session;
mod stream;
#[cfg(test)]
mod testkit;
mod ui;
mod warmcache;
mod warmset;
mod webauthn;

use std::net::SocketAddr;

use askama::Template;
use axum::{
    Router,
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
};
use sqlx::SqlitePool;
use tower::Layer as _;
use tower_http::services::{ServeDir, ServeFile};
use axum::routing::get_service;

/// Shared request state: DB pool, configured library roots, and validated
/// config (session lifetime, quality defaults, ...), plus the WebAuthn
/// ceremony context and the auth rate limiter.
#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub roots: Vec<config::RootConfig>,
    pub config: config::Config,
    /// Configured local roots as path strings (marks local-vs-NAS file
    /// sources for the preferred-source ordering and admin display).
    pub local_roots: Vec<String>,
    pub webauthn: Option<webauthn::WebauthnContext>,
    pub auth_limiter: std::sync::Arc<ratelimit::RateLimiter>,
    /// Per-user stream rate limiter (Decision 14: 60/min).
    pub stream_limiter: std::sync::Arc<ratelimit::RateLimiter>,
    /// Per-user import rate limiter (Decision 13: 5 imports/hour).
    pub import_limiter: std::sync::Arc<ratelimit::RateLimiter>,
    /// Whole-file transcode cache (Decision 4; task 5.2).
    pub stream_cache: std::sync::Arc<stream::StreamCache>,
}

/// Defense-in-depth origin check on state-changing requests (design.md
/// Decision 9): when an `Origin`/`Referer` is present it must match a pinned
/// origin (webauthn origins + security allowlist). Browsers always send
/// `Origin` on cross-site state-changing requests and `SameSite=Lax` cookies
/// already block cross-site form posts; requests without either header are
/// non-browser clients (CLI/curl) and pass. With nothing pinned (degraded
/// local mode) the check is a no-op.
async fn origin_check(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use axum::http::Method;
    if matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        let headers = request.headers();
        let origin = headers
            .get(axum::http::header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .or_else(|| {
                headers
                    .get(axum::http::header::REFERER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|r| url::Url::parse(r).ok())
                    .map(|u| u.origin().unicode_serialization())
            });
        if let Some(origin) = origin {
            let pinned: Vec<String> = state
                .config
                .webauthn
                .as_ref()
                .map(|w| w.origins.clone())
                .unwrap_or_default()
                .into_iter()
                .chain(state.config.security.origin_allowlist.clone())
                .collect();
            let allowed = pinned.is_empty()
                || pinned
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(&origin));
            if !allowed {
                return (
                    StatusCode::FORBIDDEN,
                    axum::Json(serde_json::json!({ "error": "origin not allowed" })),
                )
                    .into_response();
            }
        }
    }
    next.run(request).await
}

#[derive(Template)]
#[template(path = "index.html")]
struct IndexTemplate;

async fn index() -> Response {
    match IndexTemplate.render() {
        Ok(html) => Html(html).into_response(),
        Err(err) => {
            tracing::error!(%err, "template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

/// Liveness (design.md Migration Plan): the process is up and serving.
/// Dependency health is the readiness surface (`/readyz`), which reports
/// each dependency distinctly.
async fn healthz() -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        axum::Json(serde_json::json!({ "status": "ok" })),
    )
        .into_response()
}

/// Readiness (design.md Migration Plan): DB reachable + migrations
/// applied, ffmpeg/ffprobe present, ≥1 configured root readable,
/// transcode cache dir writable. Every dependency reports distinctly;
/// `no-store`, no secrets in the payload.
async fn readyz(axum::extract::State(state): axum::extract::State<AppState>) -> Response {
    let report = health::Readiness::collect(
        &state.pool,
        &state.roots,
        &state.config.transcode.cache_dir,
    )
    .await;
    let checks = serde_json::Map::from_iter(
        report
            .items()
            .iter()
            .map(|(name, res)| match res {
                Ok(value) => (name.to_string(), serde_json::json!(value)),
                Err(err) => (name.to_string(), serde_json::json!(err)),
            }),
    );
    if report.ok() {
        (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            axum::Json(serde_json::json!({
                "status": "ok",
                "checks": checks,
            })),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CACHE_CONTROL, "no-store")],
            axum::Json(serde_json::json!({
                "status": "error",
                "errors": report.errors(),
                "checks": checks,
            })),
        )
            .into_response()
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        // Service worker and manifest must live at root scope.
        .route("/sw.js", get_service(ServeFile::new("static/sw.js")))
        .route("/manifest.json", get(|| async {
            let body = std::fs::read("static/manifest.json").unwrap_or_default();
            (
                [(header::CONTENT_TYPE, "application/manifest+json")],
                body,
            )
        }))
        // Admin web view (task 2.4; login ceremonies land with task 3.2).
        .route("/admin", get(admin::review_page))
        .route("/admin/catalog", get(admin::catalog_page))
        .route("/admin/catalog/{id}", get(admin::catalog_track_page))
        .route("/admin/metadata", get(admin::metadata_page))
        .route("/admin/enrollment", get(admin::enrollment_page))
        .route("/api/admin/enrollment/issue", post(admin::issue_enrollment_token))
        // Catalog read endpoints for authenticated users (Decision 14).
        .route("/api/catalog/tracks", get(catalog::list_handler))
        .route("/api/catalog/tracks/{track_id}", get(catalog::get_handler))
        // Admin dedupe review API (Decision 14 surface; htmx + JSON).
        .route("/api/admin/dedupe/review", get(admin::review_json))
        .route("/api/admin/dedupe/merge", post(admin::merge_handler))
        .route("/api/admin/dedupe/split", post(admin::split_handler))
        .route("/api/admin/dedupe/override", post(admin::override_handler))
        // Bad-metadata review API (change: metadata-completion; JSON).
        .route(
            "/api/admin/metadata/{track_id}",
            post(admin::metadata_edit_handler),
        )
        // Auth surface (Decision 14): WebAuthn enrollment/login ceremonies,
        // three-factor admin login, logout, identity; enrollment redemption
        // page. Login UI for the PWA lands with task 6.1.
        .route("/enroll", get(webauthn::enroll_page))
        .route(
            "/api/auth/webauthn/register/options",
            post(webauthn::register_options),
        )
        .route(
            "/api/auth/webauthn/register/verify",
            post(webauthn::register_verify),
        )
        .route(
            "/api/auth/webauthn/login/options",
            post(webauthn::login_options),
        )
        .route(
            "/api/auth/webauthn/login/verify",
            post(webauthn::login_verify),
        )
        .route(
            "/api/auth/admin/login/options",
            post(webauthn::admin_login_options),
        )
        .route(
            "/api/auth/admin/login/verify",
            post(webauthn::admin_login_verify),
        )
        .route("/api/auth/logout", post(webauthn::logout))
        .route("/api/me", get(webauthn::me))
        // Feedback event recording (Decision 14 pinned payload; task 4.1).
        .route("/api/me/feedback", post(feedback::feedback_handler))
        // Per-user queue + advance (Decision 14 pinned payloads; task 4.3).
        .route("/api/me/queue", get(queue::get_queue_handler))
        .route("/api/me/queue/advance", post(queue::advance_handler))
        // ListenBrainz history import (Decision 13; task 9.1): multipart
        // ZIP upload spooled under the configured cap; the route body
        // limit is the upload cap + multipart overhead slack so the
        // handler returns its own 413 JSON.
        .route(
            "/api/me/imports/listenbrainz",
            post(imports::upload_handler).layer(axum::extract::DefaultBodyLimit::max(
                (state.config.imports.max_upload_mb.saturating_mul(1024 * 1024) + 1024 * 1024)
                    as usize,
            )),
        )
        .route("/api/me/imports/{job_id}", get(imports::status_handler))
        // Clear/replace imported history (Decision 13; task 9.2).
        .route("/api/me/imports", delete(imports::clear_handler))
        // Server-rendered UI fragments for the PWA views (Decision 11;
        // task 6.1): htmx partial swaps, personal data → no-store.
        .route("/ui/queue", get(ui::queue_fragment))
        // Import job progress/summary partial (Decision 13; task 9.3).
        .route("/ui/imports/{job_id}", get(ui::import_status_fragment))
        // Track streaming (Decision 4; task 5.2).
        .route("/api/stream/{track_id}", get(stream::stream_handler))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            origin_check,
        ))
        .with_state(state)
        .nest_service(
            "/static",
            // Cache-Control: no-cache on shell assets: the cache-first
            // service worker precaches these at install, and a
            // heuristically-fresh HTTP cache entry would otherwise bake
            // a stale bundle into every future SW install (found on the
            // Android device test). ETag revalidation keeps this cheap.
            tower_http::set_header::SetResponseHeaderLayer::overriding(
                axum::http::HeaderName::from_static("cache-control"),
                axum::http::HeaderValue::from_static("no-cache"),
            )
            .layer(ServeDir::new("static")),
        )
        .fallback(|| async { not_found() })
}

/// Server-local CLI dispatch (design.md Decision 10). Returns `Some(exit)`
/// when a CLI command was handled; `None` means "run the server".
/// Human-readable UTC timestamp for the status surface; `never` when the
/// fact was not recorded yet.
fn fmt_opt_datetime(ms: Option<i64>) -> String {
    match ms {
        Some(ms) => chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
            .map(|d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_else(|| "—".to_string()),
        None => "never".to_string(),
    }
}

async fn cli_dispatch(cfg: &config::Config, args: &[String]) -> anyhow::Result<Option<()>> {
    let (cmd, sub, third) = (
        args.get(1).map(String::as_str),
        args.get(2).map(String::as_str),
        args.get(3).map(String::as_str),
    );
    let handled = match (cmd, sub) {
        (Some("rescan"), None | Some("--help")) => {
            let pool = db::connect(&cfg.db_path.display().to_string()).await?;
            if cfg.library_roots.is_empty() {
                println!("no library_roots configured; nothing to scan");
                return Ok(Some(()));
            }
            for report in indexer::scan_all_roots(&pool, &cfg.library_roots, &cfg.enrichment, None).await {
                println!(
                    "added={} updated={} unchanged={} skipped={} errors={}",
                    report.added, report.updated, report.unchanged, report.skipped, report.errors.len()
                );
            }
            true
        }
        (Some("admin"), Some("bootstrap")) => {
            let pool = db::connect(&cfg.db_path.display().to_string()).await?;
            let existing: Option<(String,)> =
                sqlx::query_as("SELECT id FROM users WHERE role = 'admin' LIMIT 1")
                    .fetch_optional(&pool)
                    .await?;
            if existing.is_some() {
                anyhow::bail!("admin already bootstrapped");
            }
            let from_stdin = args.contains(&"--password-stdin".to_string());
            let read_line = || {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                Ok::<String, std::io::Error>(line.trim_end().to_string())
            };
            let password = if from_stdin {
                read_line()?
            } else {
                rpassword::prompt_password("admin password: ")?
            };
            // Confirmation also comes from stdin in non-interactive mode
            // (rpassword requires a TTY).
            let confirm = if from_stdin {
                read_line()?
            } else {
                rpassword::prompt_password("repeat password: ")?
            };
            if password != confirm || password.is_empty() {
                anyhow::bail!("passwords must match and be non-empty");
            }
            let user_id = auth::create_user(&pool, "admin", "admin").await?;
            let hash = auth::hash_password(&password)?;
            sqlx::query(
                "INSERT INTO user_passwords (user_id, password_hash, updated_at) VALUES (?, ?, ?)",
            )
            .bind(&user_id)
            .bind(&hash)
            .bind(chrono::Utc::now().timestamp_millis())
            .execute(&pool)
            .await?;
            let secret = auth::generate_totp_secret();
            sqlx::query("INSERT INTO user_totp (user_id, secret, updated_at) VALUES (?, ?, ?)")
                .bind(&user_id)
                .bind(&secret)
                .bind(chrono::Utc::now().timestamp_millis())
                .execute(&pool)
                .await?;
            let uri = auth::totp_uri(&secret, "admin", "locast");
            println!("TOTP secret: {secret}");
            println!("otpauth URI: {uri}");
            if let Ok(qr) = qrcode::QrCode::new(&uri) {
                println!("{}", qr.to_debug_str('█', ' '));
            }
            let (token, _) = auth::issue_enrollment_token(&pool, &user_id).await?;
            print_enrollment_qr(&enrollment_url(cfg, &token));
            println!(
                "bootstrap state: password+TOTP enrolled; passkey pending \
                 (admin web access enabled only after all three factors)"
            );
            true
        }
        (Some("enrich"), None | Some("--help")) => {
            // Manual enrichment trigger (task 8.2): enqueue unknown /
            // expired MBIDs (and missing similar-artist hints when
            // enabled), then drain the queue in-process under the
            // shared interval budget.
            let pool = db::connect(&cfg.db_path.display().to_string()).await?;
            let client = enrich::HttpMetaClient::new(&cfg.enrichment)?;
            let worker = enrich::Worker::new(pool.clone(), cfg.enrichment.clone(), client);
            let enqueued = enrich::enqueue_unknown_recording_mbids(&pool, &cfg.enrichment).await
                + enrich::enqueue_missing_similar(&pool, &cfg.enrichment).await;
            let stats = worker.run_once().await;
            println!(
                "enqueued={enqueued} batches={} stored={} missed={} hints={} lookups={} quarantined={} deferred={}",
                stats.batches,
                stats.stored,
                stats.missed,
                stats.hints,
                stats.lookups,
                stats.quarantined,
                stats.deferred
            );
            true
        }
        (Some("match"), Some(track_id)) => {
            // MusicBrainz ws/2 fallback (Decision 12 acceptance criteria):
            // search the normalized (artist, title) and auto-bind only a
            // single strong candidate; ambiguous matches need manual
            // mapping.
            let pool = db::connect(&cfg.db_path.display().to_string()).await?;
            let client = musicbrainz::HttpWs2Client::new()?;
            match musicbrainz::resolve_track(&pool, track_id, &client).await? {
                musicbrainz::BindOutcome::Bound(mbid) => {
                    println!("bound {track_id} -> {mbid}")
                }
                musicbrainz::BindOutcome::NoMatch => {
                    println!("no candidate met the acceptance criteria — left unbound")
                }
                musicbrainz::BindOutcome::Ambiguous(candidates) => {
                    println!(
                        "ambiguous ({} strong candidates) — manual mapping needed: {}",
                        candidates.len(),
                        candidates.join(", ")
                    );
                }
            }
            true
        }
        (Some("backup"), None | Some("--help")) => {
            // On-demand snapshot (design.md Migration Plan): online
            // VACUUM INTO + config copy + retention prune.
            let db = std::path::PathBuf::from(&cfg.db_path);
            if !db.is_file() {
                anyhow::bail!(
                    "no database at {} — nothing to back up",
                    db.display()
                );
            }
            let path = backup::snapshot(
                &db,
                &cfg.backup.dir,
                cfg.backup.keep,
                Some(&config::config_path()),
            )
            .await?;
            println!("snapshot: {}", path.display());
            true
        }
        (Some("status"), None | Some("--help")) => {
            // Server-local readiness equivalent (design.md Migration Plan):
            // the same per-dependency checks `/readyz` reports, printed for
            // operators; exits non-zero when not ready.
            let pool = db::connect(&cfg.db_path.display().to_string()).await?;
            let report =
                health::Readiness::collect(&pool, &cfg.library_roots, &cfg.transcode.cache_dir)
                    .await;
            for (name, res) in report.items() {
                match res {
                    Ok(value) => println!("{name}: ok ({value})"),
                    Err(err) => println!("{name}: FAILED — {err}"),
                }
            }
            // Per-root health (change: library-availability-resilience):
            // current reachability probed live — this CLI is a separate
            // process and cannot see the server's in-memory state machine —
            // merged with the persisted scan-fact timestamps. The probe runs
            // off the async executor like the readiness root check (a hung
            // NAS stat must not stall the CLI silently).
            let mut any_root_degraded = false;
            if !cfg.library_roots.is_empty() {
                let roots_for_probe: Vec<std::path::PathBuf> =
                    cfg.library_roots.iter().map(|r| r.path.clone()).collect();
                let reachability: Vec<bool> = tokio::task::spawn_blocking(move || {
                    roots_for_probe
                        .iter()
                        .map(|p| std::fs::read_dir(p).is_ok())
                        .collect()
                })
                .await
                .unwrap_or_default();
                any_root_degraded = reachability.iter().any(|ok| !ok);
                let persisted = indexer::persisted_root_scan_states(&pool).await;
                for (root, reachable) in cfg.library_roots.iter().zip(reachability) {
                    let key = root.path.to_string_lossy().to_string();
                    let (last_ok, last_scan) =
                        persisted.get(&key).copied().unwrap_or((None, None));
                    println!(
                        "root {}: {} (last ok {}, last scan {})",
                        key,
                        if reachable { "ok" } else { "degraded" },
                        fmt_opt_datetime(last_ok),
                        fmt_opt_datetime(last_scan),
                    );
                }
            }
            // Warm-set surface (change: degraded-mode-caching, task 6.2,
            // design Decision 9): coverage, budget, fill activity and the
            // degraded indicator — same separate-process boundary as the
            // per-root lines above.
            for line in warm_set_status_lines(&pool, &cfg, any_root_degraded).await? {
                println!("{line}");
            }
            if report.ok() {
                println!("status: ready");
            } else {
                println!("status: not ready ({} failing check(s))", report.errors().len());
                std::process::exit(1);
            }
            true
        }
        (Some("user"), Some("create")) => {
            let login = third.ok_or_else(|| anyhow::anyhow!("usage: locast user create <login>"))?;
            let pool = db::connect(&cfg.db_path.display().to_string()).await?;
            let user_id = auth::create_user(&pool, login, "user").await?;
            let (token, _) = auth::issue_enrollment_token(&pool, &user_id).await?;
            println!("created {login} ({user_id})");
            print_enrollment_qr(&enrollment_url(cfg, &token));
            true
        }
        (Some("user"), Some("disable")) | (Some("user"), Some("enable")) => {
            let login = third.ok_or_else(|| anyhow::anyhow!("usage: locast user <disable|enable> <login>"))?;
            let pool = db::connect(&cfg.db_path.display().to_string()).await?;
            auth::set_disabled(&pool, login, sub == Some("disable")).await?;
            println!("{login} {}", if sub == Some("disable") { "disabled" } else { "enabled" });
            true
        }
        (Some("token"), Some("issue")) => {
            let login = third.ok_or_else(|| anyhow::anyhow!("usage: locast token issue <login>"))?;
            let pool = db::connect(&cfg.db_path.display().to_string()).await?;
            let user: Option<(String,)> =
                sqlx::query_as("SELECT id FROM users WHERE login = ?")
                    .bind(login)
                    .fetch_optional(&pool)
                    .await?;
            let (user_id, ) = user.ok_or_else(|| anyhow::anyhow!("unknown login {login}"))?;
            let (token, _) = auth::issue_enrollment_token(&pool, &user_id).await?;
            print_enrollment_qr(&enrollment_url(cfg, &token));
            true
        }
        (Some("passkey"), Some("revoke")) => {
            let login =
                third.ok_or_else(|| anyhow::anyhow!("usage: locast passkey revoke <login> <credential-hex>"))?;
            let cred = args
                .get(4)
                .map(String::as_str)
                .ok_or_else(|| anyhow::anyhow!("usage: locast passkey revoke <login> <credential-hex>"))?;
            let pool = db::connect(&cfg.db_path.display().to_string()).await?;
            auth::revoke_passkey(&pool, login, cred).await?;
            println!("revoked passkey {cred} for {login}");
            true
        }
        (Some("session"), Some("create")) => {
            // Bridge until the passkey/three-factor login ships (task 3.2):
            // server-local session creation for the admin web view.
            let login = third.ok_or_else(|| anyhow::anyhow!("usage: locast session create <login>"))?;
            let pool = db::connect(&cfg.db_path.display().to_string()).await?;
            let user: Option<(String,)> =
                sqlx::query_as("SELECT id FROM users WHERE login = ?")
                    .bind(login)
                    .fetch_optional(&pool)
                    .await?;
            let (user_id,) = user.ok_or_else(|| anyhow::anyhow!("unknown login {login}"))?;
            let id = session::create_session(
                &pool,
                &user_id,
                cfg.session.lifetime_days,
                cfg.session.max_concurrent,
            )
            .await?;
            println!("session id: {id}");
            println!("set cookie: {}={id}", session::COOKIE_NAME);
            println!(
                "note: the login flow (task 3.2) sets this cookie automatically \
                 (Secure/HttpOnly/SameSite=Lax); until then set it manually in the browser."
            );
            true
        }
        _ => false,
    };
    Ok(handled.then_some(()))
}

pub(crate) fn enrollment_url(cfg: &config::Config, token: &str) -> String {
    let origin = cfg
        .webauthn
        .as_ref()
        .and_then(|w| w.origins.first())
        .cloned()
        .unwrap_or_else(|| "http://127.0.0.1:8080".to_string());
    format!("{origin}/enroll?token={token}")
}

/// Prints an enrollment URL together with a terminal QR code encoding the
/// same URL (the same block rendering as the TOTP otpauth QR in bootstrap
/// setup); stdout-pipeable to a paper printer.
fn print_enrollment_qr(url: &str) {
    println!("passkey enrollment URL: {url}");
    if let Ok(qr) = qrcode::QrCode::new(url) {
        println!("{}", qr.to_debug_str('█', ' '));
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,locast=debug".into()),
        )
        .init();

    // Config file (locast.toml / LOCAST_CONFIG) is authoritative; env overrides
    // remain as convenience for local runs.
    let cfg = config::load()?;

    // Server-local CLI surface (design.md Decision 10): rescan trigger, admin
    // bootstrap, user lifecycle, enrollment tokens, passkey revocation.
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = cli_dispatch(&cfg, &args).await? {
        return Ok(code);
    }
    if cfg.library_roots.is_empty() {
        tracing::warn!("no library_roots configured — indexing disabled (degraded mode)");
    }
    if cfg.webauthn.is_none() {
        tracing::warn!("no webauthn rp_id/origins configured — auth disabled (degraded mode)");
    }
    let addr: SocketAddr = std::env::var("LOCAST_ADDR")
        .unwrap_or_else(|_| cfg.listen_addr.clone())
        .parse()?;
    let db_path = std::env::var("LOCAST_DB").unwrap_or_else(|_| cfg.db_path.display().to_string());

    let (ffmpeg, ffprobe) = health::check_tools();
    match (&ffmpeg, &ffprobe) {
        (Ok(f), Ok(p)) => tracing::info!(ffmpeg = %f, ffprobe = %p, "external tools ok"),
        _ => tracing::error!(
            ffmpeg = ?ffmpeg.as_ref().err(),
            ffprobe = ?ffprobe.as_ref().err(),
            "external tools missing — audio delivery will fail until installed"
        ),
    }

    // Pre-migration snapshot (design.md Migration Plan): a bad migration
    // stays recoverable by restore. Best effort — a failure is loud but
    // does not block startup.
    let db_file = std::path::PathBuf::from(&db_path);
    if db_file.is_file() {
        match backup::snapshot(
            &db_file,
            &cfg.backup.dir,
            cfg.backup.keep,
            Some(&config::config_path()),
        )
        .await
        {
            Ok(path) => tracing::info!(snapshot = %path.display(), "pre-migration snapshot taken"),
            Err(e) => tracing::error!(error = %e, "pre-migration snapshot failed — continuing"),
        }
    }
    let pool = db::connect(&db_path).await?;
    tracing::info!(%db_path, "sqlite (WAL) ready");
    // Import housekeeping (task 9.1): fail jobs interrupted by the
    // restart, prune stale spool files.
    imports::startup_sweep(&pool, &db_file).await?;
    backup::spawn_scheduler(
        db_file.clone(),
        cfg.backup.clone(),
        config::config_path(),
    );
    // Enrichment worker (task 8.2): one global instance drains the
    // persisted queue; triggers wake it (index/import/CLI/daily sweep).
    let enrich_client = enrich::HttpMetaClient::new(&cfg.enrichment)?;
    let enrich_worker = enrich::Worker::new(pool.clone(), cfg.enrichment.clone(), enrich_client);
    let _enrich_handle = enrich_worker.spawn();

    // Warm-set fill service (change: degraded-mode-caching, Decision 4):
    // built before the startup scan so the scan's discoveries drive the
    // trickle from t=0. Fill runs on the cache's dedicated lane — playback
    // transcodes never wait behind it.
    let local_roots: Vec<String> = cfg
        .library_roots
        .iter()
        .filter(|r| r.kind == config::RootKind::Local)
        .map(|r| r.path.to_string_lossy().to_string())
        .collect();
    let stream_cache = std::sync::Arc::new(
        stream::StreamCache::new(
            &cfg.transcode.cache_dir,
            cfg.transcode.cache_max_mb.saturating_mul(1024 * 1024),
            cfg.transcode.concurrency,
            &cfg.quality.codec,
            &cfg.quality.container,
            cfg.transcode.timeout_secs,
        )
        .map_err(|e| anyhow::anyhow!("transcode cache {}: {e}", cfg.transcode.cache_dir.display()))?
        .with_registry(pool.clone())
        .with_fill_lane(cfg.cache.fill_concurrency.max(1))
        .with_watermark(cfg.cache.watermark_pct)
        .with_disk_reserve(cfg.transcode.disk_reserve_mb.saturating_mul(1024 * 1024))
        .with_freeze_roots(
            cfg.library_roots
                .iter()
                .map(|r| r.path.clone())
                .collect(),
        )
        .with_retention(cfg.cache.clone(), cfg.sequencer.clone()),
    );
    // Registry reconciliation (change: degraded-mode-caching, Decision 2):
    // adopt unregistered artifacts, drop dead rows, sweep orphans.
    stream_cache.reconcile_registry().await;
    // Pressure enforcement on the adopted set (task 4.2): a restart into
    // an over-watermark cache trims by retention score immediately.
    stream_cache.enforce_pressure().await;
    let fill = std::sync::Arc::new(warmset::FillService::new(
        pool.clone(),
        std::sync::Arc::clone(&stream_cache),
        warmset::FillConfig {
            warm_enabled: cfg.cache.warm_enabled,
            backlog_enabled: cfg.cache.backlog_enabled,
            fill_concurrency: cfg.cache.fill_concurrency.max(1),
            fill_rate_limit: cfg.cache.fill_rate_limit,
            default_rung: cfg.quality.default_level,
        },
        local_roots.clone(),
    ));
    fill.spawn();
    // Resumable backlog: the remainder is re-derived from registry +
    // catalog state on every restart (Decision 4).
    fill.enqueue_backlog().await;

    indexer::spawn_startup_scan(
        pool.clone(),
        cfg.library_roots.clone(),
        cfg.enrichment.clone(),
        Some(std::sync::Arc::clone(&fill)),
    );
    let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    indexer::spawn_rescan_scheduler(
        pool.clone(),
        cfg.library_roots.clone(),
        cfg.rescan.schedule_secs,
        shutdown.clone(),
        cfg.enrichment.clone(),
        Some(std::sync::Arc::clone(&fill)),
    );

    let webauthn_ctx = match webauthn::WebauthnContext::build(&cfg) {
        Ok(c) => Some(c),
        Err(err) => {
            tracing::warn!(error = %err, "webauthn unavailable — auth endpoints in degraded mode");
            None
        }
    };
    let auth_limiter = std::sync::Arc::new(ratelimit::RateLimiter::new(
        cfg.security.auth_rate_per_min as usize,
        60,
    ));
    let stream_limiter = std::sync::Arc::new(ratelimit::RateLimiter::new(
        cfg.security.stream_rate_per_min as usize,
        60,
    ));
    let state = AppState {
        pool: pool.clone(),
        roots: cfg.library_roots.clone(),
        config: cfg.clone(),
        local_roots,
        webauthn: webauthn_ctx,
        auth_limiter,
        stream_limiter,
        import_limiter: std::sync::Arc::new(ratelimit::RateLimiter::new(
            cfg.imports.rate_per_hour as usize,
            3600,
        )),
        stream_cache,
    };

    let app = router(state);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "locast listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// Warm-set status lines for `locast status` (change:
/// degraded-mode-caching, task 6.2, design Decision 9): coverage at the
/// default rung, budget usage, fill activity and the degraded-mode
/// indicator. Every input is a **persisted** fact (registry + catalog)
/// or the CLI's own reachability probe — this process cannot see the
/// server's in-memory fill counters, the same boundary the per-root
/// health lines live under. Eviction activity is not persisted; the
/// ranked-eviction path logs each event to the journal instead.
async fn warm_set_status_lines(
    pool: &sqlx::SqlitePool,
    cfg: &config::Config,
    any_root_degraded: bool,
) -> anyhow::Result<Vec<String>> {
    // "Total tracks" uses the fill backlog's own definition (Decision
    // 4): unmerged logical tracks with at least one available source —
    // the set warm fill targets.
    let total: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM logical_tracks t \
         WHERE t.merged_into_id IS NULL \
           AND EXISTS (SELECT 1 FROM track_sources s \
                       WHERE s.track_id = t.id AND s.unavailable_at IS NULL)",
    )
    .fetch_one(pool)
    .await?;
    let total = total.0;
    let rung = cfg.quality.default_level as i64;
    let warm = warmcache::registry_by_track(pool, rung).await?.len() as i64;
    let (artifacts, bytes) = warmcache::stats(pool).await?;
    let day_ms: i64 = 24 * 3600 * 1000;
    let since = warmcache::now_ms() - day_ms;
    let warmed_24h: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM cache_artifacts WHERE warmed_at >= ?",
    )
    .bind(since)
    .fetch_one(pool)
    .await?;
    let warmed_24h = warmed_24h.0;

    let gib = 1024.0 * 1024.0 * 1024.0;
    let mut out = vec![format!(
        "warm set: {warm}/{total} tracks at {rung} kbps — {:.1} GiB of {:.1} GiB budget \
         ({artifacts} artifacts)",
        bytes as f64 / gib,
        cfg.transcode.cache_max_mb as f64 / 1024.0, // MiB → GiB
    )];
    if !cfg.cache.warm_enabled {
        out.push("fill: disabled (warm_enabled = false)".to_string());
    } else {
        let pending = total.saturating_sub(warm);
        let backlog = if cfg.cache.backlog_enabled {
            "on".to_string()
        } else {
            "off".to_string()
        };
        out.push(format!(
            "fill: {} worker(s), rate cap {} — {} warmed in last 24 h, \
             {pending} tracks pending (backlog trickle {backlog})",
            cfg.cache.fill_concurrency.max(1),
            human_bytes(cfg.cache.fill_rate_limit),
            warmed_24h,
        ));
    }
    out.push(format!(
        "degraded mode: {}",
        if any_root_degraded { "yes" } else { "no" }
    ));
    Ok(out)
}

/// Human-readable byte rate ("256 KiB/s", "0" = disabled).
fn human_bytes(n: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    if n == 0 {
        return "off".to_string();
    }
    if n >= MIB {
        format!("{:.1} MiB/s", n as f64 / MIB as f64)
    } else {
        format!("{} KiB/s", n / KIB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_cfg(cache_max_mb: u64) -> config::Config {
        let mut cfg = config::Config::default();
        cfg.library_roots.push(config::RootConfig {
            path: std::path::PathBuf::from("/srv/music"),
            kind: config::RootKind::Local,
            watcher: config::WatcherMode::Native,
            poll_interval_secs: 300,
        });
        cfg.transcode.cache_max_mb = cache_max_mb;
        cfg
    }

    #[tokio::test]
    async fn warm_set_lines_empty_catalog() {
        let dir = std::env::temp_dir().join(format!("locast-status-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        let lines = warm_set_status_lines(&pool, &status_cfg(20480), false)
            .await
            .unwrap();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("warm set: 0/0 tracks at 192 kbps"), "{}", lines[0]);
        assert!(lines[0].contains("of 20.0 GiB budget"), "{}", lines[0]);
        assert!(lines[1].starts_with("fill: 1 worker(s)"), "{}", lines[1]);
        assert!(lines[1].contains("256 KiB/s"), "{}", lines[1]);
        assert!(lines[1].contains("0 tracks pending"), "{}", lines[1]);
        assert_eq!(lines[2], "degraded mode: no");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn warm_set_lines_counts_and_flags() {
        let dir = std::env::temp_dir().join(format!("locast-status-{}", uuid::Uuid::new_v4()));
        let root = dir.join("music");
        std::fs::create_dir_all(&root).unwrap();
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        // Two catalog tracks; one warmed at the default rung with a
        // fresh artifact (counts toward the 24 h activity).
        crate::testkit::seed_playable_track(&pool, &root, "t0", "s0", "a.wav", "A", "X", 1).await;
        crate::testkit::seed_playable_track(&pool, &root, "t1", "s1", "b.wav", "B", "X", 1).await;
        crate::warmcache::insert_artifact(
            &pool,
            &crate::warmcache::ArtifactRow {
                cache_key: "t0-192-aa".into(),
                track_id: "t0".into(),
                quality: 192,
                source_version: "aa".into(),
                size_bytes: 3 * 1024 * 1024 * 1024,
                path: "/x/t0.ogg".into(),
                warmed_at: crate::warmcache::now_ms(),
                last_served_at: None,
            },
        )
        .await
        .unwrap();

        let lines = warm_set_status_lines(&pool, &status_cfg(20480), true)
            .await
            .unwrap();
        assert!(lines[0].contains("warm set: 1/2 tracks at 192 kbps"), "{}", lines[0]);
        assert!(lines[0].contains("3.0 GiB of 20.0 GiB"), "{}", lines[0]);
        assert!(lines[1].contains("1 warmed in last 24 h"), "{}", lines[1]);
        assert!(lines[1].contains("1 tracks pending"), "{}", lines[1]);
        assert_eq!(lines[2], "degraded mode: yes");

        // Disabled fill reports the switch instead of activity.
        let mut cfg = status_cfg(20480);
        cfg.cache.warm_enabled = false;
        let lines = warm_set_status_lines(&pool, &cfg, false).await.unwrap();
        assert_eq!(lines[1], "fill: disabled (warm_enabled = false)");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn human_bytes_formats() {
        assert_eq!(human_bytes(0), "off");
        assert_eq!(human_bytes(256 * 1024), "256 KiB/s");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MiB/s");
    }
}
