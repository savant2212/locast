//! Metadata deduplication (design.md Decision 3): normalized group keys,
//! probed-duration clustering (~±5s), conservative ambiguity handling,
//! deterministic preferred-source order, and the admin review queue.

use std::{collections::HashMap, time::SystemTime, time::UNIX_EPOCH};

use sqlx::SqlitePool;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

const DURATION_TOLERANCE_MS: i64 = 5_000;

/// Normalized group key components: casefold, diacritic strip, whitespace
/// collapse, punctuation → space, but parenthetical/bracketed suffixes stay
/// significant (live/acoustic/remaster denote distinct recordings by default).
pub fn normalize(value: &str) -> String {
    let folded: String = value
        .nfd()
        .filter(|c| !matches!(c, '\u{0300}'..='\u{036f}'))
        .collect();
    let mut out = String::with_capacity(folded.len());
    let mut prev_space = true;
    for ch in folded.chars() {
        let kept = ch.is_alphanumeric() || matches!(ch, '(' | ')' | '[' | ']' | '\'');
        if kept {
            out.push(ch.to_ascii_lowercase());
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Lossless formats (cleanest transcode source at low Opus rungs).
const LOSSLESS_FORMATS: &[&str] = &["flac", "alac", "wav", "aiff", "aif", "ape", "wv"];

#[derive(Debug, Clone)]
pub struct SourceInfo {
    pub source_id: String,
    pub track_id: String,
    pub rel_path: String,
    pub root_path: String,
    pub format: Option<String>,
    pub bitrate: Option<i64>,
    pub size_bytes: i64,
    pub mtime: i64,
    pub duration_ms: i64,
    pub added_at: i64,
    pub local: bool,
    pub unavailable: bool,
}

impl SourceInfo {
    fn lossless(&self) -> bool {
        match self.format.as_deref() {
            Some(f) => {
                let lower = f.to_ascii_lowercase();
                LOSSLESS_FORMATS.iter().any(|l| lower.contains(l))
            }
            None => false,
        }
    }
}

/// Deterministic preferred-source order: lossless first, then highest-bitrate
/// lossy, then local over NAS, then path ascending.
pub fn preferred_source<'a>(
    sources: impl IntoIterator<Item = &'a SourceInfo>,
) -> Option<&'a SourceInfo> {
    sources
        .into_iter()
        .filter(|s| !s.unavailable)
        .min_by(|a, b| {
            b.lossless()
                .cmp(&a.lossless())
                .then_with(|| b.bitrate.unwrap_or(0).cmp(&a.bitrate.unwrap_or(0)))
                .then_with(|| b.local.cmp(&a.local))
                .then_with(|| a.rel_path.cmp(&b.rel_path))
        })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

#[derive(Debug, Default)]
pub struct DedupeReport {
    pub merged_groups: usize,
    pub merged_sources: usize,
    pub review_opened: usize,
}

#[derive(sqlx::FromRow)]
struct TrackRow {
    track_id: String,
    artist: Option<String>,
    album: Option<String>,
    title: Option<String>,
    recording_mbid: Option<String>,
    dedupe_state: String,
}

/// Non-tombstoned tracks for a dedupe pass.
async fn load_tracks(pool: &SqlitePool) -> Vec<TrackRow> {
    sqlx::query_as::<_, TrackRow>(
        "SELECT id AS track_id, artist, album, title, recording_mbid, dedupe_state FROM logical_tracks \
         WHERE merged_into_id IS NULL",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

/// All file sources as `SourceInfo` (local/NAS marked). Segmented album
/// files carry a NULL `track_id` (change: cue-segment-tracks): they are
/// not single-track sources, so they are excluded here — their segment
/// tracks resolve sources through `track_segments` (streaming task 4.1),
/// and dedupe grouping never sees them (design Decision 4).
async fn load_sources(pool: &SqlitePool, local_roots: &[String]) -> Vec<SourceInfo> {
    sqlx::query_as::<_, SourceInfoRow>(
        "SELECT s.id AS source_id, s.track_id, s.rel_path, s.root_path, s.format, s.bitrate, \
         s.size_bytes, s.mtime, s.duration_ms, s.added_at, s.unavailable_at \
         FROM file_sources s WHERE s.track_id IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|r| r.into_source(local_roots))
    .collect()
}

#[derive(sqlx::FromRow)]
struct SourceInfoRow {
    source_id: String,
    track_id: String,
    rel_path: String,
    root_path: String,
    format: Option<String>,
    bitrate: Option<i64>,
    size_bytes: i64,
    mtime: i64,
    duration_ms: i64,
    added_at: i64,
    unavailable_at: Option<i64>,
}

impl SourceInfoRow {
    fn into_source(self, local_roots: &[String]) -> SourceInfo {
        let local = local_roots
            .iter()
            .any(|r| self.root_path.starts_with(r.as_str()));
        SourceInfo {
            source_id: self.source_id,
            track_id: self.track_id,
            rel_path: self.rel_path,
            root_path: self.root_path,
            format: self.format,
            bitrate: self.bitrate,
            size_bytes: self.size_bytes,
            mtime: self.mtime,
            duration_ms: self.duration_ms,
            added_at: self.added_at,
            local,
            unavailable: self.unavailable_at.is_some(),
        }
    }
}

/// Run the dedupe pass over all non-tombstoned tracks and available sources:
/// - bucket by normalized (artist, album, title);
/// - cluster within bucket by probed duration (chain gap ≤ ±5s);
/// - clean multi-source clusters merge into the preferred source's track
///   (donor tracks tombstoned via `merged_into_id`, sources re-attached);
/// - missing tags, album/duration conflicts, or conflicting candidate groups
///   stay separate and open a `dedupe_review` row.
///
/// Manual decisions are authoritative (design.md Decisions 3/12): tracks with
/// `dedupe_state` != 'auto' (manual merge/split results, never-auto-group
/// overrides) never join auto-clustering, so admin actions persist across
/// rescans.
pub async fn dedupe_pass(pool: &SqlitePool, local_roots: &[String]) -> DedupeReport {
    let mut report = DedupeReport::default();

    let tracks: Vec<TrackRow> = load_tracks(pool).await;
    let track_by_id: HashMap<String, TrackRow> =
        tracks.into_iter().map(|t| (t.track_id.clone(), t)).collect();

    let sources: Vec<SourceInfo> = load_sources(pool, local_roots).await;

    // Bucket by group key; sources with missing tags never auto-group, and
    // sources on manually decided tracks (manual/never_auto_group) are left
    // alone so admin merge/split/override decisions survive rescans.
    let mut buckets: HashMap<(String, String, String), Vec<SourceInfo>> = HashMap::new();
    let mut missing_tag_tracks: Vec<String> = Vec::new();
    for s in &sources {
        let track = match track_by_id.get(&s.track_id) {
            Some(t) => t,
            None => continue,
        };
        if track.dedupe_state != "auto" {
            continue;
        }
        match (&track.artist, &track.album, &track.title) {
            (Some(a), Some(al), Some(t)) => {
                buckets
                    .entry((normalize(a), normalize(al), normalize(t)))
                    .or_default()
                    .push(s.clone());
            }
            _ => {
                if !missing_tag_tracks.contains(&s.track_id) {
                    missing_tag_tracks.push(s.track_id.clone());
                }
            }
        }
    }
    if !missing_tag_tracks.is_empty() {
        open_review(pool, "missing_tags", &missing_tag_tracks).await;
        report.review_opened += 1;
    }

    // artist+title match across differing albums: conflicting groups, review.
    let mut by_artist_title: HashMap<(String, String), Vec<(String, String, String)>> =
        HashMap::new();
    for key in buckets.keys() {
        by_artist_title
            .entry((key.0.clone(), key.2.clone()))
            .or_default()
            .push(key.clone());
    }
    for ((_artist, _title), keys) in &by_artist_title {
        if keys.len() < 2 {
            continue;
        }
        let mut ids: Vec<String> = Vec::new();
        for key in keys {
            for s in buckets.get(key).into_iter().flatten() {
                if !ids.contains(&s.track_id) {
                    ids.push(s.track_id.clone());
                }
            }
        }
        if ids.len() > 1 {
            open_review(pool, "conflicting_groups", &ids).await;
            report.review_opened += 1;
        }
    }

    for (key, group) in buckets {
        if group.len() < 2 {
            continue;
        }
        cluster_and_merge(
            pool,
            &format!("{}|{}|{}", key.0, key.1, key.2),
            group,
            &mut report,
        )
        .await;
    }

    // MBID resolution (task 8.1, design.md Decision 12): tracks sharing a
    // canonical recording MBID resolve to one identity even when their
    // text tags differ in spelling (different tag names/case, artist
    // credit variants). Manual decisions stay authoritative: only
    // `auto`-state tracks join. Fresh reads — the text pass may have
    // re-attached sources already.
    let tracks2: Vec<TrackRow> = load_tracks(pool).await;
    let track_by_id2: HashMap<String, TrackRow> =
        tracks2.into_iter().map(|t| (t.track_id.clone(), t)).collect();
    let sources2: Vec<SourceInfo> = load_sources(pool, local_roots).await;
    let mut by_mbid: HashMap<String, Vec<SourceInfo>> = HashMap::new();
    for s in &sources2 {
        let track = match track_by_id2.get(&s.track_id) {
            Some(t) => t,
            None => continue,
        };
        if track.dedupe_state != "auto" {
            continue;
        }
        if let Some(mbid) = track.recording_mbid.as_ref() {
            by_mbid.entry(mbid.clone()).or_default().push(s.clone());
        }
    }
    for (mbid, group) in by_mbid {
        // Nothing to resolve when every source already sits on one track.
        let distinct: std::collections::HashSet<&String> =
            group.iter().map(|s| &s.track_id).collect();
        if distinct.len() < 2 {
            continue;
        }
        cluster_and_merge(pool, &format!("mbid:{mbid}"), group, &mut report).await;
    }

    report
}

/// Cluster one bucket by probed duration (chained gap ≤ tolerance) and
/// merge clean multi-source clusters into the preferred source's track
/// (donor tracks tombstoned via `merged_into_id`, sources re-attached).
/// Missing/duration conflicts stay separate and open a review.
async fn cluster_and_merge(
    pool: &SqlitePool,
    key_display: &str,
    mut group: Vec<SourceInfo>,
    report: &mut DedupeReport,
) {
    group.sort_by(|a, b| a.duration_ms.cmp(&b.duration_ms));
    // Cluster by chained duration gap ≤ tolerance.
    let mut clusters: Vec<Vec<SourceInfo>> = Vec::new();
    let mut current: Vec<SourceInfo> = vec![group.remove(0)];
    for s in group {
        let rep = current[0].duration_ms;
        if (s.duration_ms - rep).abs() <= DURATION_TOLERANCE_MS {
            current.push(s);
        } else {
            clusters.push(std::mem::take(&mut current));
            current = vec![s];
        }
    }
    clusters.push(current);

    // Same key but durations beyond tolerance: stay separate + review.
    let spread = clusters.iter().map(|c| c.len()).filter(|n| *n > 1).count();
    if spread == 0 && clusters.len() > 1 {
        let ids: Vec<String> = clusters
            .iter()
            .flatten()
            .map(|s| s.track_id.clone())
            .collect::<std::collections::HashSet<String>>()
            .into_iter()
            .collect();
        if ids.len() > 1 {
            open_review(pool, "duration_conflict", &ids).await;
            report.review_opened += 1;
        }
        return;
    }

    for cluster in clusters {
        if cluster.len() < 2 {
            continue;
        }
        let target = match preferred_source(cluster.iter()) {
            Some(s) => s.track_id.clone(),
            None => continue,
        };
        for s in &cluster {
            if s.track_id == target {
                continue;
            }
            let _ = sqlx::query("UPDATE file_sources SET track_id = ? WHERE id = ?")
                .bind(&target)
                .bind(&s.source_id)
                .execute(pool)
                .await;
            let _ = sqlx::query(
                "UPDATE logical_tracks SET merged_into_id = ?, updated_at = ? \
                 WHERE id = ? AND merged_into_id IS NULL",
            )
            .bind(&target)
            .bind(now_ms())
            .bind(&s.track_id)
            .execute(pool)
            .await;
            report.merged_sources += 1;
        }
        let _ = sqlx::query(
            "UPDATE logical_tracks SET group_key = ?, updated_at = ? WHERE id = ?",
        )
        .bind(key_display)
        .bind(now_ms())
        .bind(&target)
        .execute(pool)
        .await;
        report.merged_groups += 1;
    }
}

async fn open_review(pool: &SqlitePool, reason: &str, track_ids: &[String]) {
    // One open review per identical reason+track set. Compared as sorted
    // sets so neither HashSet iteration order nor legacy rows (written
    // before ordering was normalized) can duplicate the same review.
    let mut sorted: Vec<String> = track_ids.to_vec();
    sorted.sort();
    let ids_json = serde_json::to_string(&sorted).unwrap_or_else(|_| "[]".to_string());
    let existing: Vec<(String,)> = sqlx::query_as(
        "SELECT track_ids FROM dedupe_review WHERE reason = ? AND status = 'open'",
    )
    .bind(reason)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for (existing_json,) in existing {
        let mut existing_sorted: Vec<String> =
            serde_json::from_str(&existing_json).unwrap_or_default();
        existing_sorted.sort();
        if existing_sorted == sorted {
            return;
        }
    }
    let _ = sqlx::query(
        "INSERT INTO dedupe_review (id, created_at, reason, track_ids) VALUES (?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(now_ms())
    .bind(reason)
    .bind(ids_json)
    .execute(pool)
    .await;
}

/// Load file sources for the given tracks, grouped by track id (admin review
/// view side-by-side display). `local_roots` marks local-vs-NAS sources for
/// the preferred-source ordering.
pub async fn sources_for_tracks(
    pool: &SqlitePool,
    track_ids: &[String],
    local_roots: &[String],
) -> HashMap<String, Vec<SourceInfo>> {
    let mut out: HashMap<String, Vec<SourceInfo>> = HashMap::new();
    for id in track_ids {
        let rows: Vec<SourceInfoRow> = sqlx::query_as::<_, SourceInfoRow>(
            "SELECT s.id AS source_id, s.track_id, s.rel_path, s.root_path, s.format, s.bitrate, \
             s.size_bytes, s.mtime, s.duration_ms, s.added_at, s.unavailable_at \
             FROM file_sources s WHERE s.track_id = ? ORDER BY s.rel_path",
        )
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        out.insert(
            id.clone(),
            rows.into_iter().map(|r| r.into_source(local_roots)).collect(),
        );
    }
    out
}

/// One file source by id (change: cue-segment-tracks): the streaming
/// resolution paths need the shared album file behind a segment track.
/// A segmented album file's `track_id` is NULL — it decodes as empty
/// here; segment callers override it with the logical owner.
/// Availability is NOT filtered (callers decide: serving requires an
/// available source, fingerprint reclamation must stay conservative).
pub async fn source_by_id(
    pool: &SqlitePool,
    source_id: &str,
    local_roots: &[String],
) -> Option<SourceInfo> {
    let row: Option<SourceInfoRow> = sqlx::query_as::<_, SourceInfoRow>(
        "SELECT s.id AS source_id, COALESCE(s.track_id, '') AS track_id, s.rel_path, \
         s.root_path, s.format, s.bitrate, s.size_bytes, s.mtime, s.duration_ms, \
         s.added_at, s.unavailable_at \
         FROM file_sources s WHERE s.id = ?",
    )
    .bind(source_id)
    .fetch_optional(pool)
    .await
    .unwrap_or(None);
    row.map(|r| r.into_source(local_roots))
}

/// A segment track's slice of its shared album file (change:
/// cue-segment-tracks): `(source, start_ms, end_ms)`. Ordinary tracks
/// (no `track_segments` row) resolve to `None`. The source's `track_id`
/// is overridden to the segment track — the logical owner — so registry
/// bookkeeping attributes artifacts to the segment.
pub async fn segment_source(
    pool: &SqlitePool,
    track_id: &str,
    local_roots: &[String],
) -> Option<(SourceInfo, i64, i64)> {
    let seg: (String, i64, i64) = sqlx::query_as(
        "SELECT file_source_id, start_ms, end_ms FROM track_segments WHERE track_id = ?",
    )
    .bind(track_id)
    .fetch_optional(pool)
    .await
    .unwrap_or(None)?;
    let (file_source_id, start_ms, end_ms) = seg;
    let mut info = source_by_id(pool, &file_source_id, local_roots).await?;
    info.track_id = track_id.to_string();
    Some((info, start_ms, end_ms))
}

/// Preferred playable source for one track, segment-aware (change:
/// cue-segment-tracks): ordinary tracks via the preferred-source order;
/// segment tracks via their shared album file (available only — a gone
/// album file means the segment is unplayable). `None` = unplayable.
pub async fn resolve_playable_source(
    pool: &SqlitePool,
    local_roots: &[String],
    track_id: &str,
) -> Option<SourceInfo> {
    let by_track = sources_for_tracks(pool, &[track_id.to_string()], local_roots).await;
    if let Some(chosen) =
        preferred_source(by_track.get(track_id).map(|v| v.as_slice()).unwrap_or_default())
    {
        return Some(chosen.clone());
    }
    let (info, _, _) = segment_source(pool, track_id, local_roots).await?;
    (!info.unavailable).then_some(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(
        source_id: &str,
        track_id: &str,
        rel_path: &str,
        format: Option<&str>,
        bitrate: Option<i64>,
        duration_ms: i64,
        local: bool,
    ) -> SourceInfo {
        SourceInfo {
            source_id: source_id.into(),
            track_id: track_id.into(),
            rel_path: rel_path.into(),
            root_path: if local { "/local".into() } else { "/nas".into() },
            format: format.map(|f| f.into()),
            bitrate,
            size_bytes: 1_000_000,
            mtime: 0,
            duration_ms,
            added_at: 0,
            local,
            unavailable: false,
        }
    }

    #[test]
    fn normalize_folds_case_diacritics_punctuation_keeps_suffixes() {
        assert_eq!(normalize("Mötley Crüe"), "motley crue");
        assert_eq!(normalize("  Guns   N'  Roses "), "guns n' roses");
        assert_eq!(normalize("Song (Live)"), "song (live)");
        assert_ne!(normalize("Song (Live)"), normalize("Song"));
    }

    #[test]
    fn preferred_source_order() {
        let lossy_hi = src("s1", "t1", "b.mp3", Some("mp3"), Some(320_000), 200_000, true);
        let lossless = src("s2", "t2", "a.flac", Some("flac"), None, 200_000, true);
        let lossy_lo_nas = src("s3", "t3", "c.mp3", Some("mp3"), Some(128_000), 200_000, false);
        let local_low = src("s4", "t4", "d.mp3", Some("mp3"), Some(128_000), 200_000, true);
        let chosen = preferred_source([&lossy_hi, &lossless, &lossy_lo_nas, &local_low]).unwrap();
        assert_eq!(chosen.source_id, "s2", "lossless first");
        let chosen2 = preferred_source([&lossy_hi, &lossy_lo_nas, &local_low]).unwrap();
        assert_eq!(chosen2.source_id, "s1", "higher bitrate among lossy");
        let chosen3 = preferred_source([&lossy_lo_nas, &local_low]).unwrap();
        assert_eq!(chosen3.source_id, "s4", "local over NAS at equal bitrate");
        let mut un = src("s5", "t5", "z.flac", Some("flac"), None, 200_000, true);
        un.unavailable = true;
        let chosen4 = preferred_source([&un, &local_low]).unwrap();
        assert_eq!(chosen4.source_id, "s4", "unavailable sources skipped");
    }

    #[tokio::test]
    async fn open_review_dedupes_order_insensitively() {
        let dir = std::env::temp_dir().join(format!("locast-review-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("r.db").to_str().unwrap())
            .await
            .unwrap();

        // Same track set in different orders (HashSet-style) + a legacy
        // unsorted row: all collapse to one open review.
        open_review(&pool, "duration_conflict", &["t2".into(), "t1".into()]).await;
        open_review(&pool, "duration_conflict", &["t1".into(), "t2".into()]).await;
        sqlx::query(
            "INSERT INTO dedupe_review (id, created_at, reason, track_ids) \
             VALUES ('legacy', 0, 'conflicting_groups', '[\"t2\",\"t1\"]')",
        )
        .execute(&pool)
        .await
        .unwrap();
        open_review(&pool, "conflicting_groups", &["t1".into(), "t2".into()]).await;

        let count: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM dedupe_review WHERE status = 'open'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count.0, 2, "one per reason, order-insensitive");
        let stored: (String,) = sqlx::query_as::<_, (String,)>(
            "SELECT track_ids FROM dedupe_review WHERE reason = 'duration_conflict'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored.0, r#"["t1","t2"]"#, "sorted on write");

        std::fs::remove_dir_all(&dir).ok();
    }
}
