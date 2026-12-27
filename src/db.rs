//! Storage layer entry point.
//!
//! SQLite (WAL) behind this module is the repository boundary: feature modules
//! talk to the database through repositories built on the pool returned here,
//! never through ad-hoc connections. Single-writer discipline (design.md
//! Migration Plan): background workers funnel writes through one writer task;
//! readers use the pool concurrently.

use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

/// Connect to the SQLite database at `path`, enabling WAL and running
/// embedded migrations. Called once at startup, before workers/streams start.
pub async fn connect(path: &str) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_apply_cleanly_to_empty_db() {
        let dir = std::env::temp_dir().join(format!("locast-mig-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");
        let pool = connect(path.to_str().unwrap()).await.expect("connect+migrate");

        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let names: Vec<String> = rows.into_iter().map(|(n,)| n).collect();
        for expected in [
            "users",
            "user_passwords",
            "user_totp",
            "webauthn_credentials",
            "enrollment_tokens",
            "sessions",
            "logical_tracks",
            "file_sources",
            "mb_recording_metadata",
            "mb_artist_metadata",
            "mb_similar_artists",
            "mb_misses",
            "enrichment_queue",
            "feedback_events",
            "selection_events",
            "play_history",
            "import_jobs",
            "queue_items",
        ] {
            assert!(names.iter().any(|n| n == expected), "missing table {expected}");
        }

        let mode: (String,) = sqlx::query_as("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(mode.0, "wal", "WAL must be enabled");

        std::fs::remove_dir_all(&dir).ok();
    }
}
