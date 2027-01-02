//! Retention scoring for the warm set (change: degraded-mode-caching,
//! design Decision 5; task 4.1).
//!
//! The score answers one question for eviction (task 4.2): **which warm
//! tracks are the safest to lose?** It combines
//!
//! - **Newness** — decayed recency of the track's library addition
//!   (`file_sources.added_at`, most recent source wins), ~90-day window,
//!   exponential decay per the sequencer convention: the user's
//!   "newer additions win" preference.
//! - **Heat** — decayed aggregate listening signal **across users**,
//!   reusing the sequencer's ~30-day half-life convention and signal
//!   weights: completed plays positive, persistent likes positive
//!   (last-write-wins against `like_removed`), early skips mildly
//!   negative (capped at `skip_signal_cap`; late skips neutral).
//! - **Grace floor** — a track with **no history at all** (never played,
//!   no feedback) warmed within `grace_days` scores at least the level a
//!   brand-new addition gets from the newness component
//!   (`newness_weight * 1.0`). This is the newborn-trap guard: the
//!   backlog trickle warms oldest-last, so a just-warmed album would
//!   otherwise sit at the bottom of the eviction order with zero history
//!   and be amputated before anyone hears it. The floor is deliberately
//!   the *peak* newness level, not the track's own decayed newness —
//!   the latter would be a no-op (zero heat already leaves the score at
//!   `W_n * newness`) and would not protect old albums that the trickle
//!   reaches late. It expires after `grace_days`: an old, never-played
//!   track outside the grace window ranks below an old but loved one
//!   (spec scenario "Old but loved track survives").
//!
//! Scoring reads **fresh DB state** at eviction time (design Decision
//! 5): no periodic ranking pass, no cached ranks. Signals older than 10
//! half-lives are dropped at query time (< 0.1% residual weight).
//!
//! Production caller: the pressure-driven eviction (task 4.2,
//! [`crate::stream::StreamCache::enforce_pressure`]).

use std::collections::{HashMap, HashSet};

use sqlx::SqlitePool;

use crate::config::{CacheConfig, SequencerConfig};
use crate::sequencer;

/// Newness window (design Decision 5: "≈90-day window"), exponential
/// decay per [`crate::sequencer::decay`].
const NEWNESS_WINDOW_DAYS: u64 = 90;
/// Signal queries drop events older than this many heat half-lives
/// (residual weight < 0.1%).
const SIGNAL_HORIZON_HALF_LIVES: i64 = 10;
const DAY_MS: i64 = 86_400_000;

/// Score inputs, mapped from config at the call site: retention weights
/// and the grace window from `[cache]`, the signal magnitudes/thresholds
/// and the half-life from `[sequencer]` (one source of truth for the
/// signal convention — the radio and the reservoir score alike).
#[derive(Debug, Clone)]
pub struct ScoreParams {
    pub now_ms: i64,
    /// `[cache] newness_weight`
    pub newness_weight: f64,
    /// `[cache] heat_weight`
    pub heat_weight: f64,
    /// `[sequencer] decay_half_life_days` (~30-day convention)
    pub heat_half_life_days: u64,
    pub completed_weight: f64,
    pub like_weight: f64,
    /// Negative magnitude, applied per early-skip event.
    pub early_skip_weight: f64,
    pub early_skip_max_ms: i64,
    pub early_skip_ratio: f64,
    /// Negative floor on the per-track early-skip sum.
    pub skip_signal_cap: f64,
    /// `[cache] grace_days`
    pub grace_days: u64,
}

impl ScoreParams {
    pub fn new(cache: &CacheConfig, seq: &SequencerConfig, now_ms: i64) -> Self {
        Self {
            now_ms,
            newness_weight: cache.newness_weight,
            heat_weight: cache.heat_weight,
            heat_half_life_days: seq.decay_half_life_days,
            completed_weight: seq.completed_weight,
            like_weight: seq.like_weight,
            early_skip_weight: seq.early_skip_weight,
            early_skip_max_ms: seq.early_skip_max_ms,
            early_skip_ratio: seq.early_skip_ratio,
            skip_signal_cap: seq.skip_signal_cap,
            grace_days: cache.grace_days,
        }
    }
}

/// Raw per-track signals: DB facts, no math. Assembled by
/// [`score_tracks`]; unit tests synthesize them directly.
#[derive(Debug, Default, Clone)]
pub struct TrackSignals {
    /// Most recent library addition across the track's sources
    /// (`file_sources.added_at`); `None` when the track has no sources.
    pub added_at_ms: Option<i64>,
    /// Completed-play event timestamps, all users.
    pub completed_ts: Vec<i64>,
    /// **Early** skip event timestamps (the loader applies
    /// [`crate::sequencer::is_early_skip`]), all users.
    pub early_skip_ts: Vec<i64>,
    /// One timestamp per user whose persistent like currently stands
    /// (last-write-wins against `like_removed` by client time).
    pub liked_at_ms: Vec<i64>,
    /// The track has any play/feedback history at all — the grace floor
    /// applies only to tracks without any.
    pub has_history: bool,
    /// Most recent warm across the track's registry artifacts.
    pub warmed_at_ms: Option<i64>,
}

/// One scored track.
#[derive(Debug, Clone)]
pub struct TrackScore {
    pub track_id: String,
    pub score: f64,
}

/// The pure score (design Decision 5). Higher = safer to keep.
pub fn retention_score(sig: &TrackSignals, p: &ScoreParams) -> f64 {
    // Newness: decayed recency of library addition.
    let newness = sig
        .added_at_ms
        .map_or(0.0, |ts| sequencer::decay(p.now_ms - ts, NEWNESS_WINDOW_DAYS));

    // Heat: decayed cross-user listening signal.
    let mut heat = 0.0;
    for ts in &sig.completed_ts {
        heat += p.completed_weight * sequencer::decay(p.now_ms - *ts, p.heat_half_life_days);
    }
    for ts in &sig.liked_at_ms {
        heat += p.like_weight * sequencer::decay(p.now_ms - *ts, p.heat_half_life_days);
    }
    let mut skip = 0.0;
    for ts in &sig.early_skip_ts {
        skip += p.early_skip_weight * sequencer::decay(p.now_ms - *ts, p.heat_half_life_days);
    }
    // Cap the negativity (sequencer convention: skip sums floor at the
    // cap — a skip storm cannot bury a track).
    heat += skip.max(p.skip_signal_cap);

    let score = p.newness_weight * newness + p.heat_weight * heat;

    // Grace floor: never-played tracks warmed within the grace window
    // keep at least the peak-newness level (the newborn trap).
    if !sig.has_history {
        if let Some(warmed) = sig.warmed_at_ms {
            let age_days = (p.now_ms - warmed).max(0) as f64 / DAY_MS as f64;
            if age_days <= p.grace_days as f64 {
                return score.max(p.newness_weight);
            }
        }
    }
    score
}

/// Fetch raw signals for `ids` from the DB and score them. Output order
/// matches the input; unknown ids score 0 (no signals, no floor).
pub async fn score_tracks(
    pool: &SqlitePool,
    ids: &[String],
    p: &ScoreParams,
) -> anyhow::Result<Vec<TrackScore>> {
    let horizon_ms = (p.heat_half_life_days as i64)
        .saturating_mul(SIGNAL_HORIZON_HALF_LIVES)
        .saturating_mul(DAY_MS);
    let cutoff = p.now_ms.saturating_sub(horizon_ms);

    // Most recent library addition per track. Through the track_sources
    // view so segmented album files (NULL track_id) do not produce a NULL
    // group, and segment tracks score on their album file's added_at.
    let added: HashMap<String, i64> =
        sqlx::query_as::<_, (String, i64)>(
            "SELECT track_id, MAX(added_at) FROM track_sources GROUP BY track_id",
        )
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();

    // Completed plays (decayed horizon).
    let mut completed: HashMap<String, Vec<i64>> = HashMap::new();
    for (track_id, ts) in sqlx::query_as::<_, (String, i64)>(
        "SELECT track_id, event_ts FROM play_history \
         WHERE kind = 'completed' AND event_ts >= ?",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await?
    {
        completed.entry(track_id).or_default().push(ts);
    }

    // Any history at all (the floor exclusion): unbounded — a track
    // played once two years ago still "has history".
    let history: HashSet<String> = sqlx::query_as::<_, (String,)>(
        "SELECT track_id FROM play_history UNION SELECT track_id FROM feedback_events",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(id,)| id)
    .collect();

    // Early skips (decayed horizon; the early filter reuses the
    // sequencer predicate exactly).
    let mut early_skips: HashMap<String, Vec<i64>> = HashMap::new();
    for (track_id, ts, position, duration) in sqlx::query_as::<_, (String, i64, Option<i64>, Option<i64>)>(
        "SELECT track_id, client_ts, listened_position_ms, duration_ms FROM feedback_events \
         WHERE type = 'skip' AND client_ts >= ?",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await?
    {
        if sequencer::is_early_skip(position, duration, p.early_skip_max_ms, p.early_skip_ratio) {
            early_skips.entry(track_id).or_default().push(ts);
        }
    }

    // Persistent likes: last-write-wins per (user, track) by client
    // time; only users whose like currently stands contribute.
    let mut like_state: HashMap<(String, String), (bool, i64)> = HashMap::new();
    for (track_id, user_id, kind, ts) in sqlx::query_as::<_, (String, String, String, i64)>(
        "SELECT track_id, user_id, type, client_ts FROM feedback_events \
         WHERE type IN ('like', 'like_removed') AND client_ts >= ? ORDER BY client_ts",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await?
    {
        let entry = like_state.entry((track_id, user_id)).or_insert((false, ts));
        match kind.as_str() {
            "like" => *entry = (true, ts),
            _ => entry.0 = false,
        }
    }
    let mut liked: HashMap<String, Vec<i64>> = HashMap::new();
    for ((track_id, _user), (stands, ts)) in like_state {
        if stands {
            liked.entry(track_id).or_default().push(ts);
        }
    }

    // Most recent warm per track (registry).
    let warmed: HashMap<String, i64> = sqlx::query_as::<_, (String, i64)>(
        "SELECT track_id, MAX(warmed_at) FROM cache_artifacts GROUP BY track_id",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();

    Ok(ids
        .iter()
        .map(|id| {
            let sig = TrackSignals {
                added_at_ms: added.get(id).copied(),
                completed_ts: completed.get(id).cloned().unwrap_or_default(),
                early_skip_ts: early_skips.get(id).cloned().unwrap_or_default(),
                liked_at_ms: liked.get(id).cloned().unwrap_or_default(),
                has_history: history.contains(id),
                warmed_at_ms: warmed.get(id).copied(),
            };
            TrackScore {
                track_id: id.clone(),
                score: retention_score(&sig, p),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000_000;
    fn day(n: i64) -> i64 {
        n * DAY_MS
    }

    /// Default config weights: newness 1.0, heat 1.0, completed 0.2,
    /// like 1.0, early skip -1.0 (cap -2.0), grace 14d, half-life 30d.
    fn params() -> ScoreParams {
        let cfg = crate::config::Config::default();
        ScoreParams::new(&cfg.cache, &cfg.sequencer, NOW)
    }

    #[test]
    fn ordering_matches_newness_and_heat() {
        let p = params();
        // Fresh album, not yet played: newness ≈ 1.
        let fresh = TrackSignals {
            added_at_ms: Some(NOW - day(1)),
            ..Default::default()
        };
        // Old but loved: recent completed play carries it.
        let loved = TrackSignals {
            added_at_ms: Some(NOW - day(1000)),
            completed_ts: vec![NOW - day(2)],
            ..Default::default()
        };
        // Old and never played, warmed outside the grace window: bottom.
        let stale = TrackSignals {
            added_at_ms: Some(NOW - day(1000)),
            warmed_at_ms: Some(NOW - day(20)),
            ..Default::default()
        };
        let (sf, sl, ss) = (
            retention_score(&fresh, &p),
            retention_score(&loved, &p),
            retention_score(&stale, &p),
        );
        assert!(sf > sl, "fresh ({sf}) > loved ({sl})");
        assert!(sl > ss, "loved ({sl}) > stale ({ss})");
        assert!((sf - 0.9923).abs() < 0.01, "newness ≈ 2^(-1/90): {sf}");
        assert!((sl - 0.191).abs() < 0.01, "heat ≈ 0.2·2^(-2/30): {sl}");
        assert!(
            ss > 0.0 && ss < 0.001,
            "no signals, no floor: residual newness only: {ss}"
        );
    }

    #[test]
    fn early_skips_are_mildly_negative_and_capped() {
        let p = params();
        // Ten fresh early skips: raw sum ≈ -10, capped at -2.0.
        let many = TrackSignals {
            early_skip_ts: vec![NOW; 10],
            ..Default::default()
        };
        assert!(
            (retention_score(&many, &p) - (-2.0)).abs() < 1e-9,
            "skip storm floors at the cap"
        );
        // One skip is mild; the cap still orders storms below single
        // skippers.
        let few = TrackSignals {
            early_skip_ts: vec![NOW],
            ..Default::default()
        };
        assert!(retention_score(&few, &p) > retention_score(&many, &p));
        assert!((retention_score(&few, &p) - (-1.0)).abs() < 1e-9);
        // A capped storm sinks a fresh track below a stale clean one:
        // repeated early skips are hard evidence the track is not
        // wanted (the sequencer's −2.0 cap convention, reused).
        let storm = TrackSignals {
            added_at_ms: Some(NOW - day(1)),
            early_skip_ts: vec![NOW; 10],
            ..Default::default()
        };
        let stale_clean = TrackSignals {
            added_at_ms: Some(NOW - day(1000)),
            ..Default::default()
        };
        assert!(retention_score(&storm, &p) < retention_score(&stale_clean, &p));
    }

    #[test]
    fn newborn_floor_applies_and_expires() {
        let p = params();
        // Newborn: added 89 days ago (newness ≈ 0.503), warmed
        // yesterday, zero history.
        let newborn = TrackSignals {
            added_at_ms: Some(NOW - day(89)),
            warmed_at_ms: Some(NOW - day(1)),
            ..Default::default()
        };
        assert!(
            (retention_score(&newborn, &p) - 1.0).abs() < 1e-9,
            "floor lifts to the peak newness level"
        );
        // The trap it prevents: an old track with three fresh completed
        // plays (0.6) would outrank the newborn's raw 0.503.
        let loved = TrackSignals {
            completed_ts: vec![NOW; 3],
            ..Default::default()
        };
        let raw_newborn = TrackSignals {
            added_at_ms: Some(NOW - day(89)),
            ..Default::default()
        };
        assert!(
            retention_score(&loved, &p) > retention_score(&raw_newborn, &p),
            "without the floor the newborn would lose to the loved track"
        );
        assert!(retention_score(&newborn, &p) > retention_score(&loved, &p));
        // Grace expiry: warmed 15 days ago (> 14) — the floor is gone
        // and the ordering reverts (spec: old-but-loved survives).
        let expired = TrackSignals {
            added_at_ms: Some(NOW - day(89)),
            warmed_at_ms: Some(NOW - day(15)),
            ..Default::default()
        };
        assert!(retention_score(&expired, &p) < retention_score(&loved, &p));
        // History excludes the floor: one skip means "not never-played".
        let played = TrackSignals {
            added_at_ms: Some(NOW - day(89)),
            warmed_at_ms: Some(NOW - day(1)),
            has_history: true,
            early_skip_ts: vec![NOW],
            ..Default::default()
        };
        assert!(retention_score(&played, &p) < 1.0);
    }

    #[test]
    fn weight_changes_shift_ordering() {
        let p = params();
        // Moderately fresh (newness ≈ 0.794), never warmed (no floor).
        let freshish = TrackSignals {
            added_at_ms: Some(NOW - day(30)),
            ..Default::default()
        };
        let loved = TrackSignals {
            completed_ts: vec![NOW; 3],
            ..Default::default()
        };
        assert!(
            retention_score(&freshish, &p) > retention_score(&loved, &p),
            "default weights favor newness"
        );
        // Heat weight ×3 flips the ordering.
        let mut hot = params();
        hot.heat_weight = 3.0;
        assert!(retention_score(&freshish, &hot) < retention_score(&loved, &hot));
        // Zeroing the newness weight removes the component entirely.
        let mut cold = params();
        cold.newness_weight = 0.0;
        assert_eq!(retention_score(&freshish, &cold), 0.0);
    }

    #[tokio::test]
    async fn score_tracks_reads_database_state() {
        let dir = std::env::temp_dir().join(format!("locast-retention-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("r.db").to_str().unwrap())
            .await
            .unwrap();
        let u1 = crate::auth::create_user(&pool, "u1", "user").await.unwrap();
        let u2 = crate::auth::create_user(&pool, "u2", "user").await.unwrap();
        let now = crate::auth::now_ms_public();

        // fresh_liked: added now, completed play + standing like (u1),
        // registry row warmed now.
        crate::testkit::seed_playable_track(&pool, &dir, "fresh_liked", "s1", "a.wav", "A", "X", 60).await;
        sqlx::query(
            "INSERT INTO play_history (id, user_id, track_id, kind, event_ts) \
             VALUES (?, ?, 'fresh_liked', 'completed', ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&u1)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        for (user, kind) in [(&u1, "like"), (&u2, "like")] {
            sqlx::query(
                "INSERT INTO feedback_events (id, user_id, track_id, type, client_ts, received_ts) \
                 VALUES (?, ?, 'fresh_liked', ?, ?, ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(user)
            .bind(kind)
            .bind(now)
            .bind(now)
            .execute(&pool)
            .await
            .unwrap();
        }

        // fresh_unliked: like stands removed (last-write-wins ⇒ no like
        // heat) — newness alone.
        crate::testkit::seed_playable_track(&pool, &dir, "fresh_unliked", "s2", "b.wav", "B", "X", 60).await;
        for kind in ["like", "like_removed"] {
            sqlx::query(
                "INSERT INTO feedback_events (id, user_id, track_id, type, client_ts, received_ts) \
                 VALUES (?, ?, 'fresh_unliked', ?, ?, ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&u1)
            .bind(kind)
            .bind(now)
            .bind(now)
            .execute(&pool)
            .await
            .unwrap();
        }

        // old_skipped: added 400 days ago, one early skip (5s into a
        // 60s track), warmed 30 days ago (outside grace).
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, genre, created_at, updated_at) \
             VALUES ('old_skipped', 'X', 'Y', 'Z', 'Rock', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO file_sources (id, track_id, root_path, rel_path, format, encoding, \
             bitrate, size_bytes, mtime, fingerprint, duration_ms, added_at) \
             VALUES ('s3', 'old_skipped', '/r', 'c.wav', 'flac', 'flac', 0, 1000, 0, 'fp', 60000, ?)",
        )
        .bind(now - day(400))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO feedback_events (id, user_id, track_id, type, listened_position_ms, \
             duration_ms, client_ts, received_ts) \
             VALUES (?, ?, 'old_skipped', 'skip', 5000, 60000, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&u2)
        .bind(now - day(1))
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();

        let p = ScoreParams::new(
            &crate::config::Config::default().cache,
            &crate::config::Config::default().sequencer,
            now,
        );
        let scores = score_tracks(
            &pool,
            &[
                "fresh_liked".to_string(),
                "fresh_unliked".to_string(),
                "ghost".to_string(),
                "old_skipped".to_string(),
            ],
            &p,
        )
        .await
        .unwrap();
        let by_id: HashMap<String, f64> =
            scores.into_iter().map(|s| (s.track_id, s.score)).collect();

        // fresh_liked ≈ 1 (newness) + 0.2 (completed) + 2×1.0 (likes)
        let fl = by_id["fresh_liked"];
        assert!(fl > 2.9 && fl < 3.3, "fresh_liked ≈ 3.2: {fl}");
        // fresh_unliked: like cancelled ⇒ ≈ 1 + 0 = 1.0
        let fu = by_id["fresh_unliked"];
        assert!((fu - 1.0).abs() < 0.05, "like_removed cancels: {fu}");
        // ghost: unknown id ⇒ exactly 0.
        assert_eq!(by_id["ghost"], 0.0);
        // old_skipped: newness 2^(-400/90) ≈ 0.046 + skip ≈ -0.977
        let os = by_id["old_skipped"];
        assert!(os < -0.9 && os > -1.0, "old_skipped ≈ -0.93: {os}");
        // Ordering: liked > unliked > ghost > skip-negative.
        assert!(fl > fu && fu > by_id["ghost"] && by_id["ghost"] > os);

        std::fs::remove_dir_all(&dir).ok();
    }
}
