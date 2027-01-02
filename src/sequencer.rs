//! The `Sequencer` strategy interface and the pure, config-driven
//! `FeedbackRadioStrategy` (design.md Decision 6).
//!
//! Purity contract: [`FeedbackRadioStrategy::select`] is a pure function of
//! (catalog view, raw per-user events, selection context). The clock is
//! injected (`context.now_ms`); the RNG is a ChaCha seeded from
//! [`selection_seed`] (per user + selection sequence), so tests are fully
//! deterministic. All DB loading lives in the loader helpers at the bottom
//! (consumed by the queue service, task 4.3) — the strategy itself never
//! touches the database.
//!
//! Signal model (recomputed at selection time from raw events):
//! - explicit `like` = +`like_weight`, persistent until removed;
//! - explicit `dislike` = hard exclusion until removed (last-write-wins
//!   against `like` by client event time);
//! - completed play (native or imported, `play_history.kind = 'completed'`)
//!   = +`completed_weight` * 2^(-age/half-life) per event;
//! - early skip (`listened < early_skip_max_ms` OR `< early_skip_ratio` of
//!   duration) = `early_skip_weight` * decay per event, capped at
//!   `skip_signal_cap` per track; late skips are neutral;
//! - `partial` events contribute nothing (Decision 3) but count for the
//!   recent-repeat side;
//! - skip-streak tracks are retroactively neutralized (signal 0).
//!
//! Skip/like/dislike signals are read from feedback events (they carry the
//! skip context and the event UUID); `play_history` is read for completed
//! plays and recent-repeat only — a skip's play-history row is the same
//! event as its feedback row and must not be double-counted.
//!
//! Pick-based windows (cooldowns, recent-repeat picks, artist share cap,
//! context-shift counter, discovery guards) are computed over the
//! append-only `selection_events` log — never over pending queue rows
//! (Decision 6 "window basis"). Within one `select` call, picks are appended
//! to a working copy of that log so cooldowns apply across the batch.
//!
//! Pick→outcome linkage (discovery-skip detection, adaptive E) matches a
//! selection-log entry to a later skip feedback event of the same track by
//! time (`picked_at <= client_ts`); `picked_at` is server time and
//! `client_ts` client time, so MVP assumes approximately synchronized
//! clocks.

// The queue service (task 4.3) is the first production consumer of this
// module; until it lands some items are not yet constructed.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap};

// rand 0.10: `distributions` renamed to `distr`; WeightedIndex lives under
// `distr::weighted`; `gen_range`/`gen_bool` renamed to `random_range`/
// `random_bool`.
use rand::distr::weighted::WeightedIndex;
use rand::distr::Distribution as _;
use rand::rngs::StdRng;
// rand 0.10: random_range/random_bool live on the `RngExt` trait.
use rand::{RngExt, SeedableRng};
use serde_json::Value;

use crate::config::SequencerConfig;
use crate::repo::{FeedbackRow, PlayOutcomeRow, SelectionRow};

/// Bucket key for tracks whose genre is unknown from every source.
pub const UNKNOWN_GENRE: &str = "unknown";

const DAY_MS: i64 = 86_400_000;

/// One produced pick: a track id and its `pickReason` tag set (Decision 6:
/// `familiar | discovery | new-addition | floor | context-shift`, multiple
/// tags can apply to one pick).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    pub track_id: String,
    pub pick_reason: Vec<String>,
}

/// One catalog track as seen by the strategy: resolved metadata (manual
/// override > file tags > MB-enriched — resolution happens on the write
/// side, so the columns are already the resolved view) plus source
/// availability.
#[derive(Debug, Clone)]
pub struct CatalogTrack {
    pub id: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub title: Option<String>,
    /// May hold multiple genres separated by `,` or `;`.
    pub genre: Option<String>,
    pub year: Option<i64>,
    pub recording_mbid: Option<String>,
    pub artist_mbid: Option<String>,
    /// At least one file source is available.
    pub playable: bool,
    /// Earliest file-source `added_at` (min) — the "new library addition"
    /// basis (re-encoding a copy does not fake novelty).
    pub earliest_added_at: i64,
    /// Canonical (max across sources) probed duration in ms.
    pub duration_ms: i64,
}

/// Cached similar-artist hints (Decision 12 `mb_similar_artists`):
/// artist MBID -> similar artist names/MBIDs.
#[derive(Debug, Clone, Default)]
pub struct SimilarArtists {
    pub by_artist_mbid: HashMap<String, Vec<String>>,
}

impl SimilarArtists {
    /// Is `artist_mbid` (or its primary artist name) listed as similar to
    /// any artist in `liked_artists`?
    pub fn is_similar(
        &self,
        artist_mbid: Option<&str>,
        primary_artist: Option<&str>,
        liked_artists: &BTreeSet<String>,
    ) -> bool {
        let Some(mbid) = artist_mbid else {
            return false;
        };
        liked_artists.iter().any(|liked| {
            self.by_artist_mbid
                .get(liked)
                .is_some_and(|sims| {
                    sims.iter()
                        .any(|s| s == mbid || Some(s.as_str()) == primary_artist)
                })
        })
    }
}

/// Raw per-user event inputs, loaded scoped by the caller (repo.rs).
pub struct UserEvents<'a> {
    /// Feedback events ordered by (client_ts, received_ts, id).
    pub feedback: &'a [FeedbackRow],
    /// Playback outcomes ordered by (event_ts, id).
    pub plays: &'a [PlayOutcomeRow],
    /// Selection log ordered by sequence (the append-only pick log).
    pub selections: &'a [SelectionRow],
    /// Taste-only imported listens (Decision 13), pre-aggregated per
    /// genre from their enriched metadata: genre → (decayed weight sum,
    /// event count). Empty for users without imported history.
    pub taste_genres: &'a HashMap<String, (f64, f64)>,
}

/// Injected selection context: clock, batch size, deterministic seed, and
/// the cached similar-artist hints (optional).
pub struct SelectionContext<'a> {
    pub now_ms: i64,
    pub count: usize,
    /// Seed from [`selection_seed`] (per user + selection sequence).
    pub seed: [u8; 32],
    pub similar: Option<&'a SimilarArtists>,
    /// True while a library root is degraded (task-5.2 drill round 4b):
    /// the variety mechanisms (recent-repeat windows, artist cooldowns)
    /// relax — during an outage the candidate set is the cached one and
    /// those windows, fed by normal usage, can exhaust it entirely.
    /// Playability and dislikes still apply.
    pub degraded: bool,
}

/// Deterministic seed material: SHA-256 of `"{user_id}:{sequence}"` —
/// per-user isolation plus per-selection variation (Decision 6).
pub fn selection_seed(user_id: &str, sequence: i64) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(user_id.as_bytes());
    h.update(b":");
    h.update(sequence.to_be_bytes());
    h.finalize().into()
}

/// The pluggable sequencer interface (Decision 6):
/// `next(userId, context) -> trackId(s)`. Implementations load whatever raw
/// data they need (the pure [`FeedbackRadioStrategy`] does not); the queue
/// service (4.3) composes a DB-backed implementer around the strategy.
pub trait Sequencer: Send + Sync {
    fn next<'a>(
        &'a self,
        user_id: &'a str,
        context: &'a SelectionContext<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<Vec<Pick>>> + Send + 'a>,
    >;
}

// ---------------------------------------------------------------- helpers

/// Split a multi-valued metadata field (artists, genres) on `,` or `;`,
/// trimming and dropping empties.
fn split_multi(value: Option<&str>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    value
        .split([',', ';'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

pub(crate) fn decay(age_ms: i64, half_life_days: u64) -> f64 {
    let age_ms = age_ms.max(0) as f64;
    let half_life = (half_life_days as i64) as f64 * DAY_MS as f64;
    2f64.powf(-age_ms / half_life)
}

/// Early skip = listened `< early_skip_max_ms` OR `< early_skip_ratio` of
/// duration (base A). Unknown position => neutral (not early); unknown
/// duration => the absolute threshold alone applies.
///
/// Flat parameters (not `&SequencerConfig`) so the retention scorer
/// (degraded-mode-caching) reuses the exact predicate.
pub(crate) fn is_early_skip(
    position_ms: Option<i64>,
    duration_ms: Option<i64>,
    early_skip_max_ms: i64,
    early_skip_ratio: f64,
) -> bool {
    let Some(position) = position_ms else {
        return false;
    };
    if position < early_skip_max_ms {
        return true;
    }
    match duration_ms {
        Some(d) if d > 0 => (position as f64) < early_skip_ratio * (d as f64),
        _ => false,
    }
}

// ------------------------------------------------- per-track signal state

#[derive(Debug, Default, Clone)]
struct TrackSignals {
    liked: bool,
    disliked: bool,
    /// Sum of decayed early-skip weights (capped; streak-neutralized).
    skip_sum: f64,
    /// Sum of decayed completed-play weights (native + imported).
    completed_sum: f64,
    /// Signal events on this track (like-as-state + completed + early skips).
    signal_events: usize,
    positive_events: usize,
}

impl TrackSignals {
    /// Effective signal per track (Decision 6): like + completed + skip.
    fn effective(&self, cfg: &SequencerConfig) -> f64 {
        (if self.liked { cfg.like_weight } else { 0.0 }) + self.completed_sum + self.skip_sum
    }
}

/// Per-track parsed metadata view.
struct TrackView<'a> {
    track: &'a CatalogTrack,
    artists: Vec<String>,
    /// Primary (first-credit) artist: cooldowns + share cap attribution.
    primary_artist: Option<String>,
    genres: Vec<String>,
    /// Stage-1 bucket: the first genre, or the unknown bucket.
    bucket: String,
}

impl<'a> TrackView<'a> {
    fn new(track: &'a CatalogTrack) -> Self {
        let artists = split_multi(track.artist.as_deref());
        let primary_artist = artists.first().cloned();
        let genres = split_multi(track.genre.as_deref());
        let bucket = if genres.is_empty() {
            UNKNOWN_GENRE.to_string()
        } else {
            genres[0].clone()
        };
        Self {
            track,
            artists,
            primary_artist,
            genres,
            bucket,
        }
    }
}

/// Everything derived from the raw inputs once per `select` call. Owned
/// string keys keep the borrow checker simple at this scale.
struct Analysis<'a> {
    cfg: SequencerConfig,
    views: Vec<TrackView<'a>>,
    index: HashMap<String, usize>,
    signals: HashMap<String, TrackSignals>,
    effective: HashMap<String, f64>,
    inclination: HashMap<String, f64>,
    affinity: TagAffinities,
    /// Tracks in the trailing skip streak (signals retroactively neutral).
    streak_tracks: BTreeSet<String>,
    shift_active: bool,
    burst_genres: BTreeSet<String>,
    /// No feedback and no plays at all: cold-start track selection bonus.
    cold: bool,
}

/// Mutable per-call state: the working selection log (batch picks append to
/// it; pick-based windows read it, never pending queue rows).
struct Run<'a, 'b> {
    analysis: &'b Analysis<'a>,
    events: &'a UserEvents<'a>,
    context: &'a SelectionContext<'a>,
    working: Vec<SelectionRow>,
}

// ------------------------------------------------------------ the strategy

/// Pure, config-driven feedback-radio strategy (Decision 6).
pub struct FeedbackRadioStrategy {
    cfg: SequencerConfig,
}

impl FeedbackRadioStrategy {
    pub fn new(cfg: SequencerConfig) -> Self {
        Self { cfg }
    }

    /// Select up to `context.count` tracks. May return fewer when the
    /// catalog is exhausted by the hard filters (the queue service decides
    /// how to handle a short queue); never stalls or panics on an empty
    /// catalog.
    pub fn select(
        &self,
        catalog: &[CatalogTrack],
        events: &UserEvents<'_>,
        context: &SelectionContext<'_>,
    ) -> anyhow::Result<Vec<Pick>> {
        if context.count == 0 || catalog.is_empty() {
            return Ok(Vec::new());
        }
        let analysis = self.analyze(catalog, events, context);
        let mut run = Run {
            analysis: &analysis,
            events,
            context,
            working: events.selections.to_vec(),
        };

        let mut picks: Vec<Pick> = Vec::with_capacity(context.count);
        let mut rng = StdRng::from_seed(context.seed);
        for _ in 0..context.count {
            // Stage 1: genre bucket (runs for both familiar and discovery
            // picks, preserving the floor invariant).
            let (bucket, floor_driven) = self.stage1_genre(&analysis, &mut rng);
            // Discovery slot: Bernoulli E + deterministic counter guards,
            // evaluated after Stage-1 genre selection (Decision 6).
            let discovery = self.discovery_slot(&run, &mut rng);

            let pick = if discovery {
                self.discovery_pick(&run, &bucket, floor_driven, &mut rng)
            } else {
                self.familiar_pick(&run, &bucket, floor_driven, &mut rng)
            };
            match pick {
                Some(p) => {
                    run.working.push(SelectionRow {
                        seq: run.working.len() as i64 + 1,
                        track_id: p.track_id.clone(),
                        pick_reason: p.pick_reason.clone(),
                        picked_at: context.now_ms,
                    });
                    picks.push(p);
                }
                None => {
                    // Catalog exhausted by the hard filters for this pick:
                    // stop rather than stall (the queue service refills).
                    break;
                }
            }
        }
        Ok(picks)
    }

    // ---------------------------------------------------------- analysis

    fn analyze<'a>(
        &self,
        catalog: &'a [CatalogTrack],
        events: &UserEvents<'a>,
        context: &SelectionContext<'a>,
    ) -> Analysis<'a> {
        let cfg = self.cfg.clone();
        let views: Vec<TrackView<'a>> = catalog.iter().map(TrackView::new).collect();
        let index: HashMap<String, usize> = views
            .iter()
            .enumerate()
            .map(|(i, v)| (v.track.id.clone(), i))
            .collect();

        // ---- signals (recomputed at selection time from raw events) ----
        let mut signals: HashMap<String, TrackSignals> = HashMap::new();
        for view in &views {
            signals.insert(view.track.id.clone(), TrackSignals::default());
        }
        let duration_of = |track_id: &str| -> Option<i64> {
            index
                .get(track_id)
                .map(|&i| views[i].track.duration_ms)
        };
        for ev in events.feedback {
            let Some(sig) = signals.get_mut(ev.track_id.as_str()) else {
                continue; // feedback for a track outside the active catalog
            };
            match ev.event_type.as_str() {
                "like" => {
                    sig.liked = true;
                    sig.disliked = false;
                    sig.signal_events += 1;
                    sig.positive_events += 1;
                }
                "like_removed" => sig.liked = false,
                "dislike" => {
                    sig.disliked = true;
                    sig.liked = false;
                }
                "dislike_removed" => sig.disliked = false,
                "skip" => {
                    let duration = ev.duration_ms.or_else(|| duration_of(&ev.track_id));
                    if is_early_skip(
                        ev.listened_position_ms,
                        duration,
                        cfg.early_skip_max_ms,
                        cfg.early_skip_ratio,
                    ) {
                        let w = cfg.early_skip_weight
                            * decay(context.now_ms - ev.client_ts, cfg.decay_half_life_days);
                        sig.skip_sum += w;
                        sig.signal_events += 1;
                    }
                    // Late skips are neutral: no signal (but they break
                    // streaks — handled in the streak pass).
                }
                "partial" => {} // no preference signal (Decision 3)
                other => tracing::warn!(type = %other, "unknown feedback event type"),
            }
        }
        // Completed plays (native or imported) from play_history. Skip rows
        // there duplicate the feedback-event skip signal — not read here.
        for play in events.plays {
            if play.kind != "completed" {
                continue;
            }
            let Some(sig) = signals.get_mut(play.track_id.as_str()) else {
                continue;
            };
            let w = cfg.completed_weight
                * decay(context.now_ms - play.event_ts, cfg.decay_half_life_days);
            sig.completed_sum += w;
            sig.signal_events += 1;
            sig.positive_events += 1;
        }
        // Cap the per-track early-skip sum.
        for sig in signals.values_mut() {
            if sig.skip_sum < cfg.skip_signal_cap {
                sig.skip_sum = cfg.skip_signal_cap;
            }
        }

        // ---- skip-streak analysis (retroactive neutral + context shift) --
        let (streak_tracks, streak_last_ts) =
            self.analyze_streak(events, &views, &index, &cfg);
        if !streak_tracks.is_empty() {
            for track_id in &streak_tracks {
                if let Some(sig) = signals.get_mut(track_id.as_str()) {
                    sig.skip_sum = 0.0;
                }
            }
        }
        // Context shift active? Fewer than `context_shift_selections`
        // selections have happened since the streak's last event
        // (selection-log counter, not a refill counter).
        let shift_active = !streak_tracks.is_empty()
            && streak_last_ts.is_some_and(|last_ts| {
                events
                    .selections
                    .iter()
                    .filter(|s| s.picked_at >= last_ts)
                    .count()
                    < cfg.context_shift_selections
            });
        let burst_genres: BTreeSet<String> = if shift_active {
            streak_tracks
                .iter()
                .filter_map(|id| index.get(id))
                .flat_map(|&i| views[i].genres.iter().cloned())
                .collect()
        } else {
            BTreeSet::new()
        };

        let effective: HashMap<String, f64> = signals
            .iter()
            .map(|(id, sig)| (id.clone(), sig.effective(&cfg)))
            .collect();
        let inclination =
            self.genre_inclinations(&views, &signals, &effective, events.taste_genres);
        let affinity = self.tag_affinities(&views, &signals, &cfg);
        let cold = events.feedback.is_empty() && events.plays.is_empty();

        Analysis {
            cfg,
            views,
            index,
            signals,
            effective,
            inclination,
            affinity,
            streak_tracks: streak_tracks.into_iter().collect(),
            shift_active,
            burst_genres,
            cold,
        }
    }

    /// Trailing skip-streak over played/skipped events ordered by
    /// (client_ts, event UUID): `>= streak_min` consecutive early skips;
    /// completed plays, likes, and late skips break it; discovery early
    /// skips are ignored entirely (neither extend nor break). Returns the
    /// streak's track ids and its last event timestamp.
    fn analyze_streak(
        &self,
        events: &UserEvents<'_>,
        views: &[TrackView<'_>],
        index: &HashMap<String, usize>,
        cfg: &SequencerConfig,
    ) -> (Vec<String>, Option<i64>) {
        enum Item<'a> {
            Skip {
                ts: i64,
                id: &'a str,
                track: &'a str,
                early: bool,
                discovery: bool,
            },
            Breaker {
                ts: i64,
            },
        }
        let duration_of = |track_id: &str| -> Option<i64> {
            index
                .get(track_id)
                .map(|&i| views[i].track.duration_ms)
        };
        let mut stream: Vec<Item<'_>> = Vec::new();
        for ev in events.feedback {
            match ev.event_type.as_str() {
                "skip" => {
                    let duration = ev.duration_ms.or_else(|| duration_of(&ev.track_id));
                    let early = is_early_skip(
                        ev.listened_position_ms,
                        duration,
                        cfg.early_skip_max_ms,
                        cfg.early_skip_ratio,
                    );
                    let discovery =
                        self.pick_was_discovery(events.selections, &ev.track_id, ev.client_ts);
                    stream.push(Item::Skip {
                        ts: ev.client_ts,
                        id: &ev.event_id,
                        track: &ev.track_id,
                        early,
                        discovery,
                    });
                }
                "like" => stream.push(Item::Breaker { ts: ev.client_ts }),
                // Removals, dislikes, partials: transparent (not
                // played/skipped events).
                _ => {}
            }
        }
        for play in events.plays {
            if play.kind == "completed" {
                stream.push(Item::Breaker { ts: play.event_ts });
            }
        }
        stream.sort_by(|a, b| {
            let key = |item: &Item<'_>| match item {
                Item::Skip { ts, id, .. } => (*ts, id.to_string()),
                Item::Breaker { ts } => (*ts, String::new()),
            };
            key(a).cmp(&key(b))
        });

        let mut run: Vec<String> = Vec::new();
        let mut last_ts: Option<i64> = None;
        for item in &stream {
            match item {
                Item::Skip {
                    early,
                    discovery,
                    track,
                    ts,
                    ..
                } if *early && !*discovery => {
                    run.push(track.to_string());
                    last_ts = Some(*ts);
                }
                Item::Skip {
                    early: true,
                    discovery: true,
                    ..
                } => {} // discovery early skips: ignored entirely
                _ => {
                    // Completed play, like, or late skip: breaks the streak.
                    run.clear();
                    last_ts = None;
                }
            }
        }
        if run.len() >= cfg.streak_min {
            (run, last_ts)
        } else {
            (Vec::new(), None)
        }
    }

    /// Was the most recent selection of `track_id` at or before `client_ts`
    /// a discovery pick?
    fn pick_was_discovery(
        &self,
        selections: &[SelectionRow],
        track_id: &str,
        client_ts: i64,
    ) -> bool {
        selections
            .iter()
            .filter(|s| s.track_id == track_id && s.picked_at <= client_ts)
            .max_by_key(|s| s.seq)
            .is_some_and(|s| s.pick_reason.iter().any(|r| r == "discovery"))
    }

    /// Was this selection's track early-skipped afterwards? (Links the pick
    /// to its skip feedback event by track + time.)
    fn pick_early_skipped(&self, s: &SelectionRow, run: &Run<'_, '_>) -> bool {
        run.events
            .feedback
            .iter()
            .filter(|e| {
                e.event_type == "skip"
                    && e.track_id == s.track_id
                    && e.client_ts >= s.picked_at
            })
            .min_by_key(|e| (e.client_ts, e.event_id.clone()))
            .is_some_and(|e| {
                // Duration fallback: the track's canonical probed duration.
                let duration = e.duration_ms.or_else(|| {
                    run.analysis
                        .index
                        .get(&e.track_id)
                        .map(|&i| run.analysis.views[i].track.duration_ms)
                });
                is_early_skip(
                    e.listened_position_ms,
                    duration,
                    self.cfg.early_skip_max_ms,
                    self.cfg.early_skip_ratio,
                )
            })
    }

    // ------------------------------------------------ inclinations / affinity

    /// Per-genre-bucket inclination `I(g)`: decayed signal sum on tracks
    /// with genre g, normalized by sqrt(#signal events touching g);
    /// multi-genre tracks count 1/#genres per genre (Decision 6). The
    /// unknown bucket behaves like any other genre.
    fn genre_inclinations(
        &self,
        views: &[TrackView<'_>],
        signals: &HashMap<String, TrackSignals>,
        effective: &HashMap<String, f64>,
        taste_genres: &HashMap<String, (f64, f64)>,
    ) -> HashMap<String, f64> {
        let mut num: HashMap<String, f64> = HashMap::new();
        let mut den: HashMap<String, f64> = HashMap::new();
        for view in views {
            let Some(sig) = signals.get(&view.track.id) else {
                continue;
            };
            if sig.signal_events == 0 {
                continue; // neutral track: contributes nothing
            }
            let s = effective[&view.track.id];
            if view.genres.is_empty() {
                *num.entry(UNKNOWN_GENRE.to_string()).or_default() += s;
                *den.entry(UNKNOWN_GENRE.to_string()).or_default() += sig.signal_events as f64;
            } else {
                let share = 1.0 / view.genres.len() as f64;
                for g in &view.genres {
                    *num.entry(g.clone()).or_default() += s * share;
                    *den.entry(g.clone()).or_default() += sig.signal_events as f64 * share;
                }
            }
        }
        // Taste-only imported listens (Decision 13): genre-level
        // positives from their enriched metadata steer inclination
        // (and discovery grounding) toward those genres even without a
        // local track match.
        for (g, (w, events)) in taste_genres {
            *num.entry(g.clone()).or_default() += *w;
            *den.entry(g.clone()).or_default() += *events;
        }
        num.into_iter()
            .map(|(g, n)| {
                let d = den.get(&g).copied().unwrap_or(0.0);
                (g, if d > 0.0 { n / d.sqrt() } else { 0.0 })
            })
            .collect()
    }

    /// Tag affinity `affinity(f) = Σ(effective signal of tracks having f) /
    /// sqrt(#signal events touching f)`, active only after >= `affinity_gate`
    /// positive signals touch f (otherwise neutral). Multi-artist tracks
    /// contribute 1/#artists, multi-genre tracks 1/#genres (Decision 6
    /// attribution).
    fn tag_affinities(
        &self,
        views: &[TrackView<'_>],
        signals: &HashMap<String, TrackSignals>,
        cfg: &SequencerConfig,
    ) -> TagAffinities {
        let mut out = TagAffinities::default();
        let bump = |map: &mut BTreeMap<String, (f64, f64, f64)>,
                        key: String,
                        s: f64,
                        events: f64,
                        positive: f64| {
            let e = map.entry(key).or_default();
            e.0 += s;
            e.1 += events;
            e.2 += positive;
        };
        for view in views {
            let Some(sig) = signals.get(&view.track.id) else {
                continue;
            };
            if sig.signal_events == 0 {
                continue;
            }
            let s = sig.effective(cfg);
            let ev = sig.signal_events as f64;
            let pos = sig.positive_events as f64;
            if !view.artists.is_empty() {
                let share = 1.0 / view.artists.len() as f64;
                for a in &view.artists {
                    bump(&mut out.artist, a.clone(), s * share, ev * share, pos * share);
                }
            }
            if !view.genres.is_empty() {
                let share = 1.0 / view.genres.len() as f64;
                for g in &view.genres {
                    bump(&mut out.genre, g.clone(), s * share, ev * share, pos * share);
                }
            }
            if let Some(album) = view.track.album.as_deref() {
                bump(&mut out.album, album.to_string(), s, ev, pos);
            }
            if let Some(year) = view.track.year {
                bump(&mut out.year, year.to_string(), s, ev, pos);
            }
        }
        // Gate + normalize.
        let gate = cfg.affinity_gate as f64;
        for map in [
            &mut out.artist,
            &mut out.genre,
            &mut out.album,
            &mut out.year,
        ] {
            for (_key, entry) in map.iter_mut() {
                if entry.2 < gate || entry.1 <= 0.0 {
                    entry.0 = 0.0; // neutral below the gate
                } else {
                    entry.0 /= entry.1.sqrt();
                }
            }
        }
        out
    }

    // ------------------------------------------------------------- stage 1

    /// Stage 1 — genre bucket: `p(g) = F/G + (1-F) * capped_softmax(I(g)/T)`
    /// with the context-shift factor applied to burst genres' inclination
    /// term. Returns the sampled bucket and whether it was floor-driven
    /// (no positive inclination in it).
    fn stage1_genre(
        &self,
        analysis: &Analysis<'_>,
        rng: &mut StdRng,
    ) -> (String, bool) {
        let cfg = &analysis.cfg;
        // G = all genre buckets in the catalog (floor covers all of them).
        let mut buckets: BTreeSet<String> = BTreeSet::new();
        for view in &analysis.views {
            buckets.insert(view.bucket.clone());
        }
        if buckets.is_empty() {
            return (UNKNOWN_GENRE.to_string(), true);
        }
        let g = buckets.len() as f64;

        // Inclination term with context shift + temperature.
        let j: Vec<(&str, f64)> = buckets
            .iter()
            .map(|b| {
                let mut i = analysis.inclination.get(b).copied().unwrap_or(0.0);
                if analysis.burst_genres.contains(b) {
                    i *= cfg.context_shift_factor;
                }
                (b.as_str(), i / cfg.genre_temperature)
            })
            .collect();

        // Capped softmax (50% max share, excess redistributed), then the
        // uniform floor across all G genres.
        let capped = capped_softmax(&j, cfg.genre_max_share);
        let floor_p = cfg.genre_floor / g;
        let incl_p = 1.0 - cfg.genre_floor;
        let mut cum = 0.0;
        let mut table: Vec<(String, f64)> = Vec::new();
        for (b, _) in &j {
            cum += floor_p + incl_p * capped.get(b).copied().unwrap_or(0.0);
            table.push((b.to_string(), cum));
        }
        let r = rng.random_range(0.0..1.0);
        let chosen = table
            .iter()
            .find(|(_, c)| r <= *c)
            .or(table.last())
            .map(|(b, _)| b.clone())
            .unwrap_or_else(|| buckets.iter().next().cloned().unwrap());
        let floor_driven = analysis.inclination.get(&chosen).copied().unwrap_or(0.0) <= 0.0;
        (chosen, floor_driven)
    }

    // ------------------------------------------------------- shared filters

    /// Hard filters shared by both stages (Decision 6): playable, not
    /// disliked, not a recent repeat (in the last N selected picks OR
    /// played within the last D days counting synced offline plays by
    /// client event time), and the artist cooldowns (max 1 per primary
    /// artist in the last 3 selected picks, max 2 in the last 8 — the
    /// "artist/album cooldown" rule; its parenthetical defines it per
    /// primary artist).
    fn eligible(&self, run: &Run<'_, '_>, view: &TrackView<'_>) -> bool {
        let cfg = &run.analysis.cfg;
        if !view.track.playable {
            return false;
        }
        if run
            .analysis
            .signals
            .get(&view.track.id)
            .is_some_and(|sig| sig.disliked)
        {
            return false;
        }
        // Variety mechanisms relax while degraded (task-5.2 drill round
        // 4b): the outage candidate set is the cached one, and the repeat/
        // cooldown windows — fed by normal usage (played-and-skipped
        // favorites) — can exhaust it entirely, leaving the queue empty
        // during an outage. Playability (above) and dislikes still apply.
        if !run.context.degraded {
            // Recent-repeat: last N selected picks.
            let n = cfg.recent_repeat_picks.min(run.working.len());
            if n > 0
                && run.working[run.working.len() - n..]
                    .iter()
                    .any(|s| s.track_id == view.track.id)
            {
                return false;
            }
            // Recent-repeat: played within the last D days (any outcome
            // kind — partials count per Decision 3; skips count as plays).
            let since = run.context.now_ms - (cfg.recent_repeat_days as i64) * DAY_MS;
            if run
                .events
                .plays
                .iter()
                .any(|p| p.track_id == view.track.id && p.event_ts >= since)
            {
                return false;
            }
            // Artist cooldowns on the primary artist over the pick windows.
            if let Some(artist) = &view.primary_artist {
                let artist = artist.clone();
                let count_in = |window: usize| -> usize {
                    let w = window.min(run.working.len());
                    if w == 0 {
                        return 0;
                    }
                    run.working[run.working.len() - w..]
                        .iter()
                        .filter(|s| self.primary_artist_of(run, &s.track_id).as_deref() == Some(artist.as_str()))
                        .count()
                };
                if count_in(cfg.artist_cooldown_window) >= cfg.artist_cooldown_max {
                    return false;
                }
                if count_in(cfg.artist_cooldown_window2) >= cfg.artist_cooldown_max2 {
                    return false;
                }
            }
        }
        true
    }

    /// Primary artist of a selection-log track id (None when the track is
    /// no longer in the active catalog).
    fn primary_artist_of(&self, run: &Run<'_, '_>, track_id: &str) -> Option<String> {
        run.analysis
            .index
            .get(track_id)
            .and_then(|&i| run.analysis.views[i].primary_artist.clone())
    }

    /// Deterministic candidate pool -> one pick: sort by score desc (track
    /// id asc tie-break), apply the distinct-artist rotation cap while
    /// assembling the top-K pool, then weighted-random with weight
    /// `max(score, 0)^2 + 0.01` (Decision 6).
    fn weighted_pick(
        &self,
        run: &Run<'_, '_>,
        scored: Vec<(f64, &TrackView<'_>)>,
        tags: Vec<String>,
        rng: &mut StdRng,
    ) -> Option<Pick> {
        let cfg = &run.analysis.cfg;
        let mut scored = scored;
        scored.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| a.1.track.id.cmp(&b.1.track.id))
        });
        // Distinct-artist rotation: per-primary-artist cap in the pool.
        let mut per_artist: HashMap<String, usize> = HashMap::new();
        let mut pool: Vec<(f64, &TrackView<'_>)> = Vec::new();
        for item in scored {
            let key = item
                .1
                .primary_artist
                .clone()
                .unwrap_or_else(|| format!("\u{0}{}", item.1.track.id));
            let n = per_artist.entry(key).or_default();
            if *n >= cfg.top_k_per_artist {
                continue;
            }
            *n += 1;
            pool.push(item);
            if pool.len() >= cfg.top_k {
                break;
            }
        }
        let weights: Vec<f64> = pool.iter().map(|(s, _)| s.max(0.0).powi(2) + 0.01).collect();
        let dist = WeightedIndex::new(&weights).ok()?;
        let chosen = pool.get(dist.sample(rng))?.1.track.id.clone();
        Some(Pick {
            track_id: chosen,
            pick_reason: tags,
        })
    }

    // ------------------------------------------------------------- stage 2

    fn familiar_pick(
        &self,
        run: &Run<'_, '_>,
        bucket: &str,
        floor_driven: bool,
        rng: &mut StdRng,
    ) -> Option<Pick> {
        // Chosen genre first, then next-best genres by inclination, then
        // the global pool (fall back rather than stall — Decision 6).
        let mut order: Vec<String> = run
            .analysis
            .views
            .iter()
            .map(|v| v.bucket.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        order.sort_by(|a, b| {
            let ia = run.analysis.inclination.get(a).copied().unwrap_or(0.0);
            let ib = run.analysis.inclination.get(b).copied().unwrap_or(0.0);
            ib.total_cmp(&ia).then_with(|| b.cmp(a))
        });
        order.retain(|g| g != bucket);
        order.insert(0, bucket.to_string());

        for genre in &order {
            let scored: Vec<(f64, &TrackView<'_>)> = run
                .analysis
                .views
                .iter()
                .filter(|v| v.bucket == *genre)
                .filter(|v| self.eligible(run, v))
                .map(|v| (self.familiar_score(run, v, rng), v))
                .collect();
            if scored.is_empty() {
                continue;
            }
            // Floor tag: the chosen bucket keeps Stage-1's verdict; a
            // fallback genre is floor-driven when it has no inclination.
            let floor = if genre == bucket {
                floor_driven
            } else {
                run.analysis.inclination.get(genre).copied().unwrap_or(0.0) <= 0.0
            };
            let tags = pick_tags(false, floor, run.analysis.shift_active);
            return self.weighted_pick(run, scored, tags, rng);
        }
        // Global pool: any eligible track regardless of genre.
        let scored: Vec<(f64, &TrackView<'_>)> = run
            .analysis
            .views
            .iter()
            .filter(|v| self.eligible(run, v))
            .map(|v| (self.familiar_score(run, v, rng), v))
            .collect();
        if scored.is_empty() {
            return None;
        }
        self.weighted_pick(
            run,
            scored,
            pick_tags(false, false, run.analysis.shift_active),
            rng,
        )
    }

    /// Stage-2 track score (Decision 6):
    /// `1.0 + 1.5*signal + Σ w(f)*affinity(f) + Uniform(0, noise_max)`
    /// (+ cold-start completeness/recency bonus; × share-cap penalty).
    fn familiar_score(&self, run: &Run<'_, '_>, view: &TrackView<'_>, rng: &mut StdRng) -> f64 {
        let cfg = &run.analysis.cfg;
        let s = run.analysis.effective[&view.track.id];
        let mut score = 1.0 + 1.5 * s;
        // Tag affinity contributions (weights per Decision 6; multi-value
        // fields contribute 1/#values per credited value).
        if !view.artists.is_empty() {
            let share = 1.0 / view.artists.len() as f64;
            let sum: f64 = view
                .artists
                .iter()
                .map(|a| {
                    run.analysis
                        .affinity
                        .artist
                        .get(a)
                        .map(|(v, _, _)| *v)
                        .unwrap_or(0.0)
                })
                .sum();
            score += cfg.affinity_artist_w * sum * share;
        }
        if !view.genres.is_empty() {
            let share = 1.0 / view.genres.len() as f64;
            let sum: f64 = view
                .genres
                .iter()
                .map(|g| {
                    run.analysis
                        .affinity
                        .genre
                        .get(g)
                        .map(|(v, _, _)| *v)
                        .unwrap_or(0.0)
                })
                .sum();
            score += cfg.affinity_genre_w * sum * share;
        }
        if let Some(album) = &view.track.album {
            score += cfg.affinity_album_w
                * run
                    .analysis
                    .affinity
                    .album
                    .get(album)
                    .map(|(v, _, _)| *v)
                    .unwrap_or(0.0);
        }
        if let Some(year) = view.track.year {
            score += cfg.affinity_year_w
                * run
                    .analysis
                    .affinity
                    .year
                    .get(&year.to_string())
                    .map(|(v, _, _)| *v)
                    .unwrap_or(0.0);
        }
        // Cold start: favor metadata completeness + recent additions.
        if run.analysis.cold {
            let completeness = (view.track.artist.is_some() as u8
                + view.track.album.is_some() as u8
                + !view.genres.is_empty() as u8
                + view.track.year.is_some() as u8)
                as f64
                / 4.0;
            let age_days =
                ((run.context.now_ms - view.track.earliest_added_at).max(0) as f64) / DAY_MS as f64;
            let recency = (1.0 - age_days / 90.0).max(0.0).min(1.0);
            score += 0.25 * completeness + 0.25 * recency;
        }
        // Exploration noise: fresh Uniform(0, noise_max) per candidate per
        // selection (draw order: deterministic candidate iteration).
        score += rng.random_range(0.0..cfg.noise_max);
        // Long-term soft artist share cap: score × penalty beyond the cap
        // over the last N selected picks (never a hard block).
        if let Some(artist) = &view.primary_artist {
            let w = cfg.share_window.min(run.working.len());
            if w > 0 {
                let artist = artist.clone();
                let count = run.working[run.working.len() - w..]
                    .iter()
                    .filter(|s| {
                        self.primary_artist_of(run, &s.track_id).as_deref() == Some(artist.as_str())
                    })
                    .count() as f64;
                if count / (w as f64) > cfg.artist_share_cap {
                    score *= cfg.artist_share_penalty;
                }
            }
        }
        score
    }

    // ----------------------------------------------------------- discovery

    /// Discovery slot decision: deterministic counter guards first (force
    /// familiar after `force_familiar_after` consecutive discovery picks;
    /// force discovery after `ceil(1/E) - 1` consecutive familiar picks),
    /// then Bernoulli E (adapted, debounced).
    fn discovery_slot(&self, run: &Run<'_, '_>, rng: &mut StdRng) -> bool {
        let cfg = &run.analysis.cfg;
        let e = self.adaptive_e(run);
        let mut trailing_discovery = 0;
        for s in run.working.iter().rev() {
            if s.pick_reason.iter().any(|r| r == "discovery") {
                trailing_discovery += 1;
            } else {
                break;
            }
        }
        let mut trailing_familiar = 0;
        for s in run.working.iter().rev() {
            if s.pick_reason.iter().any(|r| r == "familiar") {
                trailing_familiar += 1;
            } else {
                break;
            }
        }
        if trailing_discovery >= cfg.force_familiar_after {
            return false;
        }
        let force_after = ((1.0 / e).ceil() as usize).saturating_sub(1);
        if trailing_familiar >= force_after {
            return true;
        }
        rng.random_bool(e)
    }

    /// Adaptive exploration E (bounded, debounced — Decision 6): over the
    /// last W discovery picks, early-skip ratio >= high -> E_min; <= low ->
    /// E_max; otherwise E_base. A change requires two consecutive windows
    /// agreeing.
    fn adaptive_e(&self, run: &Run<'_, '_>) -> f64 {
        let cfg = &run.analysis.cfg;
        let w = cfg.discovery_adapt_window;
        let picks: Vec<&SelectionRow> = run
            .working
            .iter()
            .rev()
            .filter(|s| s.pick_reason.iter().any(|r| r == "discovery"))
            .collect();
        // Chronological order.
        let picks: Vec<&&SelectionRow> = picks.iter().rev().collect();
        if picks.len() < 2 * w {
            return cfg.discovery_e;
        }
        let window_e = |window: &[&&SelectionRow]| -> f64 {
            let early = window
                .iter()
                .filter(|s| self.pick_early_skipped(s, run))
                .count();
            let ratio = early as f64 / w as f64;
            if ratio >= cfg.discovery_skip_high {
                cfg.discovery_e_min
            } else if ratio <= cfg.discovery_skip_low {
                cfg.discovery_e_max
            } else {
                cfg.discovery_e
            }
        };
        let n = picks.len();
        let e1 = window_e(&picks[n - w..]);
        let e2 = window_e(&picks[n - 2 * w..n - w]);
        if (e1 - e2).abs() < f64::EPSILON {
            e1
        } else {
            cfg.discovery_e
        }
    }

    /// Discovery pick within the Stage-1 genre (Decision 6): novelty
    /// buckets with the fallback chain unexplored -> rediscovered ->
    /// new-addition -> familiar (in genre), then global novelty, then
    /// global familiar. Score: base + genre inclination bonus + novelty
    /// bonus + similarity bonus - familiarity penalty + jitter, subject to
    /// the same hard filters as Stage 2.
    fn discovery_pick(
        &self,
        run: &Run<'_, '_>,
        bucket: &str,
        floor_driven: bool,
        rng: &mut StdRng,
    ) -> Option<Pick> {
        let cfg = run.analysis.cfg.clone();
        let state = self.artist_state(run);
        let now = run.context.now_ms;

        // Liked artists (for the similarity bonus), from current like state.
        let liked_artists: BTreeSet<String> = run
            .analysis
            .views
            .iter()
            .filter(|v| {
                run.analysis
                    .signals
                    .get(&v.track.id)
                    .is_some_and(|sig| sig.liked)
            })
            // Both key spaces: cached hints are keyed by artist MBID,
            // while the similar lists compare names — index both.
            .flat_map(|v| {
                let mut out = Vec::new();
                if let Some(mbid) = v.track.artist_mbid.as_ref() {
                    out.push(mbid.clone());
                }
                if let Some(name) = v.primary_artist.clone() {
                    out.push(name);
                }
                out
            })
            .collect();

        // Fallback chain (Decision 6): unexplored -> rediscovered ->
        // new-addition -> familiar (all in genre), then global novelty,
        // then global familiar.
        let chains: [(&str, Novelty); 6] = [
            ("in-genre", Novelty::Unexplored),
            ("in-genre", Novelty::Rediscovered),
            ("in-genre", Novelty::NewAddition),
            ("in-genre", Novelty::None),
            ("global", Novelty::Any),
            ("global", Novelty::None),
        ];
        for (scope, kind) in chains {
            let mut scored: Vec<(f64, &TrackView<'_>)> = Vec::new();
            for view in &run.analysis.views {
                if scope == "in-genre" && view.bucket != bucket {
                    continue;
                }
                if !self.eligible(run, view) {
                    continue;
                }
                let is_un = state.is_unexplored(view, now);
                let is_red = state.is_rediscovered(view, now, &cfg);
                let is_new = state.is_new_addition(view, now, &cfg);
                // Chain-step filter.
                let pass = match kind {
                    Novelty::Unexplored => is_un,
                    Novelty::Rediscovered => is_red,
                    Novelty::NewAddition => is_new,
                    Novelty::Any => is_un || is_red || is_new,
                    Novelty::None => true,
                };
                if !pass {
                    continue;
                }
                // Discovery score: base + genre inclination bonus + novelty
                // bonus + similarity bonus - familiarity penalty + jitter.
                let mut score = cfg.discovery_base;
                if scope == "in-genre" || kind == Novelty::Any {
                    // Genre inclination bonus: new bands in preferred genres.
                    score += (0.25
                        * run
                            .analysis
                            .inclination
                            .get(&view.bucket)
                            .copied()
                            .unwrap_or(0.0)
                            .max(0.0))
                        .min(0.5);
                }
                if is_un {
                    score += cfg.novelty_unexplored;
                } else if is_red {
                    score += cfg.novelty_rediscovered;
                } else if is_new {
                    score += cfg.novelty_new_addition;
                }
                if let Some(sim) = run.context.similar {
                    if sim.is_similar(
                        view.track.artist_mbid.as_deref(),
                        view.primary_artist.as_deref(),
                        &liked_artists,
                    ) {
                        score += cfg.similarity_bonus;
                    }
                }
                let related = self.related_events(run, view);
                score -= cfg.familiarity_penalty * (related as f64 / 5.0).min(1.0);
                // Jitter drawn per candidate (deterministic order).
                score += rng.random_range(0.0..cfg.discovery_jitter);
                scored.push((score, view));
            }
            if scored.is_empty() {
                continue;
            }
            let mut tags = pick_tags(
                true,
                floor_driven && scope == "in-genre",
                run.analysis.shift_active,
            );
            let pick = self.weighted_pick(run, scored, tags, rng)?;
            // Tag the winning track when it came from the new-addition
            // bucket (multiple tags can apply to one pick).
            if run
                .analysis
                .index
                .get(&pick.track_id)
                .is_some_and(|&i| state.is_new_addition(&run.analysis.views[i], now, &cfg))
            {
                tags = pick.pick_reason.clone();
                if !tags.iter().any(|t| t == "new-addition") {
                    tags.insert(1, "new-addition".to_string());
                }
                return Some(Pick {
                    track_id: pick.track_id,
                    pick_reason: tags,
                });
            }
            return Some(pick);
        }
        None
    }

    fn related_events(&self, run: &Run<'_, '_>, view: &TrackView<'_>) -> usize {
        let artist = view.primary_artist.as_deref();
        let track_ids: BTreeSet<&str> = run
            .analysis
            .views
            .iter()
            .filter(|v| artist.is_some() && v.primary_artist.as_deref() == artist)
            .map(|v| v.track.id.as_str())
            .chain(std::iter::once(view.track.id.as_str()))
            .collect();
        run.events
            .feedback
            .iter()
            .filter(|e| track_ids.contains(e.track_id.as_str()))
            .count()
            + run
                .events
                .plays
                .iter()
                .filter(|p| track_ids.contains(p.track_id.as_str()))
                .count()
    }

    /// Per-user artist state for the novelty buckets (Decision 6): history,
    /// positive history, last play, and the ~30-day novelty retry cooldown
    /// after an early-skipped discovery pick.
    fn artist_state(&self, run: &Run<'_, '_>) -> ArtistState {
        let cfg = &run.analysis.cfg;
        let mut state = ArtistState::default();
        let artist_of = |track_id: &str| -> Option<String> {
            run.analysis
                .index
                .get(track_id)
                .and_then(|&i| run.analysis.views[i].primary_artist.clone())
        };
        for ev in run.events.feedback {
            let Some(artist) = artist_of(&ev.track_id) else {
                continue;
            };
            state.has_history.insert(artist.clone());
            if ev.event_type == "like" {
                state.has_positive.insert(artist);
            }
        }
        for play in run.events.plays {
            let Some(artist) = artist_of(&play.track_id) else {
                continue;
            };
            state.has_history.insert(artist.clone());
            if play.kind == "completed" {
                state.has_positive.insert(artist.clone());
            }
            let entry = state.last_play.entry(artist).or_insert(play.event_ts);
            if play.event_ts > *entry {
                *entry = play.event_ts;
            }
        }
        // Retry cooldown: an artist whose discovery pick was early-skipped
        // is excluded from novelty re-selection for ~retry_cooldown_days.
        for s in &run.working {
            if !s.pick_reason.iter().any(|r| r == "discovery") {
                continue;
            }
            if self.pick_early_skipped(s, run) {
                if let Some(artist) = artist_of(&s.track_id) {
                    let until = s.picked_at + (cfg.retry_cooldown_days as i64) * DAY_MS;
                    let entry = state.retry_until.entry(artist).or_insert(until);
                    if until > *entry {
                        *entry = until;
                    }
                }
            }
        }
        state
    }
}

#[derive(Default)]
struct ArtistState {
    has_history: BTreeSet<String>,
    has_positive: BTreeSet<String>,
    last_play: BTreeMap<String, i64>,
    retry_until: BTreeMap<String, i64>,
}

impl ArtistState {
    fn in_retry_cooldown(&self, artist: &str, now: i64) -> bool {
        self.retry_until.get(artist).is_some_and(|&until| until > now)
    }

    fn is_unexplored(&self, view: &TrackView<'_>, now: i64) -> bool {
        // Zero play/feedback history for this user. Unattributable tracks
        // (no artist) are never "unexplored" — history is artist-based.
        let Some(artist) = &view.primary_artist else {
            return false;
        };
        !self.has_history.contains(artist) && !self.in_retry_cooldown(artist, now)
    }

    fn is_rediscovered(&self, view: &TrackView<'_>, now: i64, cfg: &SequencerConfig) -> bool {
        // Positive history but no play in > rediscover_days.
        let Some(artist) = &view.primary_artist else {
            return false;
        };
        if self.in_retry_cooldown(artist, now) || !self.has_positive.contains(artist) {
            return false;
        }
        self.last_play
            .get(artist)
            .map(|&ts| ts < now - (cfg.rediscover_days as i64) * DAY_MS)
            .unwrap_or(true)
    }

    fn is_new_addition(&self, view: &TrackView<'_>, now: i64, cfg: &SequencerConfig) -> bool {
        // min(source.added_at) within ~new_addition_days; the artist retry
        // cooldown also excludes new additions by that artist.
        if let Some(artist) = &view.primary_artist {
            if self.in_retry_cooldown(artist, now) {
                return false;
            }
        }
        view.track.earliest_added_at >= now - (cfg.new_addition_days as i64) * DAY_MS
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Novelty {
    Unexplored,
    Rediscovered,
    NewAddition,
    Any,
    None,
}

fn pick_tags(discovery: bool, floor_driven: bool, shift_active: bool) -> Vec<String> {
    let mut tags = vec![if discovery { "discovery" } else { "familiar" }.to_string()];
    if floor_driven {
        tags.push("floor".to_string());
    }
    if shift_active {
        tags.push("context-shift".to_string());
    }
    tags
}

#[derive(Default)]
struct TagAffinities {
    artist: BTreeMap<String, (f64, f64, f64)>,
    genre: BTreeMap<String, (f64, f64, f64)>,
    album: BTreeMap<String, (f64, f64, f64)>,
    year: BTreeMap<String, (f64, f64, f64)>,
}

/// Capped softmax over (key, logit) pairs: shares capped at `cap` with the
/// excess redistributed among the rest (water-filling).
fn capped_softmax<'a>(values: &[(&'a str, f64)], cap: f64) -> HashMap<&'a str, f64> {
    let mut out: HashMap<&'a str, f64> = HashMap::new();
    if values.is_empty() {
        return out;
    }
    let mut active: Vec<(&'a str, f64)> = values.to_vec();
    let mut pinned_total = 0.0;
    loop {
        if active.is_empty() {
            break;
        }
        let max_logit = active.iter().map(|(_, v)| *v).fold(f64::NEG_INFINITY, f64::max);
        let exps: Vec<f64> = active.iter().map(|(_, v)| (v - max_logit).exp()).collect();
        let sum: f64 = exps.iter().sum();
        let probs: Vec<f64> = exps.iter().map(|e| e / sum).collect();
        match (0..active.len()).max_by(|a, b| probs[*a].total_cmp(&probs[*b])) {
            Some(i) if probs[i] > cap + 1e-12 => {
                out.insert(active[i].0, cap);
                pinned_total += cap;
                active.remove(i);
            }
            _ => break,
        }
    }
    let remaining = (1.0 - pinned_total).max(0.0);
    if !active.is_empty() && remaining > 0.0 {
        let max_logit = active.iter().map(|(_, v)| *v).fold(f64::NEG_INFINITY, f64::max);
        let exps: Vec<f64> = active.iter().map(|(_, v)| (v - max_logit).exp()).collect();
        let sum: f64 = exps.iter().sum();
        for (i, (k, _)) in active.iter().enumerate() {
            out.insert(k, remaining * exps[i] / sum);
        }
    }
    out
}

/// Parse the `mb_similar_artists.similar` JSON column leniently: an array of
/// strings, or of objects with a `name`/`mbid` field.
pub fn parse_similar_list(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.clone()),
                Value::Object(o) => o
                    .get("mbid")
                    .or_else(|| o.get("name"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

// ------------------------------------------------------------- DB loaders
//
// Read-side loaders for the strategy inputs (consumed by the queue service,
// task 4.3). The strategy itself stays pure.

/// Active catalog tracks (tombstoned ids excluded) with source aggregates:
/// playable = any available source; earliest_added_at = min source added_at;
/// duration = max probed source duration. Ordered by id (determinism).
pub async fn load_catalog(pool: &sqlx::SqlitePool) -> anyhow::Result<Vec<CatalogTrack>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT t.id, t.artist, t.album, t.title, t.genre, t.year, \
         t.recording_mbid, t.artist_mbid, \
         EXISTS(SELECT 1 FROM track_sources s WHERE s.track_id = t.id \
                AND s.unavailable_at IS NULL) AS playable, \
         COALESCE((SELECT MIN(s.added_at) FROM track_sources s WHERE s.track_id = t.id), 0) \
           AS earliest_added_at, \
         COALESCE((SELECT MAX(s.duration_ms) FROM track_sources s WHERE s.track_id = t.id), 0) \
           AS duration_ms \
         FROM logical_tracks t WHERE t.merged_into_id IS NULL ORDER BY t.id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| CatalogTrack {
            id: r.get("id"),
            artist: r.get("artist"),
            album: r.get("album"),
            title: r.get("title"),
            genre: r.get("genre"),
            year: r.get("year"),
            recording_mbid: r.get("recording_mbid"),
            artist_mbid: r.get("artist_mbid"),
            playable: r.get::<bool, _>("playable"),
            earliest_added_at: r.get("earliest_added_at"),
            duration_ms: r.get("duration_ms"),
        })
        .collect())
}

/// Cached similar-artist hints keyed by artist MBID.
pub async fn load_similar_artists(pool: &sqlx::SqlitePool) -> anyhow::Result<SimilarArtists> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT artist_mbid, similar FROM mb_similar_artists ORDER BY artist_mbid",
    )
    .fetch_all(pool)
    .await?;
    let mut by_artist_mbid = HashMap::new();
    for (mbid, similar) in rows {
        let parsed: Value = serde_json::from_str(&similar).unwrap_or(Value::Null);
        let list = parse_similar_list(&parsed);
        if !list.is_empty() {
            by_artist_mbid.insert(mbid, list);
        }
    }
    Ok(SimilarArtists { by_artist_mbid })
}
#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000_000;
    const DAY: i64 = 86_400_000;

    // ---------------------------------------------------------- fixtures

    fn track(id: &str, artist: &str, genre: &str, added_ago_days: i64) -> CatalogTrack {
        CatalogTrack {
            id: id.into(),
            artist: Some(artist.into()),
            album: Some(format!("Album of {id}")),
            title: Some(format!("Title of {id}")),
            genre: Some(genre.into()),
            year: Some(2020),
            recording_mbid: None,
            artist_mbid: None,
            playable: true,
            earliest_added_at: NOW - added_ago_days * DAY,
            duration_ms: 60_000,
        }
    }

    fn fb(event_id: &str, track_id: &str, event_type: &str, client_ts: i64) -> FeedbackRow {
        FeedbackRow {
            event_id: event_id.into(),
            track_id: track_id.into(),
            event_type: event_type.into(),
            listened_position_ms: None,
            duration_ms: None,
            pick_reason: Vec::new(),
            client_ts,
            received_ts: client_ts,
            source: "client".into(),
        }
    }

    fn skip(event_id: &str, track_id: &str, client_ts: i64, position_ms: i64) -> FeedbackRow {
        FeedbackRow {
            listened_position_ms: Some(position_ms),
            duration_ms: Some(60_000),
            ..fb(event_id, track_id, "skip", client_ts)
        }
    }

    fn play(track_id: &str, kind: &str, event_ts: i64) -> PlayOutcomeRow {
        PlayOutcomeRow {
            id: format!("play-{track_id}-{event_ts}"),
            track_id: track_id.into(),
            kind: kind.into(),
            position_ms: None,
            duration_ms: Some(60_000),
            event_ts,
            source: "client".into(),
        }
    }

    fn sel(seq: i64, track_id: &str, picked_at: i64, reason: &str) -> SelectionRow {
        SelectionRow {
            seq,
            track_id: track_id.into(),
            pick_reason: vec![reason.into()],
            picked_at,
        }
    }

    fn strategy() -> FeedbackRadioStrategy {
        FeedbackRadioStrategy::new(SequencerConfig::default())
    }

    fn ctx(seed: [u8; 32], count: usize) -> SelectionContext<'static> {
        SelectionContext {
            now_ms: NOW,
            count,
            seed,
            similar: None,
            degraded: false,
        }
    }

    /// Run `n` independent selections (varying the per-user seed sequence),
    /// flattening the picks. Deterministic given the catalog/events.
    fn run_n(
        strat: &FeedbackRadioStrategy,
        catalog: &[CatalogTrack],
        events: &UserEvents<'_>,
        n: usize,
        count: usize,
    ) -> Vec<Pick> {
        (0..n)
            .flat_map(|i| {
                strat
                    .select(catalog, events, &ctx(selection_seed("user", i as i64), count))
                    .unwrap()
            })
            .collect()
    }

    fn count_tag(picks: &[Pick], tag: &str) -> usize {
        picks
            .iter()
            .filter(|p| p.pick_reason.iter().any(|t| t == tag))
            .count()
    }

    fn count_track(picks: &[Pick], track_id: &str) -> usize {
        picks.iter().filter(|p| p.track_id == track_id).count()
    }

    // ------------------------------------------------------ helper units

    #[test]
    fn helper_units() {
        assert_eq!(split_multi(Some("A, B; C")), vec!["A", "B", "C"]);
        assert_eq!(split_multi(Some("  ")), Vec::<String>::new());
        assert_eq!(split_multi(None), Vec::<String>::new());

        assert!((decay(0, 30) - 1.0).abs() < 1e-9);
        assert!((decay(30 * DAY, 30) - 0.5).abs() < 1e-9);
        assert!((decay(-1000, 30) - 1.0).abs() < 1e-9, "future clamps");

        let cfg = SequencerConfig::default();
        let (mx, rt) = (cfg.early_skip_max_ms, cfg.early_skip_ratio);
        assert!(is_early_skip(Some(5_000), Some(60_000), mx, rt), "<30s is early");
        assert!(is_early_skip(Some(10_000), Some(100_000), mx, rt), "<40% is early");
        assert!(!is_early_skip(Some(35_000), Some(60_000), mx, rt), "late skip");
        assert!(!is_early_skip(None, Some(60_000), mx, rt), "unknown position neutral");
        assert!(is_early_skip(Some(5_000), None, mx, rt), "absolute threshold alone");

        // Capped softmax: an extreme logit is pinned at the cap and the
        // excess redistributed; shares always sum to 1.
        let capped = capped_softmax(&[("a", 10.0), ("b", 0.0)], 0.5);
        assert!((capped["a"] - 0.5).abs() < 1e-9);
        assert!((capped["b"] - 0.5).abs() < 1e-9);
        let even = capped_softmax(&[("a", 1.0), ("b", 1.0), ("c", 1.0)], 0.5);
        for v in even.values() {
            assert!((v - 1.0 / 3.0).abs() < 1e-9);
        }

        let s1 = selection_seed("user", 1);
        assert_eq!(s1, selection_seed("user", 1), "deterministic");
        assert_ne!(s1, selection_seed("user", 2));
        assert_ne!(s1, selection_seed("other", 1));

        let parsed = parse_similar_list(&serde_json::json!(["Artist A", {"mbid": "m-1"}]));
        assert_eq!(parsed, vec!["Artist A".to_string(), "m-1".to_string()]);
    }

    // ------------------------------------------------ preference influence

    #[test]
    fn preference_signals_drive_picks() {
        // A is liked (+1.0); B is neutral. Both carry an old partial play so
        // neither is "novel" (discovery degrades to the familiar path and
        // the comparison stays about signals).
        let catalog = vec![
            track("a", "Loved", "Rock", 100),
            track("b", "Neutral", "Rock", 100),
        ];
        let feedback = vec![fb("e1", "a", "like", NOW - 5 * DAY)];
        let plays = vec![
            play("a", "partial", NOW - 100 * DAY),
            play("b", "partial", NOW - 100 * DAY),
        ];
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &feedback,
            plays: &plays,
            selections: &[],
            taste_genres: &taste,
        };
        let picks = run_n(&strategy(), &catalog, &events, 200, 1);
        let a = count_track(&picks, "a");
        let b = count_track(&picks, "b");
        assert!(a > 2 * b, "liked track must dominate: a={a} b={b}");
        assert!(a + b == 200);
    }

    // ------------------------------------------- genre balance + floor

    #[test]
    fn genre_balance_and_non_zero_floor() {
        // Rock: 40 tracks, all liked + completed 10 days ago (positive
        // history with a recent play => not "rediscovered"-novel).
        // Pop/Jazz: 5 tracks each, old partial only (no positive, not novel).
        let mut catalog = Vec::new();
        for i in 0..40 {
            catalog.push(track(&format!("rock-{i}"), &format!("RockArtist{i}"), "Rock", 100));
        }
        for i in 0..5 {
            catalog.push(track(&format!("pop-{i}"), &format!("PopArtist{i}"), "Pop", 100));
            catalog.push(track(&format!("jazz-{i}"), &format!("JazzArtist{i}"), "Jazz", 100));
        }
        let mut feedback = Vec::new();
        let mut plays = Vec::new();
        for i in 0..40 {
            feedback.push(fb(&format!("like-{i}"), &format!("rock-{i}"), "like", NOW - 20 * DAY));
            plays.push(play(&format!("rock-{i}"), "completed", NOW - 10 * DAY));
        }
        for i in 0..5 {
            plays.push(play(&format!("pop-{i}"), "partial", NOW - 100 * DAY));
            plays.push(play(&format!("jazz-{i}"), "partial", NOW - 100 * DAY));
        }
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &feedback,
            plays: &plays,
            selections: &[],
            taste_genres: &taste,
        };
        let picks = run_n(&strategy(), &catalog, &events, 400, 1);
        let rock = picks.iter().filter(|p| p.track_id.starts_with("rock-")).count();
        let pop = picks.iter().filter(|p| p.track_id.starts_with("pop-")).count();
        let jazz = picks.iter().filter(|p| p.track_id.starts_with("jazz-")).count();
        assert_eq!(rock + pop + jazz, 400);
        // The inclined genre leads ...
        assert!(rock > pop && rock > jazz, "rock={rock} pop={pop} jazz={jazz}");
        // ... but the max-share cap keeps it below ~half ...
        assert!(rock < 240, "rock share capped: {rock}");
        // ... and the floor guarantees every genre stays reachable.
        assert!(pop > 0 && jazz > 0, "floor violated: pop={pop} jazz={jazz}");
    }

    // ------------------------------------ discovery rate + counter guards

    #[test]
    fn discovery_rate_and_counter_guards() {
        let catalog: Vec<CatalogTrack> = (0..20)
            .map(|i| track(&format!("t{i}"), &format!("A{i}"), "Rock", 100))
            .collect();
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &[],
            plays: &[],
            selections: &[],
            taste_genres: &taste,
        };
        // Rate: discovery share hovers around E=0.20 (guards bound it).
        let picks = run_n(&strategy(), &catalog, &events, 400, 1);
        let disc = count_tag(&picks, "discovery");
        assert!(disc > 20, "discovery must be non-zero: {disc}/400");
        assert!(disc < 200, "discovery rate runaway: {disc}/400");

        // Force familiar after 2 consecutive discovery picks: every seed.
        let selections = vec![
            sel(1, "t0", NOW - 2000, "discovery"),
            sel(2, "t1", NOW - 1000, "discovery"),
        ];
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &[],
            plays: &[],
            selections: &selections,
            taste_genres: &taste,
        };
        for seed in 0..20 {
            let picks = strategy()
                .select(
                    &catalog,
                    &events,
                    &ctx(selection_seed("user", seed), 1),
                )
                .unwrap();
            assert_eq!(picks[0].pick_reason[0], "familiar", "seed {seed}");
        }

        // Force discovery after ceil(1/E)-1 = 4 consecutive familiar picks.
        let selections: Vec<SelectionRow> = (0..4)
            .map(|i| sel(i + 1, &format!("t{i}"), NOW - 4000 + (i as i64) * 100, "familiar"))
            .collect();
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &[],
            plays: &[],
            selections: &selections,
            taste_genres: &taste,
        };
        for seed in 0..20 {
            let picks = strategy()
                .select(
                    &catalog,
                    &events,
                    &ctx(selection_seed("user", seed), 1),
                )
                .unwrap();
            assert_eq!(picks[0].pick_reason[0], "discovery", "seed {seed}");
        }
    }

    // ------------------------------------------ new bands get surfaced

    #[test]
    fn discovery_surfaces_new_bands() {
        // Established artist: recent plays (excluded from novelty). New
        // artist: zero history => unexplored.
        let mut catalog = Vec::new();
        let mut plays = Vec::new();
        for i in 0..5 {
            catalog.push(track(&format!("old-{i}"), "Established", "Rock", 100));
            plays.push(play(&format!("old-{i}"), "completed", NOW - 10 * DAY));
        }
        for i in 0..3 {
            catalog.push(track(&format!("new-{i}"), "Newcomer", "Rock", 100));
        }
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &[],
            plays: &plays,
            selections: &[],
            taste_genres: &taste,
        };
        let picks = run_n(&strategy(), &catalog, &events, 100, 1);
        let new_picks: Vec<&Pick> = picks
            .iter()
            .filter(|p| p.track_id.starts_with("new-"))
            .collect();
        assert!(
            !new_picks.is_empty(),
            "unexplored artists must surface (any path)"
        );
        // The surfacing mechanism is the discovery slot: discovery-tagged
        // picks must land on the new band at least once.
        assert!(
            new_picks
                .iter()
                .any(|p| p.pick_reason.iter().any(|t| t == "discovery")),
            "discovery must surface the new band"
        );
    }

    #[test]
    fn similar_artist_hints_rank_discovery() {
        // Decision 12: cached similar-artist hints feed discovery — a
        // candidate whose artist MBID is similar to a liked artist's gets
        // the similarity bonus and wins discovery slots over an unrelated
        // newcomer (the bonus dominates the jitter).
        let mut cfg = SequencerConfig::default();
        cfg.similarity_bonus = 1_000.0;
        let strat = FeedbackRadioStrategy::new(cfg);

        let mut catalog = vec![track("fav-0", "Favored", "Rock", 100)];
        catalog[0].artist_mbid = Some("fav-mbid".into());
        let plays = vec![play("fav-0", "completed", NOW - 5 * DAY)];
        let mut sim = track("sim-0", "Similar Newcomer", "Rock", 100);
        sim.artist_mbid = Some("sim-mbid".into());
        catalog.push(sim);
        catalog.push(track("other-0", "Other Newcomer", "Rock", 100));

        // One like on the favored track → liked artist "fav-mbid".
        let feedback = vec![fb("e1", "fav-0", "like", NOW - DAY)];
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &feedback,
            plays: &plays,
            selections: &[],
            taste_genres: &taste,
        };
        let similar = SimilarArtists {
            by_artist_mbid: HashMap::from([(
                "fav-mbid".to_string(),
                vec!["sim-mbid".to_string()],
            )]),
        };

        let picks: Vec<Pick> = (0..100)
            .flat_map(|i| {
                let c = SelectionContext {
                    now_ms: NOW,
                    count: 1,
                    seed: selection_seed("user", i as i64),
                    similar: Some(&similar),
                    degraded: false,
                };
                strat.select(&catalog, &events, &c).unwrap()
            })
            .collect();
        let is_discovery = |p: &Pick| p.pick_reason.iter().any(|t| t == "discovery");
        let sim_disc = picks
            .iter()
            .filter(|p| p.track_id == "sim-0" && is_discovery(p))
            .count();
        let other_disc = picks
            .iter()
            .filter(|p| p.track_id == "other-0" && is_discovery(p))
            .count();
        assert!(
            sim_disc > other_disc,
            "similar-artist hints must rank discovery: sim {sim_disc} vs other {other_disc}"
        );
        assert!(sim_disc > 0, "hints must actually surface: {sim_disc}");
    }

    #[test]
    fn taste_only_imported_listens_seed_genre_inclination() {
        // Decision 13: unmatched imported listens keep shaping taste —
        // their (enriched) genre weights tilt bucket sampling even with
        // zero local signals. Paired seeds isolate the taste effect.
        let catalog = vec![
            track("rock-0", "R1", "Rock", 100),
            track("rock-1", "R2", "Rock", 100),
            track("metal-0", "M1", "Metal", 100),
            track("jazz-0", "J1", "Jazz", 100),
        ];
        let strat = strategy();
        let empty: HashMap<String, (f64, f64)> = HashMap::new();
        let boosted = HashMap::from([("Rock".to_string(), (6.0, 1.0))]);
        let events_empty = UserEvents {
            feedback: &[],
            plays: &[],
            selections: &[],
            taste_genres: &empty,
        };
        let events_boost = UserEvents {
            feedback: &[],
            plays: &[],
            selections: &[],
            taste_genres: &boosted,
        };
        let rock_picks = |picks: &[Pick]| {
            picks
                .iter()
                .filter(|p| p.track_id == "rock-0" || p.track_id == "rock-1")
                .count()
        };
        let base = run_n(&strat, &catalog, &events_empty, 60, 1);
        let boost = run_n(&strat, &catalog, &events_boost, 60, 1);
        assert!(
            rock_picks(&boost) > rock_picks(&base),
            "taste-only listens must tilt sampling toward their genre: {} vs {}",
            rock_picks(&boost),
            rock_picks(&base)
        );
    }

    #[test]
    fn taste_boost_steers_discovery_toward_new_local_artists_in_that_genre() {
        // Decision 13 end-to-end steering: imported taste in a genre
        // with no local signals tilts sampling toward that genre, and
        // the discovery mechanism surfaces the new local band there.
        let catalog = vec![
            track("est-0", "Established", "Rock", 100),
            track("est-1", "Established", "Rock", 100),
            track("new-metal-0", "Newcomers", "Metal", 100),
            track("new-metal-1", "Newcomers", "Metal", 100),
            // A third bucket keeps the 50% softmax cap from handing
            // Metal a free half unconditionally.
            track("jazz-0", "Jazzzy", "Jazz", 100),
        ];
        let strat = strategy();
        let plays = vec![
            play("est-0", "completed", NOW - 10 * DAY),
            play("est-1", "completed", NOW - 10 * DAY),
        ];
        let empty: HashMap<String, (f64, f64)> = HashMap::new();
        let boosted = HashMap::from([("Metal".to_string(), (6.0, 1.0))]);
        let events_empty = UserEvents {
            feedback: &[],
            plays: &plays,
            selections: &[],
            taste_genres: &empty,
        };
        let events_boost = UserEvents {
            feedback: &[],
            plays: &plays,
            selections: &[],
            taste_genres: &boosted,
        };
        let metal_picks = |picks: &[Pick]| {
            picks
                .iter()
                .filter(|p| p.track_id.starts_with("new-metal"))
                .count()
        };
        let base = run_n(&strat, &catalog, &events_empty, 60, 1);
        let boost = run_n(&strat, &catalog, &events_boost, 60, 1);
        assert!(
            metal_picks(&boost) > metal_picks(&base),
            "imported taste must steer discovery toward the genre's new local artists: {} vs {}",
            metal_picks(&boost),
            metal_picks(&base)
        );
        assert!(metal_picks(&boost) > 0, "the new band must actually surface");
    }

    #[test]
    fn imported_positive_never_overrides_explicit_dislike() {
        // Decision 13: an imported completed-play positive coexists with
        // an explicit dislike — the hard exclusion wins.
        let catalog = vec![track("t", "Band", "Rock", 100), track("u", "Other", "Rock", 100)];
        let strat = strategy();
        // Old enough to be outside the 3-day recent-repeat window (the
        // exclusion under test must come from signals alone).
        let plays = vec![play("t", "completed", NOW - 10 * DAY)];
        let taste: HashMap<String, (f64, f64)> = HashMap::new();

        let feedback = vec![fb("e1", "t", "dislike", NOW - 2 * DAY)];
        let events = UserEvents {
            feedback: &feedback,
            plays: &plays,
            selections: &[],
            taste_genres: &taste,
        };
        let picks = run_n(&strat, &catalog, &events, 30, 1);
        assert!(
            picks.iter().all(|p| p.track_id != "t"),
            "explicit dislike excludes despite the imported positive"
        );

        // Sanity: without the dislike the positive does surface the track.
        let events_no_dislike = UserEvents {
            feedback: &[],
            plays: &plays,
            selections: &[],
            taste_genres: &taste,
        };
        let picks2 = run_n(&strat, &catalog, &events_no_dislike, 30, 1);
        assert!(
            picks2.iter().any(|p| p.track_id == "t"),
            "sanity: the imported positive must surface the track"
        );
    }

    // ------------------------- artist cooldown + diversity cap

    #[test]
    fn artist_cooldown_blocks_and_flood_is_capped() {
        // Deterministic cooldown: two picks by artist X in the last 3 block
        // X's third track on every seed.
        let catalog = vec![
            track("x1", "X", "Rock", 100),
            track("x2", "X", "Rock", 100),
            track("x3", "X", "Rock", 100),
            track("y1", "Y", "Rock", 100),
        ];
        let selections = vec![
            sel(1, "x1", NOW - 2000, "familiar"),
            sel(2, "x2", NOW - 1000, "familiar"),
        ];
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &[],
            plays: &[],
            selections: &selections,
            taste_genres: &taste,
        };
        for seed in 0..10 {
            let picks = strategy()
                .select(&catalog, &events, &ctx(selection_seed("user", seed), 1))
                .unwrap();
            assert_eq!(picks[0].track_id, "y1", "seed {seed}: X on cooldown");
        }

        // Diversity: a flooded, strongly-favored artist stays below half of
        // a long run (cooldowns accumulate within a batch: one 100-pick
        // selection per seed, not independent single picks).
        let mut catalog = vec![track("flood-0", "Flood", "Rock", 100)];
        for i in 1..10 {
            catalog.push(track(&format!("flood-{i}"), "Flood", "Rock", 100));
        }
        for i in 0..10 {
            catalog.push(track(&format!("other-{i}"), &format!("O{i}"), "Rock", 100));
        }
        let mut feedback = Vec::new();
        let mut plays = Vec::new();
        for i in 0..10 {
            feedback.push(fb(&format!("like-{i}"), &format!("flood-{i}"), "like", NOW - 20 * DAY));
            plays.push(play(&format!("flood-{i}"), "completed", NOW - 10 * DAY));
            plays.push(play(&format!("other-{i}"), "partial", NOW - 100 * DAY));
        }
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &feedback,
            plays: &plays,
            selections: &[],
            taste_genres: &taste,
        };
        let strat = strategy();
        let mut total = 0;
        let mut flood = 0;
        for seed in 0..5 {
            let picks = strat
                .select(&catalog, &events, &ctx(selection_seed("user", seed), 100))
                .unwrap();
            total += picks.len();
            flood += picks.iter().filter(|p| p.track_id.starts_with("flood-")).count();
        }
        assert!(
            flood * 2 < total,
            "flooded artist share capped: {flood}/{total}"
        );
    }

    // --------------------- discovery skips never trigger context shift

    #[test]
    fn discovery_skips_do_not_trigger_context_shift() {
        // Three discovery picks, each early-skipped: the streak machinery
        // must ignore them entirely (no context-shift tags).
        let catalog: Vec<CatalogTrack> = (0..6)
            .map(|i| track(&format!("d{i}"), &format!("D{i}"), "Rock", 100))
            .collect();
        let mut selections = Vec::new();
        let mut feedback = Vec::new();
        for i in 0..3 {
            selections.push(sel(i + 1, &format!("d{i}"), NOW - 3000 + (i as i64) * 100, "discovery"));
            feedback.push(skip(
                &format!("sk{i}"),
                &format!("d{i}"),
                NOW - 500 + (i as i64) * 100,
                5_000,
            ));
        }
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &feedback,
            plays: &[],
            selections: &selections,
            taste_genres: &taste,
        };
        let picks = run_n(&strategy(), &catalog, &events, 10, 1);
        assert!(!picks.is_empty());
        assert_eq!(
            count_tag(&picks, "context-shift"),
            0,
            "discovery skips must not shift context"
        );
    }

    // --------------------- early skip demotes; late skip stays neutral

    #[test]
    fn early_skip_demotes_and_late_skip_is_neutral() {
        let catalog = vec![
            track("s", "S", "Rock", 100),
            track("l", "L", "Rock", 100),
            track("n", "N", "Rock", 100),
        ];
        let feedback = vec![
            skip("es", "s", NOW - DAY, 5_000),      // early: <30s
            skip("ls", "l", NOW - DAY, 50_000),     // late: >=30s, >=40%
            fb("np", "n", "like", NOW - 20 * DAY),  // control positive
        ];
        // Old partials so no track counts as novel.
        let plays = vec![
            play("s", "partial", NOW - 100 * DAY),
            play("l", "partial", NOW - 100 * DAY),
            play("n", "partial", NOW - 100 * DAY),
        ];
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &feedback,
            plays: &plays,
            selections: &[],
            taste_genres: &taste,
        };
        let picks = run_n(&strategy(), &catalog, &events, 150, 1);
        let s = count_track(&picks, "s");
        let l = count_track(&picks, "l");
        let n = count_track(&picks, "n");
        assert!(s < l, "early skip demotes below late skip: s={s} l={l}");
        assert!(s * 3 < n, "early skip strongly demoted: s={s} n={n}");
    }

    // ------------------ streak: retroactive neutral + context shift

    #[test]
    fn streak_neutralizes_tracks_and_shifts_context() {
        // Genre Rock: burst tracks T1-T3 (early-skipped in a streak) plus
        // two filler tracks; genre Pop: P1-P2. Selection log: three
        // familiar picks of unrelated tracks O1-O3 (so O's are blocked by
        // the recent-repeat window, not the streak tracks).
        let catalog = vec![
            track("t1", "Burst", "Rock", 100),
            track("t2", "Burst", "Rock", 100),
            track("t3", "Burst", "Rock", 100),
            track("r4", "R4", "Rock", 100),
            track("r5", "R5", "Rock", 100),
            track("o1", "O1", "Rock", 100),
            track("o2", "O2", "Rock", 100),
            track("o3", "O3", "Rock", 100),
            track("p1", "P1", "Pop", 100),
            track("p2", "P2", "Pop", 100),
        ];
        let selections = vec![
            sel(1, "o1", NOW - 3000, "familiar"),
            sel(2, "o2", NOW - 2000, "familiar"),
            sel(3, "o3", NOW - 1000, "familiar"),
        ];
        let feedback = vec![
            skip("sk1", "t1", NOW - 600, 5_000),
            skip("sk2", "t2", NOW - 500, 5_000),
            skip("sk3", "t3", NOW - 400, 5_000),
        ];
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &feedback,
            plays: &[],
            selections: &selections,
            taste_genres: &taste,
        };
        let picks = run_n(&strategy(), &catalog, &events, 20, 5);
        // Context shift is active (streak + <5 selections since it).
        assert!(
            picks.iter().all(|p| p.pick_reason.iter().any(|t| t == "context-shift")),
            "shift must tag picks while active"
        );
        // Retroactive neutral: streak tracks are not demoted — they resurface.
        let t = count_track(&picks, "t1") + count_track(&picks, "t2") + count_track(&picks, "t3");
        assert!(t >= 2, "streak tracks must be neutral (resurface): t={t}");
    }

    // ------------------------------- decay: skipped tracks resurface

    #[test]
    fn decay_resurfaces_skipped_tracks() {
        let catalog = vec![
            track("old-skip", "OS", "Rock", 100),
            track("new-skip", "NS", "Rock", 100),
            track("control", "C", "Rock", 100),
        ];
        let feedback = vec![
            skip("os", "old-skip", NOW - 90 * DAY, 5_000), // decayed ~0.125
            skip("ns", "new-skip", NOW - DAY, 5_000),      // ~full weight
        ];
        let plays = vec![
            play("old-skip", "partial", NOW - 100 * DAY),
            play("new-skip", "partial", NOW - 100 * DAY),
            play("control", "partial", NOW - 100 * DAY),
        ];
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &feedback,
            plays: &plays,
            selections: &[],
            taste_genres: &taste,
        };
        let picks = run_n(&strategy(), &catalog, &events, 150, 1);
        let old = count_track(&picks, "old-skip");
        let new = count_track(&picks, "new-skip");
        assert!(old > 0, "decayed skip must allow resurfacing");
        assert!(old > new, "older skip is weaker: old={old} new={new}");
    }

    // ------------------------------ no immediate repeats

    #[test]
    fn no_immediate_repeats() {
        let catalog: Vec<CatalogTrack> = (0..12)
            .map(|i| track(&format!("t{i}"), &format!("A{i}"), "Rock", 100))
            .collect();
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &[],
            plays: &[],
            selections: &[],
            taste_genres: &taste,
        };
        let strat = strategy();
        // One batch of 12: all distinct (working log blocks repeats).
        let batch = strat
            .select(&catalog, &events, &ctx(selection_seed("user", 7), 12))
            .unwrap();
        assert_eq!(batch.len(), 12);
        let mut seen = std::collections::BTreeSet::new();
        for p in &batch {
            assert!(seen.insert(p.track_id.clone()), "repeat within batch");
        }
        // Next batch (single pick): the last 10 picks are blocked, so only
        // the two oldest tracks remain eligible — no repeat of the window.
        let selections: Vec<SelectionRow> = batch
            .iter()
            .enumerate()
            .map(|(i, p)| sel(i as i64 + 1, &p.track_id, NOW - 10_000 + (i as i64), "familiar"))
            .collect();
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &[],
            plays: &[],
            selections: &selections,
            taste_genres: &taste,
        };
        for seed in 0..10 {
            let next = strat
                .select(&catalog, &events, &ctx(selection_seed("user", seed), 1))
                .unwrap();
            assert_eq!(next.len(), 1);
            assert!(
                !selections[2..].iter().any(|s| s.track_id == next[0].track_id),
                "seed {seed}: recent window violated: {}",
                next[0].track_id
            );
        }
    }

    // --------------------- partial events create no preference signal

    #[test]
    fn partial_events_create_no_signal() {
        let catalog = vec![
            track("x", "X", "Rock", 100),
            track("y", "Y", "Rock", 100),
        ];
        let strat = strategy();
        // An old partial (outside the recent-repeat window) changes nothing:
        // identical picks with the same seed.
        let empty = UserEvents {
            feedback: &[],
            plays: &[],
            selections: &[],
            taste_genres: &std::collections::HashMap::new(),
        };
        let plays = vec![play("x", "partial", NOW - 100 * DAY)];
        let with_partial = UserEvents {
            feedback: &[],
            plays: &plays,
            selections: &[],
            taste_genres: &std::collections::HashMap::new(),
        };
        let seed = selection_seed("user", 3);
        let a = strat.select(&catalog, &empty, &ctx(seed, 3)).unwrap();
        let b = strat.select(&catalog, &with_partial, &ctx(seed, 3)).unwrap();
        assert_eq!(a, b, "partial must contribute no signal");

        // A recent partial counts for the recent-repeat side only: the track
        // is excluded from picks but its preference signal stays zero.
        let recent = vec![play("x", "partial", NOW - DAY)];
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &[],
            plays: &recent,
            selections: &[],
            taste_genres: &taste,
        };
        let picks = run_n(&strat, &catalog, &events, 50, 1);
        assert!(
            picks.iter().all(|p| p.track_id != "x"),
            "recent partial must block via recent-repeat"
        );
    }

    // ------------------------------- cold start

    #[test]
    fn cold_start_favors_complete_recent_tracks() {
        // FULL: complete metadata, added recently. SPARSE: missing
        // album/year, added long ago. No feedback anywhere (cold start).
        let mut full = track("full", "F", "Rock", 5);
        full.year = Some(2021);
        let mut sparse = track("sparse", "S", "Rock", 200);
        sparse.album = None;
        sparse.year = None;
        let catalog = vec![full, sparse];
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &[],
            plays: &[],
            selections: &[],
            taste_genres: &taste,
        };
        let picks = run_n(&strategy(), &catalog, &events, 150, 1);
        let f = count_track(&picks, "full");
        let s = count_track(&picks, "sparse");
        assert!(f + s == 150);
        assert!(f > s, "cold start must favor complete+recent: f={f} s={s}");
    }

    // ------------------------------- determinism

    #[test]
    fn deterministic_same_seed_same_picks() {
        let catalog: Vec<CatalogTrack> = (0..10)
            .map(|i| track(&format!("t{i}"), &format!("A{i}"), "Rock", 100))
            .collect();
        let feedback = vec![fb("like-0", "t0", "like", NOW - 5 * DAY)];
        let taste = std::collections::HashMap::new();
        let events = UserEvents {
            feedback: &feedback,
            plays: &[],
            selections: &[],
            taste_genres: &taste,
        };
        let strat = strategy();
        let seed = selection_seed("user", 42);
        let a = strat.select(&catalog, &events, &ctx(seed, 5)).unwrap();
        let b = strat.select(&catalog, &events, &ctx(seed, 5)).unwrap();
        assert_eq!(a, b, "same seed must produce identical picks");
    }

    // ------------------------------- adaptive exploration E

    #[test]
    fn adaptive_e_reacts_to_discovery_skips() {
        // Two full windows of discovery picks, all early-skipped in both
        // (ratio 1.0 >= 0.8 => E drops to the 0.10 bound, debounced over
        // two agreeing windows). Compare against a neutral-history run with
        // the same seeds: the skipped run must explore less.
        let catalog: Vec<CatalogTrack> = (0..12)
            .map(|i| track(&format!("d{i}"), &format!("D{i}"), "Rock", 100))
            .collect();
        let mut selections = Vec::new();
        let mut feedback = Vec::new();
        for i in 0..10 {
            selections.push(sel(
                i + 1,
                &format!("d{i}"),
                NOW - 20_000 + (i as i64) * 1000,
                "discovery",
            ));
            feedback.push(skip(
                &format!("sk{i}"),
                &format!("d{i}"),
                NOW - 15_000 + (i as i64) * 1000,
                5_000,
            ));
        }
        let skipped_events = UserEvents {
            feedback: &feedback,
            plays: &[],
            selections: &selections,
            taste_genres: &std::collections::HashMap::new(),
        };
        let neutral_events = UserEvents {
            feedback: &[],
            plays: &[],
            selections: &selections,
            taste_genres: &std::collections::HashMap::new(),
        };
        let strat = strategy();
        // Batches of 20: the first pick of each batch is forced familiar
        // (the log ends in 2 consecutive discovery picks), after which the
        // adapted E governs. Compare discovery counts across scenarios.
        let mut skipped_disc = 0;
        let mut neutral_disc = 0;
        for seed in 0..10 {
            let s = selection_seed("user", seed);
            for p in strat.select(&catalog, &skipped_events, &ctx(s, 20)).unwrap() {
                if p.pick_reason.iter().any(|t| t == "discovery") {
                    skipped_disc += 1;
                }
            }
            for p in strat.select(&catalog, &neutral_events, &ctx(s, 20)).unwrap() {
                if p.pick_reason.iter().any(|t| t == "discovery") {
                    neutral_disc += 1;
                }
            }
        }
        assert!(
            skipped_disc < neutral_disc,
            "E must drop after discovery skips: skipped={skipped_disc} neutral={neutral_disc}"
        );
    }
}
