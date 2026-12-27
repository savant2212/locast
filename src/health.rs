//! External tool detection (ffmpeg / ffprobe) and the readiness surface
//! (design.md Migration Plan): `/healthz` is liveness, `/readyz` reports
//! each dependency distinctly (DB reachable + migrations applied, ffmpeg
//! present, ≥1 configured root readable, transcode cache dir writable),
//! and `locast status` is the server-local equivalent.
//!
//! A missing dependency is a clear, named error — not a silent failure.

use std::path::Path;
use std::process::Command;

use sqlx::SqlitePool;

use crate::config::RootConfig;

/// Run `<name> -version` and return the first output line, or a clear error
/// naming the missing/failing binary.
pub fn check_binary(name: &str) -> Result<String, String> {
    let out = Command::new(name)
        .arg("-version")
        .output()
        .map_err(|e| format!("'{name}' is not available: {e}"))?;
    if !out.status.success() {
        return Err(format!("'{name}' exited with {}", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string())
}

/// Detect both required tools; returns (ffmpeg, ffprobe) results.
pub fn check_tools() -> (Result<String, String>, Result<String, String>) {
    (check_binary("ffmpeg"), check_binary("ffprobe"))
}

/// One readiness dependency: the display value on success, the named
/// failure on error. Every dependency reports distinctly — a failing
/// check never masks another.
pub type Check = Result<String, String>;

/// DB reachable + migrations applied.
pub async fn check_database(pool: &SqlitePool) -> Check {
    sqlx::query("SELECT 1")
        .execute(pool)
        .await
        .map_err(|e| format!("database unreachable: {e}"))?;
    let applied: Vec<(i64,)> =
        sqlx::query_as("SELECT version FROM _sqlx_migrations WHERE success = 1 ORDER BY version")
            .fetch_all(pool)
            .await
            .map_err(|e| format!("migration state unreadable: {e}"))?;
    let migrator = sqlx::migrate!("./migrations");
    let pending: Vec<i64> = migrator
        .iter()
        .map(|m| m.version)
        .filter(|v| !applied.iter().any(|(a,)| a == v))
        .collect();
    if !pending.is_empty() {
        return Err(format!(
            "{} migration(s) pending: {}",
            pending.len(),
            pending
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok("reachable, migrations applied".to_string())
}

/// ≥1 configured root readable. Per-root failures are named; unreadable
/// roots alongside a readable one do not fail the check (the radio can
/// serve from the readable root) but are reported.
pub fn check_roots(roots: &[RootConfig]) -> Check {
    if roots.is_empty() {
        return Err("no library_roots configured".to_string());
    }
    let mut readable = 0usize;
    let mut failed: Vec<String> = Vec::new();
    for root in roots {
        match std::fs::read_dir(&root.path) {
            Ok(_) => readable += 1,
            Err(e) => failed.push(format!("{}: {e}", root.path.display())),
        }
    }
    if readable == 0 {
        return Err(format!("no configured root is readable — {}", failed.join("; ")));
    }
    let msg = format!("{readable}/{} configured root(s) readable", roots.len());
    if failed.is_empty() {
        Ok(msg)
    } else {
        Ok(format!("{msg}; unreadable — {}", failed.join("; ")))
    }
}

/// Transcode cache dir writable (create-if-missing + probe write).
pub fn check_cache_dir(cache_dir: &Path) -> Check {
    std::fs::create_dir_all(cache_dir)
        .map_err(|e| format!("cache dir {} not creatable: {e}", cache_dir.display()))?;
    let probe = cache_dir.join(".locast-write-probe");
    std::fs::write(&probe, b"")
        .map_err(|e| format!("cache dir {} not writable: {e}", cache_dir.display()))?;
    let _ = std::fs::remove_file(&probe);
    Ok(format!("{} writable", cache_dir.display()))
}

/// Full readiness report; each check is computed independently.
pub struct Readiness {
    pub database: Check,
    pub ffmpeg: Check,
    pub ffprobe: Check,
    pub library_roots: Check,
    pub transcode_cache: Check,
}

impl Readiness {
    /// Collect all dependency checks (filesystem probes run off the
    /// async executor; NAS stat hangs cannot stall the server loop).
    pub async fn collect(pool: &SqlitePool, roots: &[RootConfig], cache_dir: &Path) -> Self {
        let database = check_database(pool).await;
        let roots_owned = roots.to_vec();
        let cache_owned = cache_dir.to_path_buf();
        let (roots_res, cache_res, (ffmpeg, ffprobe)) = tokio::join!(
            tokio::task::spawn_blocking(move || check_roots(&roots_owned)),
            tokio::task::spawn_blocking(move || check_cache_dir(&cache_owned)),
            async { check_tools() },
        );
        Self {
            database,
            ffmpeg,
            ffprobe,
            library_roots: roots_res.unwrap_or_else(|e| Err(format!("root probe failed: {e}"))),
            transcode_cache: cache_res.unwrap_or_else(|e| Err(format!("cache probe failed: {e}"))),
        }
    }

    /// (check name, result) pairs in report order.
    pub fn items(&self) -> [(&'static str, &Check); 5] {
        [
            ("database", &self.database),
            ("ffmpeg", &self.ffmpeg),
            ("ffprobe", &self.ffprobe),
            ("library_roots", &self.library_roots),
            ("transcode_cache", &self.transcode_cache),
        ]
    }

    pub fn ok(&self) -> bool {
        self.items().iter().all(|(_, r)| r.is_ok())
    }

    /// Named failure messages (one per failing dependency).
    pub fn errors(&self) -> Vec<String> {
        self.items()
            .iter()
            .filter_map(|(name, r)| r.as_ref().err().map(|e| format!("{name}: {e}")))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(path: &std::path::Path) -> RootConfig {
        RootConfig {
            path: path.to_path_buf(),
            kind: crate::config::RootKind::Local,
            watcher: crate::config::WatcherMode::Off,
            poll_interval_secs: 300,
        }
    }

    fn tempdir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("locast-health-{}-{}", tag, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_binary_reports_clear_named_error() {
        let err = check_binary("locast-definitely-missing-binary").expect_err("must fail");
        assert!(err.contains("locast-definitely-missing-binary"), "{err}");
    }

    #[tokio::test]
    async fn healthy_report_passes_all_checks() {
        let dir = tempdir("ok");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap())
            .await
            .unwrap();
        let music = dir.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let cache = dir.join("cache");

        let report = Readiness::collect(&pool, &[root(&music)], &cache).await;
        // ffmpeg/ffprobe are present on this machine; assert the
        // locast-controlled checks and the overall shape.
        assert!(report.database.is_ok(), "{:?}", report.database);
        assert!(report.library_roots.is_ok(), "{:?}", report.library_roots);
        assert!(report.transcode_cache.is_ok(), "{:?}", report.transcode_cache);
        assert!(cache.join(".locast-write-probe").exists() == false);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn each_dependency_fails_distinctly() {
        let dir = tempdir("fail");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap())
            .await
            .unwrap();
        let missing_root = dir.join("no-such-music");
        // Cache dir path blocked by a regular file → not creatable.
        let blocked = dir.join("blocked");
        std::fs::write(&blocked, b"x").unwrap();

        let report = Readiness::collect(&pool, &[root(&missing_root)], &blocked).await;
        let errors = report.errors();
        assert!(!report.ok());
        // Each failing dependency is named exactly once.
        let root_err = errors
            .iter()
            .find(|e| e.starts_with("library_roots:"))
            .expect("root failure named");
        assert!(root_err.contains(&missing_root.display().to_string()), "{root_err}");
        let cache_err = errors
            .iter()
            .find(|e| e.starts_with("transcode_cache:"))
            .expect("cache failure named");
        assert!(cache_err.contains("not creatable"), "{cache_err}");
        // The healthy database check does not mask the failures.
        assert!(report.database.is_ok());
        // And no roots configured is its own distinct message.
        let none = check_roots(&[]).expect_err("no roots must fail");
        assert_eq!(none, "no library_roots configured");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn partial_roots_report_readable_and_unreadable() {
        let dir = tempdir("partial");
        let good = dir.join("good");
        std::fs::create_dir_all(&good).unwrap();
        let bad = dir.join("bad");
        let msg = check_roots(&[root(&good), root(&bad)]).expect("≥1 readable passes");
        assert!(msg.contains("1/2"), "{msg}");
        assert!(msg.contains("unreadable"), "{msg}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn database_check_reports_broken_migration_state() {
        let dir = tempdir("db");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap())
            .await
            .unwrap();
        // Reachable DB, but the migration ledger is gone: the check must
        // fail with the migration-state error, distinctly.
        sqlx::query("DROP TABLE _sqlx_migrations")
            .execute(&pool)
            .await
            .unwrap();
        let err = check_database(&pool).await.expect_err("must fail");
        assert!(err.contains("migration state unreadable"), "{err}");

        std::fs::remove_dir_all(&dir).ok();
    }

    // ------------------------------------------------------ router surface

    async fn health_state(dir: &std::path::Path, roots: Vec<RootConfig>) -> crate::AppState {
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap())
            .await
            .unwrap();
        let mut config = crate::config::Config::default();
        config.transcode.cache_dir = dir.join("cache");
        crate::AppState {
            pool,
            roots,
            config,
            local_roots: vec![],
            webauthn: None,
            auth_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10, 60)),
            stream_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(60, 60)),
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
        }
    }

    #[tokio::test]
    async fn router_healthz_is_liveness_and_no_store() {
        let dir = tempdir("healthz");
        let app = crate::router(health_state(&dir, vec![]).await);
        let (status, headers, bytes) =
            crate::testkit::request(&app, "GET", "/healthz", None, None, None).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            headers
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
        );
        assert_eq!(
            crate::testkit::json_of(&bytes)["status"],
            serde_json::json!("ok"),
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn router_readyz_ok_and_distinct_failures() {
        let dir = tempdir("readyz");
        let music = dir.join("music");
        std::fs::create_dir_all(&music).unwrap();

        // Healthy: all locast-controlled dependencies pass.
        let app = crate::router(health_state(&dir, vec![root(&music)]).await);
        let (status, headers, bytes) =
            crate::testkit::request(&app, "GET", "/readyz", None, None, None).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            headers
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
        );
        let value = crate::testkit::json_of(&bytes);
        assert_eq!(value["status"], serde_json::json!("ok"));
        for name in ["database", "ffmpeg", "ffprobe", "library_roots", "transcode_cache"] {
            assert!(
                value["checks"][name].is_string(),
                "check {name} missing from {value}"
            );
        }

        // Degraded: no roots configured → 503 naming exactly that failure.
        let app2 = crate::router(health_state(&dir, vec![]).await);
        let (status, _, bytes) =
            crate::testkit::request(&app2, "GET", "/readyz", None, None, None).await;
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        let value = crate::testkit::json_of(&bytes);
        assert_eq!(value["status"], serde_json::json!("error"));
        let errors = value["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "only the root check fails: {value}");
        assert!(
            errors[0].as_str().unwrap().starts_with("library_roots:"),
            "{value}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}