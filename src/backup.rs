//! Snapshot backup (design.md Migration Plan): online `VACUUM INTO`
//! snapshots (default daily, keep 7, configurable dir **outside** library
//! roots) with a config-file copy per snapshot, an automatic
//! pre-migration snapshot at startup, an on-demand `locast backup` CLI,
//! and the restore helper the acceptance drill exercises. The transcode
//! cache and client caches are disposable — never backed up.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

use crate::config::BackupConfig;

/// Snapshot file name: `locast-<UTC timestamp>-<rand>.db`. The timestamp
/// prefix keeps lexical order chronological (that is the prune order).
pub fn snapshot_name() -> String {
    let id = uuid::Uuid::new_v4();
    let suffix = u16::from_be_bytes([id.as_bytes()[0], id.as_bytes()[1]]);
    format!("locast-{}-{suffix:04x}.db", Utc::now().format("%Y%m%d-%H%M%S"))
}

/// Take one online snapshot: `VACUUM INTO` opens its own connection and
/// only reads the source, so it is safe while the service runs (WAL
/// readers) and before migrations at startup. Copies the config file
/// alongside (best effort) and prunes to the newest `keep` snapshots.
pub async fn snapshot(
    db_path: &Path,
    dir: &Path,
    keep: usize,
    config_src: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("backup dir {}: {e}", dir.display()))?;
    let target = dir.join(snapshot_name());
    let options = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(false)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    sqlx::query("VACUUM INTO ?")
        .bind(target.to_string_lossy().to_string())
        .execute(&pool)
        .await
        .map_err(|e| anyhow::anyhow!("VACUUM INTO {}: {e}", target.display()))?;
    pool.close().await;

    // Config-file copy per snapshot: a missing config means defaults
    // (nothing to copy); a copy failure must not fail the snapshot.
    if let Some(src) = config_src {
        if src.is_file() {
            let dest = dir.join("locast.toml");
            if let Err(e) = std::fs::copy(src, &dest) {
                tracing::warn!(error = %e, dest = %dest.display(), "config copy failed");
            }
        }
    }

    prune(dir, keep);
    Ok(target)
}

/// Keep the newest `keep` `locast-*.db` snapshots; delete the rest
/// (lexical order on the timestamp prefix is chronological).
pub fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut snaps: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("locast-") && n.ends_with(".db"))
                .unwrap_or(false)
        })
        .collect();
    snaps.sort();
    let excess = snaps.len().saturating_sub(keep.max(1));
    for old in snaps.iter().take(excess) {
        if let Err(e) = std::fs::remove_file(old) {
            tracing::warn!(error = %e, snapshot = %old.display(), "prune failed");
        }
    }
}

/// Restore drill step (design.md Migration Plan): with the service
/// stopped, drop the stale `-wal`/`-shm` sidecars and replace the DB
/// from a snapshot. Startup then re-verifies via readiness.
pub fn restore(snapshot_db: &Path, db_path: &Path) -> anyhow::Result<()> {
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", db_path.display()));
        match std::fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(anyhow::anyhow!("removing {}: {e}", sidecar.display()));
            }
        }
    }
    std::fs::copy(snapshot_db, db_path)
        .map_err(|e| anyhow::anyhow!("restoring {} -> {}: {e}", snapshot_db.display(), db_path.display()))?;
    Ok(())
}

/// Spawn the scheduled snapshot task (default daily). A failed backup is
/// logged loudly and retried on the next tick — it never kills the
/// service. The first snapshot lands one full interval after startup
/// (the startup pre-migration snapshot already covers boot).
pub fn spawn_scheduler(db_path: PathBuf, backup: BackupConfig, config_src: PathBuf) {
    tokio::spawn(async move {
        let interval = Duration::from_secs(backup.schedule_secs.max(1));
        loop {
            tokio::time::sleep(interval).await;
            match snapshot(&db_path, &backup.dir, backup.keep, Some(&config_src)).await {
                Ok(path) => {
                    tracing::info!(snapshot = %path.display(), "backup snapshot complete")
                }
                Err(e) => tracing::error!(error = %e, "backup snapshot failed"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("locast-backup-{}-{}", tag, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn seed(db_path: &Path, tag: &str) -> sqlx::SqlitePool {
        // db::connect runs migrations; the seed row proves content.
        let pool = crate::db::connect(db_path.to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) VALUES (?, 'A', 'B', 'C', 0, 0)")
            .bind(tag)
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    #[tokio::test]
    async fn snapshot_is_consistent_and_copies_config() {
        let dir = tempdir("snap");
        let db = dir.join("locast.db");
        let pool = seed(&db, "t1").await;

        let snaps_dir = dir.join("backups");
        let config = dir.join("locast.toml");
        std::fs::write(&config, "# test config\n").unwrap();

        let path = snapshot(&db, &snaps_dir, 7, Some(&config)).await.unwrap();
        assert!(path.is_file());
        assert!(snaps_dir.join("locast.toml").is_file(), "config copied");

        // The snapshot is a consistent DB with the seeded row.
        let restored_pool = crate::db::connect(path.to_str().unwrap()).await.unwrap();
        let (n,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM logical_tracks")
                .fetch_one(&restored_pool)
                .await
                .unwrap();
        assert_eq!(n, 1);

        drop(pool);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prune_keeps_newest_and_ignores_foreign_files() {
        let dir = tempdir("prune");
        // Ten snapshots with distinct (chronological) names + a foreign
        // file that must never be touched.
        for i in 0..10 {
            std::fs::write(dir.join(format!("locast-20240101-{i:06}-0000.db")), b"x").unwrap();
        }
        std::fs::write(dir.join("keep-me.txt"), b"x").unwrap();
        prune(&dir, 7);
        let dbs: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("locast-"))
            .collect();
        assert_eq!(dbs.len(), 7, "pruned to keep: {dbs:?}");
        // The three lexically oldest snapshots are gone; the newest stay.
        assert!(!dir.join("locast-20240101-000000-0000.db").exists());
        assert!(dir.join("locast-20240101-000008-0000.db").exists());
        assert!(dir.join("keep-me.txt").exists(), "foreign files untouched");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn snapshot_works_before_migrations_on_fresh_file() {
        // Pre-migration snapshot: the DB file exists but was never
        // migrated by this code path — VACUUM INTO still copies it.
        let dir = tempdir("premig");
        let db = dir.join("legacy.db");
        // A bare SQLite file with one table, no _sqlx_migrations.
        let opts = SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(opts).await.unwrap();
        sqlx::query("CREATE TABLE legacy (x INTEGER)")
            .execute(&pool)
            .await
            .unwrap();
        drop(pool);

        let path = snapshot(&db, &dir.join("backups"), 7, None).await.unwrap();
        assert!(path.is_file());
        let opts = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(false);
        let reopened = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        let (x,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM legacy")
            .fetch_one(&reopened)
            .await
            .unwrap();
        assert_eq!(x, 0);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn restore_drill_replaces_db_and_drops_sidecars() {
        // The acceptance drill (design.md): stop → snapshot → mutate →
        // replace DB from the snapshot dropping -wal/-shm → start →
        // readiness verifies.
        let dir = tempdir("drill");
        let db = dir.join("locast.db");
        let pool = seed(&db, "before").await;

        let snap = snapshot(&db, &dir.join("backups"), 7, None).await.unwrap();

        // Mutate after the snapshot, then "stop the service". A graceful
        // close checkpoints and removes the sidecars; a crashed one
        // leaves them stale — restore must drop them either way.
        sqlx::query("INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) VALUES ('after', 'A', 'B', 'C', 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        drop(pool);
        let wal = PathBuf::from(format!("{}-wal", db.display()));
        let shm = PathBuf::from(format!("{}-shm", db.display()));
        std::fs::write(&wal, b"stale").unwrap();
        std::fs::write(&shm, b"stale").unwrap();

        // Drill: drop sidecars, swap in the snapshot, reopen.
        restore(&snap, &db).unwrap();
        assert!(!wal.exists(), "stale -wal dropped");
        assert!(!shm.exists(), "stale -shm dropped");

        let reopened = crate::db::connect(db.to_str().unwrap()).await.unwrap();
        let ids: Vec<(String,)> = sqlx::query_as("SELECT id FROM logical_tracks ORDER BY id")
            .fetch_all(&reopened)
            .await
            .unwrap();
        assert_eq!(ids, vec![("before".to_string(),)], "snapshot state restored");
        // Readiness verifies the restored DB (the drill's last step).
        assert!(crate::health::check_database(&reopened).await.is_ok());

        std::fs::remove_dir_all(&dir).ok();
    }
}