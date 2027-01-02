//! Host-local warm-cache layer (change: degraded-mode-caching).
//!
//! This module owns the SQLite **artifact registry** (`cache_artifacts`,
//! migration 0005): the queryable mirror of the on-disk transcode cache.
//! The registry is the substrate for:
//! - playable-now queries (degraded-mode queue planning while a library
//!   root is unreachable — design Decision 6),
//! - warm-coverage statistics (status surface — Decision 9),
//! - orphan cleanup and startup reconciliation (Decision 2).
//!
//! Cache keys are `{track_id}-{quality}-{source_version}` (see
//! [`crate::stream::StreamCache::key`]); track ids are hyphenated UUIDs,
//! so key parsing runs from the right (see [`parse_key`]).
//!
//! The fill/eviction policies that drive registry growth and shrinkage
//! live with the warm-set service; this module is the storage layer plus
//! the disk↔registry reconciliation.

use std::collections::HashMap;
use std::time::UNIX_EPOCH;

use sqlx::{SqlitePool, Row};

/// One registry row: the durable facts about a cached artifact.
#[derive(Debug, Clone)]
pub struct ArtifactRow {
    pub cache_key: String,
    pub track_id: String,
    pub quality: i64,
    pub source_version: String,
    pub size_bytes: i64,
    pub path: String,
    pub warmed_at: i64,
    pub last_served_at: Option<i64>,
}

/// Parse a cache key `{track_id}-{quality}-{source_version}`.
///
/// The track id is a hyphenated UUID, so parsing runs from the right: the
/// trailing segment must be a 64-char lowercase-hex SHA-256 (the
/// `source_version` fingerprint), the segment before it a decimal quality
/// rung, and whatever remains is the track id. Returns `None` for anything
/// that does not parse — callers treat such files as foreign and leave
/// them alone.
pub fn parse_key(key: &str) -> Option<(String, u32, String)> {
    let (rest, version) = key.rsplit_once('-')?;
    if version.len() != 64 || !version.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        return None;
    }
    let (track, quality) = rest.rsplit_once('-')?;
    if track.is_empty() || quality.is_empty() {
        return None;
    }
    let quality: u32 = quality.parse().ok()?;
    Some((track.to_string(), quality, version.to_string()))
}

/// Insert (or replace) a registry row. Idempotent by cache key: a re-warm
/// after eviction refreshes the row in place.
pub async fn insert_artifact(pool: &SqlitePool, row: &ArtifactRow) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO cache_artifacts \
           (cache_key, track_id, quality, source_version, size_bytes, path, warmed_at, last_served_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(cache_key) DO UPDATE SET \
           track_id = excluded.track_id, \
           quality = excluded.quality, \
           source_version = excluded.source_version, \
           size_bytes = excluded.size_bytes, \
           path = excluded.path, \
           warmed_at = excluded.warmed_at, \
           last_served_at = excluded.last_served_at",
    )
    .bind(&row.cache_key)
    .bind(&row.track_id)
    .bind(row.quality)
    .bind(&row.source_version)
    .bind(row.size_bytes)
    .bind(&row.path)
    .bind(row.warmed_at)
    .bind(row.last_served_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Delete registry rows by cache key (eviction cleanup). Eviction batches
/// are small, so this is a simple loop — no dynamic SQL.
pub async fn delete_artifacts(pool: &SqlitePool, keys: &[String]) -> sqlx::Result<u64> {
    let mut removed = 0u64;
    for key in keys {
        removed += sqlx::query("DELETE FROM cache_artifacts WHERE cache_key = ?")
            .bind(key)
            .execute(pool)
            .await?
            .rows_affected();
    }
    Ok(removed)
}

/// Record a serve on an artifact (last_served_at drives nothing policy-wise
/// in v1 — it is operator-facing freshness information).
pub async fn update_last_served(pool: &SqlitePool, cache_key: &str, ts: i64) -> sqlx::Result<()> {
    sqlx::query("UPDATE cache_artifacts SET last_served_at = ? WHERE cache_key = ?")
        .bind(ts)
        .bind(cache_key)
        .execute(pool)
        .await?;
    Ok(())
}

/// Warm-coverage statistics: (artifact count, total bytes).
/// Consumed by the status surface (`locast status`, task 6.2).
pub async fn stats(pool: &SqlitePool) -> sqlx::Result<(i64, i64)> {
    let row = sqlx::query(
        "SELECT COUNT(*) AS n, COALESCE(SUM(size_bytes), 0) AS bytes FROM cache_artifacts",
    )
    .fetch_one(pool)
    .await?;
    Ok((row.try_get::<i64, _>("n")?, row.try_get::<i64, _>("bytes")?))
}

/// Registry rows grouped by track for one quality rung:
/// `track_id -> [(source_version, size_bytes), …]`. Consumed by the
/// fill-backlog derivation (Decision 4: what is not yet warm at the
/// default rung) and the status surface (task 6.2). Playable-now
/// matching (design Decision 6) compares versions against the
/// fingerprint computed from the catalog — the comparison happens in
/// Rust because `source_version` is a SHA-256 over DB fields.
pub async fn registry_by_track(
    pool: &SqlitePool,
    quality: i64,
) -> sqlx::Result<HashMap<String, Vec<(String, i64)>>> {
    let rows = sqlx::query(
        "SELECT track_id, source_version, size_bytes FROM cache_artifacts WHERE quality = ? \
         ORDER BY track_id, warmed_at",
    )
    .bind(quality)
    .fetch_all(pool)
    .await?;
    let mut out: HashMap<String, Vec<(String, i64)>> = HashMap::new();
    for row in rows {
        let track: String = row.try_get("track_id")?;
        let version: String = row.try_get("source_version")?;
        let size: i64 = row.try_get("size_bytes")?;
        out.entry(track).or_default().push((version, size));
    }
    Ok(out)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Reclaim registry rows whose fingerprint no longer matches the
/// catalog (change: degraded-mode-caching, task 5.2 — design Decision 6
/// recovery). A row is kept when **any** source of its track still
/// fingerprints to the row's `source_version` — unavailable sources
/// included (the catalog keeps history, so matching stays conservative;
/// a temporarily-gone file does not lose its artifact). Stale rows
/// (changed source content) leave together with their artifact file, so
/// the refill warms the new version cleanly. Called on the
/// Degraded→Ok root-health transition; returns the number reclaimed.
pub async fn reclaim_fingerprint_orphans(pool: &SqlitePool) -> anyhow::Result<u64> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT cache_key, track_id, source_version, path FROM cache_artifacts",
    )
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let mut track_ids: Vec<String> = Vec::new();
    {
        let mut seen = std::collections::HashSet::new();
        for (_, track, _, _) in &rows {
            if seen.insert(track.clone()) {
                track_ids.push(track.clone());
            }
        }
    }
    // Current fingerprints per track. `local_roots` only affects
    // ordering preference, never the fingerprint hash — empty is fine.
    let mut by_track = crate::dedupe::sources_for_tracks(pool, &track_ids, &[]).await;
    // Segment tracks have no file source of their own (change:
    // cue-segment-tracks); their artifact's fingerprint lives on the
    // shared album file. Availability stays unfiltered here, same as
    // ordinary tracks: a temporarily-gone file does not lose its
    // artifact. A retired segment (no track_segments row) resolves to
    // nothing and is reclaimed as stale — supersession cleanup.
    for id in &track_ids {
        if by_track.get(id).map(|v| v.is_empty()).unwrap_or(true) {
            if let Some((info, _, _)) = crate::dedupe::segment_source(pool, id, &[]).await {
                by_track.entry(id.clone()).or_default().push(info);
            }
        }
    }
    let mut stale: Vec<(String, String)> = Vec::new(); // (cache_key, path)
    for (key, track, version, path) in rows {
        let matches = by_track
            .get(&track)
            .map(|sources| {
                sources
                    .iter()
                    .any(|s| crate::stream::source_version(s) == version)
            })
            .unwrap_or(false);
        if !matches {
            stale.push((key, path));
        }
    }
    if stale.is_empty() {
        return Ok(0);
    }
    let keys: Vec<String> = stale.iter().map(|(k, _)| k.clone()).collect();
    let n = delete_artifacts(pool, &keys).await?;
    for (_, path) in &stale {
        if let Err(e) = std::fs::remove_file(path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                // Best-effort: startup reconciliation repairs the rest.
                tracing::warn!(error = %e, path, "orphan reclaim: file delete failed");
            }
        }
    }
    Ok(n)
}

/// Sweep every artifact belonging to the given tracks (change:
/// cue-segment-tracks, task 5.1): superseded/retired tracks can never be
/// served again — cache keys are track-scoped and source resolution
/// 404s — so their artifacts are dead weight that LRU pressure would
/// eventually evict. Registry rows and artifact files go together; a
/// missing file is tolerated (startup reconciliation repairs the rest).
/// Returns the number of registry rows removed.
pub async fn sweep_track_artifacts(pool: &SqlitePool, track_ids: &[String]) -> anyhow::Result<u64> {
    let mut n = 0;
    for id in track_ids {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT cache_key, path FROM cache_artifacts WHERE track_id = ?",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        if rows.is_empty() {
            continue;
        }
        let keys: Vec<String> = rows.iter().map(|(k, _)| k.clone()).collect();
        n += delete_artifacts(pool, &keys).await?;
        for (_, path) in &rows {
            if let Err(e) = std::fs::remove_file(path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(error = %e, path, "artifact sweep: file delete failed");
                }
            }
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version_hex(seed: u8) -> String {
        // 64 lowercase hex chars, deterministic per seed.
        std::iter::repeat_n(format!("{seed:02x}"), 32).collect()
    }

    fn row(key: &str, track: &str, quality: i64, size: i64) -> ArtifactRow {
        ArtifactRow {
            cache_key: key.to_string(),
            track_id: track.to_string(),
            quality,
            source_version: version_hex(0xab),
            size_bytes: size,
            path: format!("/cache/{key}.ogg"),
            warmed_at: 1000,
            last_served_at: None,
        }
    }

    async fn test_pool() -> SqlitePool {
        let dir = std::env::temp_dir().join(format!("locast-warmcache-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap();
        sqlx::query("INSERT INTO logical_tracks (id, created_at, updated_at) VALUES ('t1', 1, 1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO logical_tracks (id, created_at, updated_at) VALUES ('t2', 1, 1)")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    #[test]
    fn parse_key_splits_from_the_right() {
        let track = "8db74427-9849-44a8-928a-bab473d93af7";
        let v = version_hex(1);
        let key = format!("{track}-192-{v}");
        assert_eq!(
            parse_key(&key).unwrap(),
            (track.to_string(), 192, v.clone())
        );
        // Quality 64 and 256 rungs parse too; multi-segment titles in the
        // track id are impossible (UUIDs are fixed-shape), but a stray
        // hyphenated prefix still resolves correctly from the right.
        let key2 = format!("{track}-64-{v}");
        assert_eq!(parse_key(&key2).unwrap().1, 64);
    }

    #[test]
    fn parse_key_rejects_foreign_names() {
        assert_eq!(parse_key("not-a-key"), None);
        assert_eq!(parse_key("t-192-short"), None, "version must be 64 hex");
        assert_eq!(
            parse_key(&format!("t-192-{}", "af".repeat(32).to_uppercase())),
            None,
            "version must be lowercase hex"
        );
        assert!(
            parse_key(&format!("t-192-{}", "af".repeat(32))).is_some(),
            "lowercase hex letters are valid version chars"
        );
        assert_eq!(parse_key(&format!("t-abc-{}", version_hex(3))), None, "quality is numeric");
        assert_eq!(parse_key(&format!("-192-{}", version_hex(4))), None, "track id non-empty");
    }

    #[tokio::test]
    async fn helpers_round_trip_and_idempotence() {
        let pool = test_pool().await;
        let track = "t1".to_string();
        let v = version_hex(0xab);
        let key = format!("{track}-192-{v}");

        // insert + stats
        insert_artifact(&pool, &row(&key, &track, 192, 500)).await.unwrap();
        assert_eq!(stats(&pool).await.unwrap(), (1, 500));

        // re-warm replaces in place (idempotent by key)
        insert_artifact(&pool, &row(&key, &track, 192, 700)).await.unwrap();
        assert_eq!(stats(&pool).await.unwrap(), (1, 700));

        // last_served update
        update_last_served(&pool, &key, 4242).await.unwrap();
        let ls: Option<i64> = sqlx::query("SELECT last_served_at FROM cache_artifacts WHERE cache_key = ?")
            .bind(&key)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("last_served_at")
            .unwrap();
        assert_eq!(ls, Some(4242));

        // registry_by_track groups by track, filters by rung
        let v2 = version_hex(0xcd);
        let key2 = format!("t2-192-{v2}");
        insert_artifact(&pool, &row(&key2, "t2", 192, 300)).await.unwrap();
        insert_artifact(&pool, &row(&format!("t2-64-{v2}"), "t2", 64, 100)).await.unwrap();
        let by_track = registry_by_track(&pool, 192).await.unwrap();
        assert_eq!(by_track.get("t1").map(|v| v.len()), Some(1));
        assert_eq!(by_track.get("t2").map(|v| v.len()), Some(1));
        assert_eq!(by_track.get("t2").unwrap()[0].1, 300);

        // delete by keys
        assert_eq!(delete_artifacts(&pool, &[key.clone()]).await.unwrap(), 1);
        assert_eq!(delete_artifacts(&pool, &[key.clone()]).await.unwrap(), 0, "idempotent");
        assert_eq!(stats(&pool).await.unwrap(), (2, 400));
    }

    #[tokio::test]
    async fn foreign_track_row_is_rejected_by_fk() {
        let pool = test_pool().await;
        let err = insert_artifact(&pool, &row("ghost-192-x", "no-such-track", 192, 1)).await;
        assert!(err.is_err(), "registry rows reference real tracks");
    }

    #[tokio::test]
    async fn migration_applies_to_a_pre_existing_database() {
        // Task 1.1 verification: 0005 must apply not only to a fresh
        // database (every test pool above proves that) but also to one that
        // predates the migration. Simulate a pre-0005 database by removing
        // the table and its bookkeeping row, then reconnecting.
        let dir = std::env::temp_dir().join(format!("locast-warmcache-mig-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.db");
        let pool = crate::db::connect(path.to_str().unwrap()).await.unwrap();
        sqlx::query("DROP TABLE cache_artifacts")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 5")
            .execute(&pool)
            .await
            .unwrap();
        drop(pool);
        let pool2 = crate::db::connect(path.to_str().unwrap()).await.unwrap();
        let n: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM cache_artifacts")
            .fetch_one(&pool2)
            .await
            .unwrap();
        assert_eq!(n.0, 0, "table re-created empty on the upgraded database");
    }

    #[tokio::test]
    async fn reclaim_keeps_live_segments_and_sweeps_retired_ones() {
        // Segment tracks (change: cue-segment-tracks): their artifact's
        // fingerprint lives on the shared album file, so reclamation
        // must not sweep a live segment's artifact. A retired segment
        // (its track_segments row gone after supersession) resolves to
        // nothing and is reclaimed as stale.
        let pool = test_pool().await;
        // The album file source, detached (segmented shape).
        sqlx::query(
            "INSERT INTO file_sources (id, track_id, root_path, rel_path, format, encoding, \
             bitrate, size_bytes, mtime, fingerprint, duration_ms, added_at) \
             VALUES ('s1', NULL, '/r', 'Album.flac', 'flac', 'flac', 0, 1000, 42, 'fp', 10000, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO logical_tracks (id, created_at, updated_at) VALUES ('tseg', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO logical_tracks (id, created_at, updated_at) VALUES ('tretired', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO track_segments (track_id, file_source_id, start_ms, end_ms) \
             VALUES ('tseg', 's1', 0, 3000)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Registry rows as record_warm would have written them: the
        // album file's fingerprint, attributed to each segment track.
        let info = crate::dedupe::source_by_id(&pool, "s1", &[]).await.unwrap();
        let version = crate::stream::source_version(&info);
        let mut live = row("tseg-192-x", "tseg", 192, 3000);
        live.source_version = version.clone();
        insert_artifact(&pool, &live).await.unwrap();
        let mut retired = row("tretired-192-x", "tretired", 192, 3000);
        retired.source_version = version;
        insert_artifact(&pool, &retired).await.unwrap();

        let reclaimed = reclaim_fingerprint_orphans(&pool).await.unwrap();
        assert_eq!(reclaimed, 1, "only the retired segment's artifact is stale");
        let remaining: Vec<(String,)> =
            sqlx::query_as("SELECT track_id FROM cache_artifacts")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(remaining, vec![("tseg".to_string(),)], "live segment kept");
    }
}