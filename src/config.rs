//! Service configuration (`locast.toml` or `LOCAST_CONFIG`), validated at
//! startup. Safe defaults follow design.md Decision 14; invalid configuration
//! is rejected with clear, aggregated error messages.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::PathBuf,
};

use serde::Deserialize;

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct RootConfig {
    pub path: PathBuf,
    #[serde(default)]
    pub kind: RootKind,
    #[serde(default)]
    pub watcher: WatcherMode,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum RootKind {
    #[default]
    Local,
    Nas,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum WatcherMode {
    #[default]
    Native,
    Poll,
    Off,
}

fn default_poll_interval() -> u64 {
    300
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct RescanConfig {
    #[serde(default = "default_schedule_secs")]
    pub schedule_secs: u64,
}

fn default_schedule_secs() -> u64 {
    3600
}

/// Snapshot backup (design.md Migration Plan): online `VACUUM INTO`
/// snapshots into a configurable directory **outside** the library roots
/// (validated), scheduled, with retention. The transcode cache and
/// client caches are disposable — never backed up.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct BackupConfig {
    #[serde(default = "default_backup_dir")]
    pub dir: PathBuf,
    #[serde(default = "default_backup_schedule")]
    pub schedule_secs: u64,
    #[serde(default = "default_backup_keep")]
    pub keep: usize,
}

fn default_backup_dir() -> PathBuf {
    PathBuf::from("backups")
}
fn default_backup_schedule() -> u64 {
    86_400 // daily
}
fn default_backup_keep() -> usize {
    7
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            dir: default_backup_dir(),
            schedule_secs: default_backup_schedule(),
            keep: default_backup_keep(),
        }
    }
}

/// ListenBrainz-derived metadata enrichment (design.md Decision 12):
/// batched, throttled, cached; the worker fetches only unknown or
/// TTL-expired MBIDs and never runs on the sequencing path.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct EnrichmentConfig {
    #[serde(default = "default_enrich_api_base")]
    pub api_base: String,
    /// Mandatory minimum interval between any ListenBrainz calls (shared
    /// budget across the worker); validated >= 1000 ms.
    #[serde(default = "default_enrich_interval")]
    pub min_request_interval_ms: u64,
    /// MBIDs per metadata request (~200 per the verified sample export).
    #[serde(default = "default_enrich_batch")]
    pub batch_size: usize,
    /// Refresh TTL for cached recording metadata (~90 days).
    #[serde(default = "default_enrich_cache_ttl")]
    pub cache_ttl_days: u64,
    /// Negative-cache TTL for well-formed misses (~30 days).
    #[serde(default = "default_enrich_miss_ttl")]
    pub miss_ttl_days: u64,
    /// Optional daily sweep of expired MBIDs (off by default).
    #[serde(default)]
    pub daily_sweep: bool,
    /// Optional similar-artist hint caching (Decision 12 "Fallback /
    /// supplements"): off by default; when on, the worker caches
    /// similar-artists for catalog artist MBIDs under the shared
    /// interval budget.
    #[serde(default)]
    pub similar_artists: bool,
    #[serde(default = "default_enrich_similar_base")]
    pub similar_api_base: String,
    #[serde(default = "default_enrich_ua")]
    pub user_agent: String,
}

fn default_enrich_api_base() -> String {
    "https://api.listenbrainz.org".to_string()
}
fn default_enrich_interval() -> u64 {
    1_000
}
fn default_enrich_batch() -> usize {
    200
}
fn default_enrich_cache_ttl() -> u64 {
    90
}
fn default_enrich_miss_ttl() -> u64 {
    30
}
fn default_enrich_similar_base() -> String {
    "https://labs.api.listenbrainz.org".to_string()
}
fn default_enrich_ua() -> String {
    format!(
        "locast/{} (self-hosted personal music radio; metadata enrichment)",
        env!("CARGO_PKG_VERSION")
    )
}

impl Default for EnrichmentConfig {
    fn default() -> Self {
        Self {
            api_base: default_enrich_api_base(),
            min_request_interval_ms: default_enrich_interval(),
            batch_size: default_enrich_batch(),
            cache_ttl_days: default_enrich_cache_ttl(),
            miss_ttl_days: default_enrich_miss_ttl(),
            daily_sweep: false,
            similar_artists: false,
            similar_api_base: default_enrich_similar_base(),
            user_agent: default_enrich_ua(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct WebauthnConfig {
    pub rp_id: String,
    pub origins: Vec<String>,
    /// Native app facet origins accepted alongside the web origins
    /// (W3C WebAuthn L3 §13.4.9 companion-native pattern). Android
    /// Credential Manager stamps `clientDataJSON.origin` as
    /// `android:apk-key-hash:<base64url(signing-cert SHA-256)>` — never
    /// an https origin — so a companion native app's facet origin must
    /// be allowed explicitly. Accepting your own app's facet hash is
    /// the same trust statement as hosting its Digital Asset Links
    /// file (android-app design D12).
    #[serde(default)]
    pub native_origins: Vec<String>,
    /// Ergonomic spelling of the same trust: a list of APK signing
    /// certificate SHA-256 hashes (colon-hex, exactly as keytool prints
    /// them and assetlinks.json stores them). Each hash expands
    /// server-side to its `android:apk-key-hash:<base64url>` facet
    /// origin, so several trusted keys configure as pasted hashes with
    /// no manual encoding step.
    #[serde(default)]
    pub native_key_hashes: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SessionConfig {
    #[serde(default = "default_true")]
    pub cookie_secure: bool,
    #[serde(default = "default_same_site")]
    pub same_site: String,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    #[serde(default = "default_lifetime_days")]
    pub lifetime_days: u64,
}

fn default_true() -> bool {
    true
}
fn default_same_site() -> String {
    "Lax".to_string()
}
fn default_max_concurrent() -> usize {
    5
}
fn default_lifetime_days() -> u64 {
    30
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SecurityConfig {
    #[serde(default)]
    pub trusted_proxy_cidrs: Vec<String>,
    #[serde(default)]
    pub origin_allowlist: Vec<String>,
    #[serde(default = "default_auth_rate")]
    pub auth_rate_per_min: u32,
    #[serde(default = "default_stream_rate")]
    pub stream_rate_per_min: u32,
}

fn default_auth_rate() -> u32 {
    10
}
fn default_stream_rate() -> u32 {
    60
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct QualityConfig {
    #[serde(default = "default_codec")]
    pub codec: String,
    #[serde(default = "default_container")]
    pub container: String,
    #[serde(default = "default_levels")]
    pub levels: Vec<u32>,
    #[serde(default = "default_quality")]
    pub default_level: u32,
}

fn default_codec() -> String {
    "opus".to_string()
}
fn default_container() -> String {
    "ogg".to_string()
}
fn default_levels() -> Vec<u32> {
    vec![64, 128, 192, 256]
}
fn default_quality() -> u32 {
    192
}

impl QualityConfig {
    /// Default selection rule (design.md Decision 5): a requested quality
    /// that is a known ladder rung is served at that rung; anything else
    /// (unknown level, no request) falls back to the configured default —
    /// the server "clamps to known levels and falls back to 192" with the
    /// MVP Opus ladder. Consumed by the streaming endpoint (task 5.2).
    pub fn select_level(&self, requested: Option<u32>) -> u32 {
        match requested {
            Some(q) if self.levels.contains(&q) => q,
            _ => self.default_level,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct TranscodeConfig {
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_cache_dir")]
    pub cache_dir: PathBuf,
    #[serde(default = "default_cache_max_mb")]
    pub cache_max_mb: u64,
    /// Disk free-space floor for the cache filesystem (change:
    /// cache-headroom-guard): pressure eviction runs when free space
    /// drops below this reserve, regardless of the byte cap — a full
    /// disk endangers the database and every surface. 0 disables the
    /// guard (byte cap only).
    #[serde(default = "default_disk_reserve_mb")]
    pub disk_reserve_mb: u64,
    /// Whole-file transcode timeout: a hung ffmpeg is killed after this
    /// long so it can never leak a concurrency permit (task 5.4).
    #[serde(default = "default_transcode_timeout_secs")]
    pub timeout_secs: u64,
}

/// Warm-cache policy (change: degraded-mode-caching, design Decision 8).
/// The budget reuses `[transcode] cache_dir` / `cache_max_mb`; this section
/// governs the warm-set fill and (later tasks) ranked eviction.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    /// Master switch for warm-set maintenance: fill workers and the
    /// startup backlog respect it.
    #[serde(default = "default_warm_enabled")]
    pub warm_enabled: bool,
    /// Fill workers: each handles one track at a time, so this is the
    /// fill concurrency cap (default 1 — the radio outranks the
    /// reservoir).
    #[serde(default = "default_fill_concurrency")]
    pub fill_concurrency: usize,
    /// Fill rate cap: source bytes per second summed across all workers;
    /// 0 disables pacing. Protects the link serving the library mount.
    #[serde(default = "default_fill_rate_limit")]
    pub fill_rate_limit: u64,
    /// Trickle the not-yet-warm catalog as an initial backlog on startup
    /// (resumable: the remainder is re-derived from registry + catalog).
    #[serde(default = "default_backlog_enabled")]
    pub backlog_enabled: bool,
    /// Eviction runs only when warm bytes exceed this percentage of the
    /// budget (hysteresis against boundary flapping; consumed by the
    /// Decision-5 eviction).
    #[serde(default = "default_watermark_pct")]
    pub watermark_pct: u32,
    /// Tracks warmed within this many days and never played keep at least
    /// their newness score — the newborn-trap guard (Decision 5).
    #[serde(default = "default_grace_days")]
    pub grace_days: u64,
    /// Retention-score weights (Decision 5): library-addition recency and
    /// decayed cross-user listening heat.
    #[serde(default = "default_newness_weight")]
    pub newness_weight: f64,
    #[serde(default = "default_heat_weight")]
    pub heat_weight: f64,
}

fn default_warm_enabled() -> bool {
    true
}
fn default_fill_concurrency() -> usize {
    1
}
fn default_fill_rate_limit() -> u64 {
    256 * 1024 // 256 KiB/s of source: the 27.6 GB backlog trickles over ~1–2 days
}
fn default_backlog_enabled() -> bool {
    true
}
fn default_watermark_pct() -> u32 {
    90
}
fn default_grace_days() -> u64 {
    14
}
fn default_newness_weight() -> f64 {
    1.0
}
fn default_heat_weight() -> f64 {
    1.0
}
fn default_cache_cfg() -> CacheConfig {
    CacheConfig {
        warm_enabled: default_warm_enabled(),
        fill_concurrency: default_fill_concurrency(),
        fill_rate_limit: default_fill_rate_limit(),
        backlog_enabled: default_backlog_enabled(),
        watermark_pct: default_watermark_pct(),
        grace_days: default_grace_days(),
        newness_weight: default_newness_weight(),
        heat_weight: default_heat_weight(),
    }
}

fn default_transcode_timeout_secs() -> u64 {
    600
}

fn default_concurrency() -> usize {
    2
}
fn default_cache_dir() -> PathBuf {
    PathBuf::from("cache/transcode")
}
fn default_cache_max_mb() -> u64 {
    10_240
}
fn default_disk_reserve_mb() -> u64 {
    2_048
}

/// Sequencer tuning (design.md Decision 6 defaults + Decision 14 config
/// table). All values tunable; validated at startup.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SequencerConfig {
    // Queue materialization (consumed by task 4.3; defined here per the
    // Decision 14 config table).
    #[serde(default = "default_queue_depth")]
    pub queue_depth: usize,
    // Time-based skip semantics (base A): early skip = < 30s OR < 40%.
    #[serde(default = "default_early_skip_max_ms")]
    pub early_skip_max_ms: i64,
    #[serde(default = "default_early_skip_ratio")]
    pub early_skip_ratio: f64,
    // Exponential decay half-life for implicit signals (~30 days).
    #[serde(default = "default_decay_half_life_days")]
    pub decay_half_life_days: u64,
    // Signal weights (Decision 6).
    #[serde(default = "default_like_weight")]
    pub like_weight: f64,
    #[serde(default = "default_completed_weight")]
    pub completed_weight: f64,
    #[serde(default = "default_early_skip_weight")]
    pub early_skip_weight: f64,
    #[serde(default = "default_skip_signal_cap")]
    pub skip_signal_cap: f64,
    // Tag affinity: gate + per-tag-class weights.
    #[serde(default = "default_affinity_gate")]
    pub affinity_gate: usize,
    #[serde(default = "default_affinity_artist")]
    pub affinity_artist_w: f64,
    #[serde(default = "default_affinity_genre")]
    pub affinity_genre_w: f64,
    #[serde(default = "default_affinity_album")]
    pub affinity_album_w: f64,
    #[serde(default = "default_affinity_year")]
    pub affinity_year_w: f64,
    // Two-stage selection: genre floor / temperature / max share, noise, top-K.
    #[serde(default = "default_genre_floor")]
    pub genre_floor: f64,
    #[serde(default = "default_genre_temperature")]
    pub genre_temperature: f64,
    #[serde(default = "default_genre_max_share")]
    pub genre_max_share: f64,
    #[serde(default = "default_noise_max")]
    pub noise_max: f64,
    #[serde(default = "default_top_k")]
    pub top_k: usize,
    /// Distinct-artist rotation: per-primary-artist cap while assembling the
    /// top-K candidate pool within a genre.
    #[serde(default = "default_top_k_per_artist")]
    pub top_k_per_artist: usize,
    // Hard filters: recent-repeat window + artist/album cooldowns.
    #[serde(default = "default_recent_repeat_picks")]
    pub recent_repeat_picks: usize,
    #[serde(default = "default_recent_repeat_days")]
    pub recent_repeat_days: u64,
    #[serde(default = "default_artist_cooldown_window")]
    pub artist_cooldown_window: usize,
    #[serde(default = "default_artist_cooldown_max")]
    pub artist_cooldown_max: usize,
    #[serde(default = "default_artist_cooldown_window2")]
    pub artist_cooldown_window2: usize,
    #[serde(default = "default_artist_cooldown_max2")]
    pub artist_cooldown_max2: usize,
    // Long-term soft artist share cap over the last N selected picks.
    #[serde(default = "default_share_window")]
    pub share_window: usize,
    #[serde(default = "default_artist_share_cap")]
    pub artist_share_cap: f64,
    #[serde(default = "default_share_penalty")]
    pub artist_share_penalty: f64,
    // Discovery slots: Bernoulli E (bounded), adaptation, counter guards.
    #[serde(default = "default_discovery_e")]
    pub discovery_e: f64,
    #[serde(default = "default_discovery_e_min")]
    pub discovery_e_min: f64,
    #[serde(default = "default_discovery_e_max")]
    pub discovery_e_max: f64,
    #[serde(default = "default_adapt_window")]
    pub discovery_adapt_window: usize,
    #[serde(default = "default_adapt_high")]
    pub discovery_skip_high: f64,
    #[serde(default = "default_adapt_low")]
    pub discovery_skip_low: f64,
    #[serde(default = "default_adapt_agreement")]
    pub discovery_agreement: usize,
    #[serde(default = "default_force_familiar_after")]
    pub force_familiar_after: usize,
    // Skip-streak context shift.
    #[serde(default = "default_streak_min")]
    pub streak_min: usize,
    #[serde(default = "default_shift_selections")]
    pub context_shift_selections: usize,
    #[serde(default = "default_shift_factor")]
    pub context_shift_factor: f64,
    // Novelty buckets + retry cooldown (days).
    #[serde(default = "default_rediscover_days")]
    pub rediscover_days: u64,
    #[serde(default = "default_new_addition_days")]
    pub new_addition_days: u64,
    #[serde(default = "default_retry_cooldown_days")]
    pub retry_cooldown_days: u64,
    // Discovery score components (tunable defaults; not numerically pinned
    // by the design).
    #[serde(default = "default_discovery_base")]
    pub discovery_base: f64,
    #[serde(default = "default_novelty_unexplored")]
    pub novelty_unexplored: f64,
    #[serde(default = "default_novelty_rediscovered")]
    pub novelty_rediscovered: f64,
    #[serde(default = "default_novelty_new")]
    pub novelty_new_addition: f64,
    #[serde(default = "default_similarity_bonus")]
    pub similarity_bonus: f64,
    #[serde(default = "default_familiarity_penalty")]
    pub familiarity_penalty: f64,
    #[serde(default = "default_discovery_jitter")]
    pub discovery_jitter: f64,
}

fn default_queue_depth() -> usize {
    12
}
fn default_early_skip_max_ms() -> i64 {
    30_000
}
fn default_early_skip_ratio() -> f64 {
    0.40
}
fn default_decay_half_life_days() -> u64 {
    30
}
fn default_like_weight() -> f64 {
    1.0
}
fn default_completed_weight() -> f64 {
    0.2
}
fn default_early_skip_weight() -> f64 {
    -1.0
}
fn default_skip_signal_cap() -> f64 {
    -2.0
}
fn default_affinity_gate() -> usize {
    3
}
fn default_affinity_artist() -> f64 {
    1.0
}
fn default_affinity_genre() -> f64 {
    0.8
}
fn default_affinity_album() -> f64 {
    0.5
}
fn default_affinity_year() -> f64 {
    0.2
}
fn default_genre_floor() -> f64 {
    0.20
}
fn default_genre_temperature() -> f64 {
    1.5
}
fn default_genre_max_share() -> f64 {
    0.50
}
fn default_noise_max() -> f64 {
    0.5
}
fn default_top_k() -> usize {
    30
}
fn default_top_k_per_artist() -> usize {
    3
}
fn default_recent_repeat_picks() -> usize {
    10
}
fn default_recent_repeat_days() -> u64 {
    3
}
fn default_artist_cooldown_window() -> usize {
    3
}
fn default_artist_cooldown_max() -> usize {
    1
}
fn default_artist_cooldown_window2() -> usize {
    8
}
fn default_artist_cooldown_max2() -> usize {
    2
}
fn default_share_window() -> usize {
    50
}
fn default_artist_share_cap() -> f64 {
    0.10
}
fn default_share_penalty() -> f64 {
    0.2
}
fn default_discovery_e() -> f64 {
    0.20
}
fn default_discovery_e_min() -> f64 {
    0.10
}
fn default_discovery_e_max() -> f64 {
    0.30
}
fn default_adapt_window() -> usize {
    5
}
fn default_adapt_high() -> f64 {
    0.8
}
fn default_adapt_low() -> f64 {
    0.2
}
fn default_adapt_agreement() -> usize {
    2
}
fn default_force_familiar_after() -> usize {
    2
}
fn default_streak_min() -> usize {
    3
}
fn default_shift_selections() -> usize {
    5
}
fn default_shift_factor() -> f64 {
    0.3
}
fn default_rediscover_days() -> u64 {
    60
}
fn default_new_addition_days() -> u64 {
    30
}
fn default_retry_cooldown_days() -> u64 {
    30
}
fn default_discovery_base() -> f64 {
    0.5
}
fn default_novelty_unexplored() -> f64 {
    1.0
}
fn default_novelty_rediscovered() -> f64 {
    0.6
}
fn default_novelty_new() -> f64 {
    0.8
}
fn default_similarity_bonus() -> f64 {
    0.5
}
fn default_familiarity_penalty() -> f64 {
    0.3
}
fn default_discovery_jitter() -> f64 {
    0.3
}

impl Default for SequencerConfig {
    fn default() -> Self {
        Self {
            queue_depth: default_queue_depth(),
            early_skip_max_ms: default_early_skip_max_ms(),
            early_skip_ratio: default_early_skip_ratio(),
            decay_half_life_days: default_decay_half_life_days(),
            like_weight: default_like_weight(),
            completed_weight: default_completed_weight(),
            early_skip_weight: default_early_skip_weight(),
            skip_signal_cap: default_skip_signal_cap(),
            affinity_gate: default_affinity_gate(),
            affinity_artist_w: default_affinity_artist(),
            affinity_genre_w: default_affinity_genre(),
            affinity_album_w: default_affinity_album(),
            affinity_year_w: default_affinity_year(),
            genre_floor: default_genre_floor(),
            genre_temperature: default_genre_temperature(),
            genre_max_share: default_genre_max_share(),
            noise_max: default_noise_max(),
            top_k: default_top_k(),
            top_k_per_artist: default_top_k_per_artist(),
            recent_repeat_picks: default_recent_repeat_picks(),
            recent_repeat_days: default_recent_repeat_days(),
            artist_cooldown_window: default_artist_cooldown_window(),
            artist_cooldown_max: default_artist_cooldown_max(),
            artist_cooldown_window2: default_artist_cooldown_window2(),
            artist_cooldown_max2: default_artist_cooldown_max2(),
            share_window: default_share_window(),
            artist_share_cap: default_artist_share_cap(),
            artist_share_penalty: default_share_penalty(),
            discovery_e: default_discovery_e(),
            discovery_e_min: default_discovery_e_min(),
            discovery_e_max: default_discovery_e_max(),
            discovery_adapt_window: default_adapt_window(),
            discovery_skip_high: default_adapt_high(),
            discovery_skip_low: default_adapt_low(),
            discovery_agreement: default_adapt_agreement(),
            force_familiar_after: default_force_familiar_after(),
            streak_min: default_streak_min(),
            context_shift_selections: default_shift_selections(),
            context_shift_factor: default_shift_factor(),
            rediscover_days: default_rediscover_days(),
            new_addition_days: default_new_addition_days(),
            retry_cooldown_days: default_retry_cooldown_days(),
            discovery_base: default_discovery_base(),
            novelty_unexplored: default_novelty_unexplored(),
            novelty_rediscovered: default_novelty_rediscovered(),
            novelty_new_addition: default_novelty_new(),
            similarity_bonus: default_similarity_bonus(),
            familiarity_penalty: default_familiarity_penalty(),
            discovery_jitter: default_discovery_jitter(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
    #[serde(default = "default_db_path")]
    pub db_path: PathBuf,
    #[serde(default)]
    pub library_roots: Vec<RootConfig>,
    #[serde(default = "default_rescan")]
    pub rescan: RescanConfig,
    pub webauthn: Option<WebauthnConfig>,
    #[serde(default = "default_session")]
    pub session: SessionConfig,
    #[serde(default = "default_security")]
    pub security: SecurityConfig,
    #[serde(default = "default_quality_cfg")]
    pub quality: QualityConfig,
    #[serde(default = "default_transcode")]
    pub transcode: TranscodeConfig,
    #[serde(default = "default_cache_cfg")]
    pub cache: CacheConfig,
    #[serde(default)]
    pub backup: BackupConfig,
    #[serde(default)]
    pub enrichment: EnrichmentConfig,
    #[serde(default)]
    pub imports: ImportsConfig,
    #[serde(default)]
    pub sequencer: SequencerConfig,
}

/// ListenBrainz history import limits (design.md Decision 13): the
/// streaming parser enforces every one of these; defaults pin the
/// design's verified values.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ImportsConfig {
    /// Max uploaded archive size in MiB.
    #[serde(default = "default_import_max_upload_mb")]
    pub max_upload_mb: u64,
    /// Max entries (files/dirs) in the archive.
    #[serde(default = "default_import_max_entries")]
    pub max_entries: usize,
    /// Max total uncompressed bytes streamed, in MiB.
    #[serde(default = "default_import_max_uncompressed_mb")]
    pub max_uncompressed_mb: u64,
    /// Max single JSONL line length in bytes.
    #[serde(default = "default_import_max_line_bytes")]
    pub max_line_bytes: usize,
    /// Imports per user per hour.
    #[serde(default = "default_import_rate_per_hour")]
    pub rate_per_hour: u32,
}

fn default_import_max_upload_mb() -> u64 {
    50
}
fn default_import_max_entries() -> usize {
    2_000
}
fn default_import_max_uncompressed_mb() -> u64 {
    250
}
fn default_import_max_line_bytes() -> usize {
    64 * 1024
}
fn default_import_rate_per_hour() -> u32 {
    5
}

impl Default for ImportsConfig {
    fn default() -> Self {
        Self {
            max_upload_mb: default_import_max_upload_mb(),
            max_entries: default_import_max_entries(),
            max_uncompressed_mb: default_import_max_uncompressed_mb(),
            max_line_bytes: default_import_max_line_bytes(),
            rate_per_hour: default_import_rate_per_hour(),
        }
    }
}

fn default_rescan() -> RescanConfig {
    RescanConfig {
        schedule_secs: default_schedule_secs(),
    }
}

fn default_session() -> SessionConfig {
    SessionConfig {
        cookie_secure: true,
        same_site: "Lax".to_string(),
        max_concurrent: default_max_concurrent(),
        lifetime_days: default_lifetime_days(),
    }
}

fn default_security() -> SecurityConfig {
    SecurityConfig {
        trusted_proxy_cidrs: Vec::new(),
        origin_allowlist: Vec::new(),
        auth_rate_per_min: default_auth_rate(),
        stream_rate_per_min: default_stream_rate(),
    }
}

fn default_quality_cfg() -> QualityConfig {
    QualityConfig {
        codec: default_codec(),
        container: default_container(),
        levels: default_levels(),
        default_level: default_quality(),
    }
}

fn default_transcode() -> TranscodeConfig {
    TranscodeConfig {
        concurrency: default_concurrency(),
        cache_dir: default_cache_dir(),
        cache_max_mb: default_cache_max_mb(),
        disk_reserve_mb: default_disk_reserve_mb(),
        timeout_secs: default_transcode_timeout_secs(),
    }
}

fn default_listen_addr() -> String {
    "127.0.0.1:8080".to_string()
}
fn default_db_path() -> PathBuf {
    PathBuf::from("locast.db")
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen_addr: default_listen_addr(),
            db_path: default_db_path(),
            library_roots: Vec::new(),
            rescan: default_rescan(),
            webauthn: None,
            session: default_session(),
            security: default_security(),
            quality: default_quality_cfg(),
            transcode: default_transcode(),
            cache: default_cache_cfg(),
            backup: BackupConfig::default(),
            enrichment: EnrichmentConfig::default(),
            imports: ImportsConfig::default(),
            sequencer: SequencerConfig::default(),
        }
    }
}

/// Path of the active config file (`LOCAST_CONFIG` or `locast.toml`);
/// the file may not exist (defaults mode). Used e.g. by the backup
/// config-file copy.
pub fn config_path() -> PathBuf {
    std::env::var("LOCAST_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("locast.toml"))
}

/// Load configuration from `LOCAST_CONFIG` or `locast.toml`.
///
/// A provided file is parsed strictly (unknown fields rejected) and validated;
/// all validation failures are aggregated into one clear error. A missing file
/// means built-in defaults, which start the service in a degraded mode
/// (warned, not fatal) so local smoke runs work before roots/webauthn exist.
pub fn load() -> anyhow::Result<Config> {
    let path = config_path();
    let path_disp = path.display().to_string();
    let config: Config = match std::fs::read_to_string(&path) {
        Ok(text) => {
            let config: Config = toml::from_str(&text)
                .map_err(|e| anyhow::anyhow!("config {path_disp}: {e}"))?;
            config.validate()?;
            config
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(err) => return Err(anyhow::anyhow!("config {path_disp}: {err}")),
    };
    Ok(config)
}

fn parse_cidr(value: &str) -> Option<()> {
    let (addr, prefix) = value.split_once('/')?;
    let ip: IpAddr = if addr.contains(':') {
        IpAddr::V6(addr.parse::<Ipv6Addr>().ok()?)
    } else {
        IpAddr::V4(addr.parse::<Ipv4Addr>().ok()?)
    };
    let bits = if ip.is_ipv4() { 32 } else { 128 };
    let prefix: u8 = prefix.parse().ok()?;
    if prefix as u32 > bits {
        return None;
    }
    Some(())
}

impl Config {
    pub fn validate(&self) -> anyhow::Result<()> {
        let mut errors: Vec<String> = Vec::new();

        if self.library_roots.is_empty() {
            errors.push("library_roots: at least one root is required".to_string());
        }
        let mut seen = std::collections::HashSet::new();
        for root in &self.library_roots {
            if root.path.as_os_str().is_empty() {
                errors.push("library_roots: path must not be empty".to_string());
            }
            if !seen.insert(root.path.clone()) {
                errors.push(format!(
                    "library_roots: duplicate root path {}",
                    root.path.display()
                ));
            }
            if root.poll_interval_secs == 0 {
                errors.push(format!(
                    "library_roots[{}]: poll_interval_secs must be > 0",
                    root.path.display()
                ));
            }
        }
        if self.rescan.schedule_secs == 0 {
            errors.push("rescan.schedule_secs must be > 0".to_string());
        }

        if self.backup.keep == 0 {
            errors.push("backup.keep must be > 0".to_string());
        }
        if self.backup.schedule_secs == 0 {
            errors.push("backup.schedule_secs must be > 0".to_string());
        }
        if self.backup.dir.as_os_str().is_empty() {
            errors.push("backup.dir must not be empty".to_string());
        }
        // Warm-cache policy (change: degraded-mode-caching, Decision 8).
        if self.cache.fill_concurrency == 0 {
            errors.push("cache.fill_concurrency must be > 0".to_string());
        }
        if self.cache.watermark_pct == 0 || self.cache.watermark_pct > 100 {
            errors.push("cache.watermark_pct must be in 1..=100".to_string());
        }
        if !self.cache.newness_weight.is_finite() || self.cache.newness_weight < 0.0 {
            errors.push("cache.newness_weight must be finite and >= 0".to_string());
        }
        if !self.cache.heat_weight.is_finite() || self.cache.heat_weight < 0.0 {
            errors.push("cache.heat_weight must be finite and >= 0".to_string());
        }
        // Snapshots must live outside every library root — an indexed
        // snapshot DB would be scanned as library content.
        for root in &self.library_roots {
            if self.backup.dir.starts_with(&root.path) {
                errors.push(format!(
                    "backup.dir '{}' is inside library root '{}' — snapshots must live outside the roots",
                    self.backup.dir.display(),
                    root.path.display()
                ));
            }
        }

        // Enrichment (Decision 12): the minimum request interval is
        // mandatory (>= 1s); batches and TTLs must be sane.
        if self.enrichment.min_request_interval_ms < 1_000 {
            errors.push(
                "enrichment.min_request_interval_ms must be >= 1000 (mandatory minimum interval)"
                    .to_string(),
            );
        }
        if self.enrichment.batch_size == 0 || self.enrichment.batch_size > 500 {
            errors.push("enrichment.batch_size must be between 1 and 500".to_string());
        }
        if self.imports.max_upload_mb == 0
            || self.imports.max_entries == 0
            || self.imports.max_uncompressed_mb == 0
            || self.imports.max_line_bytes == 0
            || self.imports.rate_per_hour == 0
        {
            errors.push("imports limits must be non-zero".to_string());
        }
        if self.enrichment.cache_ttl_days == 0 {
            errors.push("enrichment.cache_ttl_days must be > 0".to_string());
        }
        if self.enrichment.miss_ttl_days == 0 {
            errors.push("enrichment.miss_ttl_days must be > 0".to_string());
        }
        if !self.enrichment.api_base.starts_with("http://")
            && !self.enrichment.api_base.starts_with("https://")
        {
            errors.push("enrichment.api_base must be an http(s) URL".to_string());
        }
        if !self.enrichment.similar_api_base.starts_with("http://")
            && !self.enrichment.similar_api_base.starts_with("https://")
        {
            errors.push("enrichment.similar_api_base must be an http(s) URL".to_string());
        }
        if self.enrichment.user_agent.trim().is_empty() {
            errors.push("enrichment.user_agent must not be empty".to_string());
        }

        match &self.webauthn {
            None => errors.push(
                "webauthn: rp_id and origins are required (public hostname behind TLS proxy)"
                    .to_string(),
            ),
            Some(wa) => {
                if wa.rp_id.trim().is_empty() {
                    errors.push("webauthn.rp_id must not be empty".to_string());
                }
                if wa.origins.is_empty() {
                    errors.push("webauthn.origins must not be empty".to_string());
                }
                for origin in &wa.origins {
                    // https is required in production; http is allowed
                    // only for loopback hosts (the WebAuthn platform
                    // treats them as secure contexts — device testing
                    // via `adb reverse` lands here).
                    let loopback_dev = url::Url::parse(origin).is_ok_and(|u| {
                        u.scheme() == "http"
                            && matches!(
                                u.host_str(),
                                Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
                            )
                    });
                    if !origin.starts_with("https://") && !loopback_dev {
                        errors.push(format!(
                            "webauthn.origins: '{origin}' must be an https origin \
                             (http only for localhost/127.0.0.1/[::1] development)"
                        ));
                    }
                }
            }
        }

        match self.session.same_site.as_str() {
            "Lax" | "Strict" | "None" => {}
            other => errors.push(format!(
                "session.same_site: '{other}' not one of Lax/Strict/None"
            )),
        }
        if self.session.max_concurrent == 0 {
            errors.push("session.max_concurrent must be > 0".to_string());
        }
        if self.session.lifetime_days == 0 {
            errors.push("session.lifetime_days must be > 0".to_string());
        }

        for cidr in &self.security.trusted_proxy_cidrs {
            if parse_cidr(cidr).is_none() {
                errors.push(format!("security.trusted_proxy_cidrs: '{cidr}' is not a valid CIDR"));
            }
        }
        for origin in &self.security.origin_allowlist {
            if !origin.starts_with("https://") {
                errors.push(format!(
                    "security.origin_allowlist: '{origin}' must be an https origin"
                ));
            }
        }
        if self.security.auth_rate_per_min == 0 {
            errors.push("security.auth_rate_per_min must be > 0".to_string());
        }
        if self.security.stream_rate_per_min == 0 {
            errors.push("security.stream_rate_per_min must be > 0".to_string());
        }

        if self.quality.levels.is_empty() {
            errors.push("quality.levels must not be empty".to_string());
        }
        if !self.quality.levels.contains(&self.quality.default_level) {
            errors.push(format!(
                "quality.default_level {} not present in quality.levels {:?}",
                self.quality.default_level, self.quality.levels
            ));
        }
        // The ladder is an ordered set of bitrate steps: strictly ascending
        // and all positive (Decision 5).
        if self.quality.levels.iter().any(|&l| l == 0) {
            errors.push("quality.levels must be positive".to_string());
        }
        if self.quality.levels.windows(2).any(|w| w[0] >= w[1]) {
            errors.push(format!(
                "quality.levels must be strictly ascending (no duplicates/unsorted rungs): {:?}",
                self.quality.levels
            ));
        }
        if self.quality.codec.trim().is_empty() {
            errors.push("quality.codec must not be empty".to_string());
        }
        if self.quality.container.trim().is_empty() {
            errors.push("quality.container must not be empty".to_string());
        }

        if self.transcode.concurrency == 0 {
            errors.push("transcode.concurrency must be > 0".to_string());
        }
        if self.transcode.cache_max_mb == 0 {
            errors.push("transcode.cache_max_mb must be > 0".to_string());
        }
        if self.transcode.timeout_secs == 0 {
            errors.push("transcode.timeout_secs must be > 0".to_string());
        }

        let s = &self.sequencer;
        if s.queue_depth < 8 {
            errors.push(format!(
                "sequencer.queue_depth must be >= 8 (got {})",
                s.queue_depth
            ));
        }
        if s.early_skip_max_ms <= 0 {
            errors.push("sequencer.early_skip_max_ms must be > 0".to_string());
        }
        if !(0.0..1.0).contains(&s.early_skip_ratio) {
            errors.push("sequencer.early_skip_ratio must be within (0, 1)".to_string());
        }
        if s.decay_half_life_days == 0 {
            errors.push("sequencer.decay_half_life_days must be > 0".to_string());
        }
        if s.skip_signal_cap >= 0.0 {
            errors.push("sequencer.skip_signal_cap must be negative".to_string());
        }
        if s.early_skip_weight >= 0.0 {
            errors.push("sequencer.early_skip_weight must be negative".to_string());
        }
        if !(0.0..1.0).contains(&s.genre_floor) {
            errors.push("sequencer.genre_floor must be within [0, 1)".to_string());
        }
        if s.genre_temperature <= 0.0 {
            errors.push("sequencer.genre_temperature must be > 0".to_string());
        }
        if !(0.0..1.0).contains(&s.genre_max_share) {
            errors.push("sequencer.genre_max_share must be within (0, 1)".to_string());
        }
        // Decision 6: discovery E stays within [0.10, 0.30] and is never 0.
        if s.discovery_e < s.discovery_e_min || s.discovery_e > s.discovery_e_max {
            errors.push(format!(
                "sequencer.discovery_e must be within [{}, {}] (never 0)",
                s.discovery_e_min, s.discovery_e_max
            ));
        }
        if s.discovery_e_min < 0.10 || s.discovery_e_max > 0.30 || s.discovery_e_min <= 0.0 {
            errors.push(
                "sequencer discovery bounds must stay within [0.10, 0.30]".to_string(),
            );
        }
        if s.discovery_adapt_window == 0 || s.discovery_agreement == 0 {
            errors.push(
                "sequencer.discovery_adapt_window / discovery_agreement must be > 0".to_string(),
            );
        }
        if s.streak_min < 2 {
            errors.push("sequencer.streak_min must be >= 2".to_string());
        }
        if !(0.0..=1.0).contains(&s.context_shift_factor) {
            errors.push("sequencer.context_shift_factor must be within [0, 1]".to_string());
        }
        if s.top_k == 0 || s.top_k_per_artist == 0 {
            errors.push("sequencer.top_k / top_k_per_artist must be > 0".to_string());
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "invalid configuration:\n  - {}",
                errors.join("\n  - ")
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_toml() -> String {
        r#"
listen_addr = "127.0.0.1:8090"
db_path = "test.db"

[[library_roots]]
path = "/srv/music"
kind = "local"

[[library_roots]]
path = "//nas/music"
kind = "nas"
watcher = "poll"
poll_interval_secs = 120

[webauthn]
rp_id = "radio.example.com"
origins = ["https://radio.example.com"]

[session]
max_concurrent = 5

[security]
trusted_proxy_cidrs = ["10.0.0.0/8"]
origin_allowlist = ["https://radio.example.com"]

[quality]
levels = [64, 128, 192, 256]
default_level = 192
"#
        .to_string()
    }

    #[test]
    fn valid_config_loads_with_defaults() {
        let cfg: Config = toml::from_str(&valid_toml()).expect("parse");
        cfg.validate().expect("validate");
        assert_eq!(cfg.listen_addr, "127.0.0.1:8090");
        assert_eq!(cfg.library_roots.len(), 2);
        assert_eq!(cfg.quality.default_level, 192);
        assert_eq!(cfg.session.lifetime_days, 30);
    }

    #[test]
    fn defaults_validate_when_webauthn_present() {
        let mut cfg = Config::default();
        cfg.library_roots.push(RootConfig {
            path: PathBuf::from("/srv/music"),
            kind: RootKind::Local,
            watcher: WatcherMode::Native,
            poll_interval_secs: 300,
        });
        cfg.webauthn = Some(WebauthnConfig {
            native_key_hashes: Vec::new(),
            native_origins: Vec::new(),
            rp_id: "radio.example.com".to_string(),
            origins: vec!["https://radio.example.com".to_string()],
        });
        cfg.validate().expect("defaults validate");
        // Backup defaults: daily, keep 7, dir outside the roots.
        assert_eq!(cfg.backup.schedule_secs, 86_400);
        assert_eq!(cfg.backup.keep, 7);
        assert_eq!(cfg.backup.dir, PathBuf::from("backups"));
    }

    #[test]
    fn webauthn_origins_require_https_except_loopback_dev() {
        let mut cfg = Config::default();
        cfg.library_roots.push(RootConfig {
            path: PathBuf::from("/srv/music"),
            kind: RootKind::Local,
            watcher: WatcherMode::Native,
            poll_interval_secs: 300,
        });
        // https: fine.
        cfg.webauthn = Some(WebauthnConfig {
            native_key_hashes: Vec::new(),
            native_origins: Vec::new(),
            rp_id: "radio.example.com".into(),
            origins: vec!["https://radio.example.com".into()],
        });
        cfg.validate().expect("https origin validates");
        // Loopback http: development exception (adb reverse device tests).
        for origin in [
            "http://localhost:18098",
            "http://127.0.0.1:18098",
            "http://[::1]:18098",
        ] {
            cfg.webauthn = Some(WebauthnConfig {
                native_key_hashes: Vec::new(),
                native_origins: Vec::new(),
                rp_id: "localhost".into(),
                origins: vec![origin.into()],
            });
            cfg.validate().unwrap_or_else(|e| panic!("{origin} rejected: {e}"));
        }
        // Non-loopback http: rejected.
        cfg.webauthn = Some(WebauthnConfig {
            native_key_hashes: Vec::new(),
            native_origins: Vec::new(),
            rp_id: "radio.example.com".into(),
            origins: vec!["http://radio.example.com".into()],
        });
        let err = cfg.validate().expect_err("http origin rejected");
        assert!(err.to_string().contains("https origin"));
        // Lookalike hostnames are not loopback.
        cfg.webauthn = Some(WebauthnConfig {
            native_key_hashes: Vec::new(),
            native_origins: Vec::new(),
            rp_id: "localhost.example.com".into(),
            origins: vec!["http://localhost.example.com:18098".into()],
        });
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn enrichment_interval_is_mandatory_and_defaults_sane() {
        let cfg = EnrichmentConfig::default();
        assert_eq!(cfg.min_request_interval_ms, 1_000, "mandatory >= 1s default");
        assert_eq!(cfg.batch_size, 200);
        assert_eq!(cfg.cache_ttl_days, 90);
        assert_eq!(cfg.miss_ttl_days, 30);
        assert!(!cfg.daily_sweep, "daily sweep is off by default");
        assert!(cfg.user_agent.contains("locast"), "identifying User-Agent");

        let mut bad = Config::default();
        bad.library_roots.push(RootConfig {
            path: PathBuf::from("/srv/music"),
            kind: RootKind::Local,
            watcher: WatcherMode::Native,
            poll_interval_secs: 300,
        });
        bad.webauthn = Some(WebauthnConfig {
            native_key_hashes: Vec::new(),
            native_origins: Vec::new(),
            rp_id: "radio.example.com".to_string(),
            origins: vec!["https://radio.example.com".to_string()],
        });
        bad.enrichment.min_request_interval_ms = 500;
        bad.enrichment.batch_size = 0;
        let err = bad.validate().expect_err("sub-second interval rejected");
        assert!(err.to_string().contains("min_request_interval_ms"));
        assert!(err.to_string().contains("batch_size"));
    }

    #[test]
    fn imports_limits_have_design_defaults_and_must_be_nonzero() {
        let cfg = ImportsConfig::default();
        assert_eq!(cfg.max_upload_mb, 50);
        assert_eq!(cfg.max_entries, 2_000);
        assert_eq!(cfg.max_uncompressed_mb, 250);
        assert_eq!(cfg.max_line_bytes, 64 * 1024);
        assert_eq!(cfg.rate_per_hour, 5);

        let mut bad = Config::default();
        bad.imports.max_line_bytes = 0;
        bad.imports.rate_per_hour = 0;
        let err = bad.validate().expect_err("zero limits rejected");
        assert!(err.to_string().contains("imports limits"));
    }

    #[test]
    fn backup_dir_inside_library_root_is_rejected() {
        let mut cfg = Config::default();
        cfg.library_roots.push(RootConfig {
            path: PathBuf::from("/srv/music"),
            kind: RootKind::Local,
            watcher: WatcherMode::Native,
            poll_interval_secs: 300,
        });
        cfg.webauthn = Some(WebauthnConfig {
            native_key_hashes: Vec::new(),
            native_origins: Vec::new(),
            rp_id: "radio.example.com".to_string(),
            origins: vec!["https://radio.example.com".to_string()],
        });
        cfg.backup.dir = PathBuf::from("/srv/music/backups");
        let err = cfg.validate().expect_err("inside-root backup dir rejected");
        assert!(err.to_string().contains("outside the roots"), "{err}");
        // A sibling directory is fine.
        cfg.backup.dir = PathBuf::from("/srv/backups");
        cfg.validate().expect("sibling dir validates");
    }

    #[test]
    fn backup_keep_and_schedule_must_be_positive() {
        let mut cfg = Config::default();
        cfg.library_roots.push(RootConfig {
            path: PathBuf::from("/srv/music"),
            kind: RootKind::Local,
            watcher: WatcherMode::Native,
            poll_interval_secs: 300,
        });
        cfg.webauthn = Some(WebauthnConfig {
            native_key_hashes: Vec::new(),
            native_origins: Vec::new(),
            rp_id: "radio.example.com".to_string(),
            origins: vec!["https://radio.example.com".to_string()],
        });
        cfg.backup.keep = 0;
        cfg.backup.schedule_secs = 0;
        let err = cfg.validate().expect_err("zero keep/schedule rejected");
        assert!(err.to_string().contains("backup.keep"));
        assert!(err.to_string().contains("backup.schedule_secs"));
    }

    #[test]
    fn cache_section_defaults_apply() {
        // No [cache] section: every knob takes its design default
        // (change: degraded-mode-caching, Decision 8).
        let cfg: Config = toml::from_str(&valid_toml()).expect("parse");
        cfg.validate().expect("validate");
        let c = &cfg.cache;
        assert!(c.warm_enabled);
        assert_eq!(c.fill_concurrency, 1);
        assert_eq!(c.fill_rate_limit, 256 * 1024);
        assert!(c.backlog_enabled);
        assert_eq!(c.watermark_pct, 90);
        assert_eq!(c.grace_days, 14);
        assert_eq!(c.newness_weight, 1.0);
        assert_eq!(c.heat_weight, 1.0);

        // Explicit values override; unspecified keys keep defaults.
        let toml = format!(
            "{}\n[cache]\nfill_concurrency = 2\nwatermark_pct = 80\n",
            valid_toml()
        );
        let cfg: Config = toml::from_str(&toml).expect("parse");
        cfg.validate().expect("validate");
        assert_eq!(cfg.cache.fill_concurrency, 2);
        assert_eq!(cfg.cache.watermark_pct, 80);
        assert_eq!(cfg.cache.fill_rate_limit, 256 * 1024);
        assert!(cfg.cache.warm_enabled);
    }

    #[test]
    fn cache_invalid_values_rejected() {
        let mut cfg = Config::default();
        cfg.library_roots.push(RootConfig {
            path: PathBuf::from("/srv/music"),
            kind: RootKind::Local,
            watcher: WatcherMode::Native,
            poll_interval_secs: 300,
        });
        cfg.webauthn = Some(WebauthnConfig {
            native_key_hashes: Vec::new(),
            native_origins: Vec::new(),
            rp_id: "radio.example.com".to_string(),
            origins: vec!["https://radio.example.com".to_string()],
        });

        cfg.cache.fill_concurrency = 0;
        let err = cfg.validate().expect_err("zero fill workers rejected");
        assert!(err.to_string().contains("cache.fill_concurrency"));
        cfg.cache.fill_concurrency = 1;

        cfg.cache.watermark_pct = 0;
        let err = cfg.validate().expect_err("zero watermark rejected");
        assert!(err.to_string().contains("cache.watermark_pct"));
        cfg.cache.watermark_pct = 101;
        let err = cfg.validate().expect_err("over-100 watermark rejected");
        assert!(err.to_string().contains("cache.watermark_pct"));
        cfg.cache.watermark_pct = 90;

        cfg.cache.newness_weight = -1.0;
        let err = cfg.validate().expect_err("negative newness weight rejected");
        assert!(err.to_string().contains("cache.newness_weight"));
        cfg.cache.newness_weight = f64::NAN;
        let err = cfg.validate().expect_err("NaN newness weight rejected");
        assert!(err.to_string().contains("cache.newness_weight"));
        cfg.cache.newness_weight = 1.0;

        cfg.cache.heat_weight = -0.5;
        let err = cfg.validate().expect_err("negative heat weight rejected");
        assert!(err.to_string().contains("cache.heat_weight"));
        cfg.cache.heat_weight = 1.0;

        // Legal edge values stay legal: 0 rate cap = no pacing, 0 grace
        // days = no newborn floor, both switches independently off.
        cfg.cache.fill_rate_limit = 0;
        cfg.cache.grace_days = 0;
        cfg.cache.warm_enabled = false;
        cfg.cache.backlog_enabled = false;
        cfg.validate().expect("legal edges accepted");
    }

    #[test]
    fn unknown_field_is_rejected() {
        let toml = valid_toml() + "\nnope = 1\n";
        let err = toml::from_str::<Config>(&toml).expect_err("deny unknown fields");
        assert!(err.to_string().contains("nope"));
    }

    #[test]
    fn bad_cidr_is_rejected() {
        let toml = valid_toml().replace("10.0.0.0/8", "10.0.0.0/99");
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("CIDR"));
    }

    #[test]
    fn default_level_must_be_in_levels() {
        let toml = valid_toml().replace("default_level = 192", "default_level = 200");
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("default_level"));
    }

    #[test]
    fn valid_custom_quality_ladder_accepted() {
        // The ladder is config-driven: the design's deferred AAC example
        // ladder (96/160/256) validates.
        let toml = valid_toml().replace(
            "[quality]\nlevels = [64, 128, 192, 256]\ndefault_level = 192",
            "[quality]\ncodec = \"aac\"\ncontainer = \"mp4\"\nlevels = [96, 160, 256]\ndefault_level = 160",
        );
        let cfg: Config = toml::from_str(&toml).expect("parse");
        cfg.validate().expect("AAC ladder validates");
        assert_eq!(cfg.quality.codec, "aac");
        assert_eq!(cfg.quality.container, "mp4");
        assert_eq!(cfg.quality.levels, vec![96, 160, 256]);
        assert_eq!(cfg.quality.default_level, 160);
    }

    #[test]
    fn quality_levels_must_be_strictly_ascending() {
        let toml = valid_toml().replace(
            "levels = [64, 128, 192, 256]",
            "levels = [256, 192, 128, 64]",
        );
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("strictly ascending"));
    }

    #[test]
    fn quality_duplicate_levels_rejected() {
        let toml = valid_toml().replace(
            "levels = [64, 128, 192, 256]",
            "levels = [64, 128, 128, 192, 256]",
        );
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("strictly ascending"));
    }

    #[test]
    fn quality_zero_level_rejected() {
        let toml = valid_toml().replace(
            "levels = [64, 128, 192, 256]",
            "levels = [0, 128, 192, 256]",
        );
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("must be positive"));
    }

    #[test]
    fn quality_empty_codec_rejected() {
        let toml = valid_toml().replace("[quality]\n", "[quality]\ncodec = \"\"\n");
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("quality.codec"));
    }

    #[test]
    fn transcode_timeout_must_be_positive() {
        let toml = format!("{}\n[transcode]\ntimeout_secs = 0\n", valid_toml());
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("timeout_secs"));
        // Default is positive.
        let cfg: Config = toml::from_str(&valid_toml()).expect("parse");
        assert!(cfg.transcode.timeout_secs > 0);
    }

    #[test]
    fn select_level_default_rule() {
        // Decision 5: known rung -> that rung; unknown/absent -> default.
        let q = QualityConfig {
            codec: "opus".to_string(),
            container: "ogg".to_string(),
            levels: vec![64, 128, 192, 256],
            default_level: 192,
        };
        assert_eq!(q.select_level(None), 192);
        assert_eq!(q.select_level(Some(64)), 64);
        assert_eq!(q.select_level(Some(256)), 256);
        assert_eq!(q.select_level(Some(200)), 192, "unknown rung falls back");
        assert_eq!(q.select_level(Some(0)), 192);
    }

    #[test]
    fn empty_roots_rejected() {
        let toml = valid_toml().replace(
            "[[library_roots]]\npath = \"/srv/music\"\nkind = \"local\"\n\n[[library_roots]]\npath = \"//nas/music\"\nkind = \"nas\"\nwatcher = \"poll\"\npoll_interval_secs = 120\n",
            "",
        );
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("library_roots"));
    }

    #[test]
    fn http_origin_rejected() {
        let toml = valid_toml().replace("https://radio.example.com", "http://radio.example.com");
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("https"));
    }

    #[test]
    fn sequencer_defaults_validate() {
        // An all-defaults [sequencer] section must validate.
        let toml = format!("{}\n[sequencer]\n", valid_toml());
        let cfg: Config = toml::from_str(&toml).expect("parse");
        cfg.validate().expect("sequencer defaults validate");
        assert_eq!(cfg.sequencer.queue_depth, 12);
        assert!((cfg.sequencer.discovery_e - 0.20).abs() < f64::EPSILON);
    }

    #[test]
    fn sequencer_queue_depth_minimum_enforced() {
        let toml = format!("{}\n[sequencer]\nqueue_depth = 4\n", valid_toml());
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("queue_depth"));
    }

    #[test]
    fn sequencer_discovery_e_bounds_enforced() {
        // Decision 6: E stays within [0.10, 0.30] and is never 0.
        let toml = format!("{}\n[sequencer]\ndiscovery_e = 0.5\n", valid_toml());
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("discovery_e"));

        let toml = format!("{}\n[sequencer]\ndiscovery_e = 0.0\n", valid_toml());
        let cfg: Config = toml::from_str(&toml).expect("parse");
        let err = cfg.validate().expect_err("validate fails");
        assert!(err.to_string().contains("discovery_e"));
    }

    #[test]
    fn sequencer_unknown_field_rejected() {
        let toml = format!("{}\n[sequencer]\nnope = 1\n", valid_toml());
        let err = toml::from_str::<Config>(&toml).expect_err("parse fails");
        assert!(err.to_string().contains("nope"));
    }
}
