//! ListenBrainz-derived metadata enrichment (design.md Decision 12, task
//! 8.2): a persisted, resumable background worker that fetches **only
//! unknown or TTL-expired recording MBIDs** in batches under a mandatory
//! minimum request interval, with hybrid backoff and the miss-vs-failure
//! matrix pinned in Decision 12. Sequencing reads only the cached
//! `mb_recording_metadata` — an API outage can never block the radio.
//!
//! Triggers: after each completed library index, after ListenBrainz
//! import jobs (section 9), the `locast enrich` CLI, and an optional
//! daily sweep (off by default).

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use tokio::sync::{Mutex, Notify};

use crate::config::EnrichmentConfig;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// ------------------------------------------------------------------ types

/// One canonical genre/tag entry (Decision 12: `genre_mbid`, name, tag
/// count). `mbid` is `None` for ListenBrainz tag names that carry none.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GenreTag {
    pub mbid: Option<String>,
    pub name: String,
    pub count: u32,
}

/// Canonical recording metadata stored in `mb_recording_metadata`.
#[derive(Debug, Clone, Default)]
pub struct RecordingMeta {
    pub artist_credits: String,
    pub genres: Vec<GenreTag>,
    pub tags: Vec<GenreTag>,
    pub release_year: Option<i64>,
    pub isrcs: Vec<String>,
    pub caa_id: Option<i64>,
}

/// API-level failure classification (Decision 12 miss-vs-failure matrix):
/// only well-formed 200 JSON absences are misses; everything retryable
/// here must never negative-cache.
#[derive(Debug, Clone, PartialEq)]
pub enum ApiError {
    /// 429 carrying rate-limit headers: wait
    /// `max(X-RateLimit-Reset-In, Retry-After)`, capped at 1h.
    RateLimited {
        reset_in: Option<u64>,
        retry_after: Option<u64>,
    },
    /// Bare gateway 429 (no headers), transport failure, or 5xx:
    /// exponential backoff (1s doubling, capped 15 min).
    Retryable(String),
    /// 200 carrying an HTML browser-verification page instead of JSON:
    /// retryable failure, **never** a miss.
    HtmlVerification,
    /// 400: at least one UUID in the batch is invalid — quarantine the
    /// MBID, never a retry storm (UUIDs are pre-validated client-side).
    BadRequest,
}

/// Hybrid backoff (Decision 12): rate-limit hints win (capped 1h);
/// bare/transport/5xx failures double from 1s, capped at 15 min.
/// `attempts` is the failure count including this one.
pub fn backoff_for(err: &ApiError, attempts: usize) -> Duration {
    const CAP_RATE_LIMITED: u64 = 3_600; // 1h
    const CAP_EXPONENTIAL: u64 = 900; // 15 min
    match err {
        ApiError::RateLimited {
            reset_in,
            retry_after,
        } => {
            let hint = reset_in.unwrap_or(0).max(retry_after.unwrap_or(0));
            Duration::from_secs(hint.min(CAP_RATE_LIMITED).max(1))
        }
        ApiError::Retryable(_) | ApiError::HtmlVerification => {
            let exp = 1u64 << attempts.saturating_sub(1).min(10);
            Duration::from_secs(exp.min(CAP_EXPONENTIAL))
        }
        ApiError::BadRequest => Duration::ZERO, // quarantined: never retried
    }
}

// ----------------------------------------------------------------- client

/// One msid-only imported listen for `/1/metadata/lookup/` resolution
/// (task 8.4). Names are clipped client-side to the per-item char cap
/// before sending.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LookupItem {
    pub msid: String,
    pub artist_name: String,
    pub recording_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_name: Option<String>,
}

/// Per-item char cap for lookup names (Decision 12: respected
/// client-side; longer values are clipped, not rejected).
pub const MAX_LOOKUP_NAME_CHARS: usize = 255;

impl LookupItem {
    pub fn clipped(&self) -> Self {
        let clip = |s: &str| s.chars().take(MAX_LOOKUP_NAME_CHARS).collect();
        Self {
            msid: self.msid.clone(),
            artist_name: clip(&self.artist_name),
            recording_name: clip(&self.recording_name),
            release_name: self.release_name.as_deref().map(clip),
        }
    }
}

/// The metadata API surface the worker needs. Implemented by the real
/// ListenBrainz client and by test mocks.
pub trait MetadataClient: Send + Sync {
    /// Fetch recording metadata for validated UUIDs. The map holds the
    /// well-formed-200 entries; requested MBIDs absent from the map are
    /// Decision-12 misses. `Err` is never a miss.
    fn fetch_recordings(
        &self,
        mbids: &[String],
    ) -> impl std::future::Future<Output = Result<HashMap<String, RecordingMeta>, ApiError>> + Send;

    /// Similar-artist MBIDs for one artist (Decision 12 optional
    /// supplement; same interval/backoff rules). Empty list = cached
    /// "no similar artists".
    fn fetch_similar(
        &self,
        artist_mbid: &str,
    ) -> impl std::future::Future<Output = Result<Vec<String>, ApiError>> + Send;

    /// Batch msid-only resolution (task 8.4): `POST /1/metadata/lookup/`
    /// under the same interval/backoff rules. Returns msid → resolved
    /// recording MBID; unresolved msids are simply absent (they remain
    /// taste-only signals for the import flow).
    fn fetch_lookup(
        &self,
        items: &[LookupItem],
    ) -> impl std::future::Future<Output = Result<HashMap<String, String>, ApiError>> + Send;
}

/// Real ListenBrainz metadata API client: POST `/1/metadata/recording/`
/// (`inc` as a JSON string), GET fallback when the POST misbehaves, and
/// the Decision-12 response classification.
pub struct HttpMetaClient {
    http: reqwest::Client,
    api_base: String,
    similar_api_base: String,
}

impl HttpMetaClient {
    pub fn new(cfg: &EnrichmentConfig) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(cfg.user_agent.clone())
            .build()?;
        Ok(Self {
            http,
            api_base: cfg.api_base.trim_end_matches('/').to_string(),
            similar_api_base: cfg.similar_api_base.trim_end_matches('/').to_string(),
        })
    }

    async fn post(&self, mbids: &[String]) -> reqwest::Result<reqwest::Response> {
        self.http
            .post(format!("{}/1/metadata/recording/", self.api_base))
            .json(&serde_json::json!({
                "recording_mbids": mbids,
                "inc": "artist tag",
            }))
            .send()
            .await
    }

    async fn get(&self, mbids: &[String]) -> reqwest::Result<reqwest::Response> {
        let joined = mbids.join(",");
        self.http
            .get(format!(
                "{}/1/metadata/recording/?recording_mbids={joined}",
                self.api_base
            ))
            .send()
            .await
    }

    /// Decision-12 classification of one response.
    fn classify(res: reqwest::Response) -> impl std::future::Future<Output = Result<HashMap<String, RecordingMeta>, ApiError>> + Send {
        async {
            use reqwest::header::{CONTENT_TYPE, RETRY_AFTER};
            let status = res.status();
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let header_secs = |name: &str| {
                    res.headers()
                        .get(name)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                };
                let reset_in = header_secs("x-ratelimit-reset-in");
                let retry_after = header_secs(RETRY_AFTER.as_str());
                if reset_in.is_some() || retry_after.is_some() {
                    return Err(ApiError::RateLimited {
                        reset_in,
                        retry_after,
                    });
                }
                return Err(ApiError::Retryable("429 (bare gateway)".to_string()));
            }
            if status == reqwest::StatusCode::BAD_REQUEST {
                return Err(ApiError::BadRequest);
            }
            if !status.is_success() {
                return Err(ApiError::Retryable(format!("HTTP {status}")));
            }
            // 200: must be well-formed JSON — an HTML browser-verification
            // page (observed 2026 gateway artifact) is a retryable failure.
            let ctype = res
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            if ctype.contains("text/html") {
                return Err(ApiError::HtmlVerification);
            }
            let text = res
                .text()
                .await
                .map_err(|e| ApiError::Retryable(format!("body read: {e}")))?;
            let value: serde_json::Value = serde_json::from_str(text.trim())
                .map_err(|_| ApiError::HtmlVerification)?;
            let obj = value
                .as_object()
                .ok_or(ApiError::HtmlVerification)?;
            Ok(obj
                .iter()
                .filter_map(|(k, v)| {
                    uuid::Uuid::parse_str(k)
                        .ok()
                        .map(|u| (u.to_string(), parse_recording(v)))
                })
                .collect())
        }
    }
}

impl MetadataClient for HttpMetaClient {
    async fn fetch_recordings(
        &self,
        mbids: &[String],
    ) -> Result<HashMap<String, RecordingMeta>, ApiError> {
        let post = match self.post(mbids).await {
            Ok(res) => Self::classify(res).await,
            Err(e) => Err(ApiError::Retryable(format!("transport: {e}"))),
        };
        match post {
            Ok(v) => Ok(v),
            // GET fallback if the POST misbehaves (retryable gateway
            // artifacts only — rate-limit hints and 400s are final).
            Err(err @ (ApiError::Retryable(_) | ApiError::HtmlVerification)) => {
                tracing::debug!(error = ?err, "metadata POST retryable — GET fallback");
                match self.get(mbids).await {
                    Ok(res) => Self::classify(res).await,
                    Err(e) => {
                        Err(ApiError::Retryable(format!("GET fallback transport: {e}")))
                    }
                }
            }
            Err(other) => Err(other),
        }
    }

    async fn fetch_similar(
        &self,
        artist_mbid: &str,
    ) -> Result<Vec<String>, ApiError> {
        let enc = percent_encoding::utf8_percent_encode(
            artist_mbid,
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string();
        let res = self
            .http
            .get(format!(
                "{}/similar-artists?artist_mbid={enc}",
                self.similar_api_base
            ))
            .send()
            .await
            .map_err(|e| ApiError::Retryable(format!("transport: {e}")))?;
        let status = res.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ApiError::Retryable("429 (bare gateway)".to_string()));
        }
        if status == reqwest::StatusCode::BAD_REQUEST {
            return Err(ApiError::BadRequest);
        }
        if !status.is_success() {
            return Err(ApiError::Retryable(format!("HTTP {status}")));
        }
        let value: serde_json::Value = res
            .json()
            .await
            .map_err(|e| ApiError::Retryable(format!("body: {e}")))?;
        // Lenient shape: {"similar_artists":[{"artist_mbid":…}]} /
        // {"artists":[…]} / a bare array; entries are objects with an
        // MBID or plain MBID strings.
        let list = value
            .get("similar_artists")
            .or_else(|| value.get("artists"))
            .or_else(|| value.as_array().map(|_| &value))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(list
            .iter()
            .filter_map(|entry| {
                let raw = entry
                    .get("artist_mbid")
                    .or_else(|| entry.get("mbid"))
                    .or_else(|| entry.get("id"))
                    .and_then(|v| v.as_str())
                    .or_else(|| entry.as_str())?;
                uuid::Uuid::parse_str(raw).ok().map(|u| u.to_string())
            })
            .collect())
    }
    async fn fetch_lookup(
        &self,
        items: &[LookupItem],
    ) -> Result<HashMap<String, String>, ApiError> {
        let clipped: Vec<LookupItem> = items.iter().map(|i| i.clipped()).collect();
        let res = self
            .http
            .post(format!("{}/1/metadata/lookup/", self.api_base))
            .json(&clipped)
            .send()
            .await
            .map_err(|e| ApiError::Retryable(format!("transport: {e}")))?;
        Self::classify_lookup(res).await
    }
}

/// Lookup-response classification: the same Decision-12 failure matrix
/// as recordings (429 headers / bare 429 / 400 / 5xx / HTML), with the
/// lenient msid→MBID shape parse.
impl HttpMetaClient {
    async fn classify_lookup(
        res: reqwest::Response,
    ) -> Result<HashMap<String, String>, ApiError> {
        use reqwest::header::{CONTENT_TYPE, RETRY_AFTER};
        let status = res.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let header_secs = |name: &str| {
                res.headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
            };
            let reset_in = header_secs("x-ratelimit-reset-in");
            let retry_after = header_secs(RETRY_AFTER.as_str());
            if reset_in.is_some() || retry_after.is_some() {
                return Err(ApiError::RateLimited {
                    reset_in,
                    retry_after,
                });
            }
            return Err(ApiError::Retryable("429 (bare gateway)".to_string()));
        }
        if status == reqwest::StatusCode::BAD_REQUEST {
            return Err(ApiError::BadRequest);
        }
        if !status.is_success() {
            return Err(ApiError::Retryable(format!("HTTP {status}")));
        }
        let ctype = res
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if ctype.contains("text/html") {
            return Err(ApiError::HtmlVerification);
        }
        let text = res
            .text()
            .await
            .map_err(|e| ApiError::Retryable(format!("body read: {e}")))?;
        let value: serde_json::Value = serde_json::from_str(text.trim())
            .map_err(|_| ApiError::HtmlVerification)?;
        // Lenient shapes: {"<msid>": {"recording_mbid": …}} (or a bare
        // MBID string) and {"mapping": {…}} wrappers.
        let obj = match value.get("mapping").unwrap_or(&value) {
            serde_json::Value::Object(o) => o,
            _ => return Ok(HashMap::new()),
        };
        Ok(obj
            .iter()
            .filter_map(|(msid, v)| {
                let raw = v
                    .get("recording_mbid")
                    .or_else(|| v.get("mbid"))
                    .and_then(|x| x.as_str())
                    .or_else(|| v.as_str())?;
                uuid::Uuid::parse_str(raw)
                    .ok()
                    .map(|u| (msid.clone(), u.to_string()))
            })
            .collect())
    }
}
/// Lenient parse of one recording entry from the metadata API response.
fn parse_recording(v: &serde_json::Value) -> RecordingMeta {
    let artist_credits = v
        .get("artist_credit")
        .and_then(|x| x.as_str())
        .or_else(|| v.get("artist").and_then(|x| x.as_str()))
        .unwrap_or("")
        .to_string();
    let tags = parse_tag_list(v.get("tags"));
    let genres = parse_tag_list(v.get("genres"));
    let release_year = v
        .get("release_year")
        .and_then(|x| x.as_i64())
        .or_else(|| v.pointer("/release/year").and_then(|x| x.as_i64()));
    let isrcs = v
        .get("isrcs")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|i| i.as_str())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    let caa_id = v.get("caa_id").and_then(|x| x.as_i64());
    RecordingMeta {
        artist_credits,
        genres,
        tags,
        release_year,
        isrcs,
        caa_id,
    }
}

/// ListenBrainz tag shape: `[{"count": n, "tag": "name"}]` (MusicBrainz
/// genre entries may carry an `mbid`).
fn parse_tag_list(v: Option<&serde_json::Value>) -> Vec<GenreTag> {
    v.and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| {
                    let name = t
                        .get("tag")
                        .or_else(|| t.get("name"))
                        .and_then(|x| x.as_str())?
                        .to_string();
                    let count = t.get("count").and_then(|c| c.as_u64()).unwrap_or(0) as u32;
                    let mbid = t
                        .get("mbid")
                        .and_then(|m| m.as_str())
                        .and_then(|m| uuid::Uuid::parse_str(m).ok())
                        .map(|u| u.to_string());
                    Some(GenreTag { mbid, name, count })
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------- enqueue

/// Collect **only unknown or TTL-expired** recording MBIDs from the
/// catalog into the persisted `enrichment_queue` (Decision 12):
/// - MBIDs cached within `cache_ttl_days` are never re-requested;
/// - MBIDs negatively cached within their miss TTL are never re-requested;
/// - existing `pending` rows keep their backoff state; `failed`
///   quarantines are sticky; stale `done`/`miss` rows reset to `pending`.
///
/// Returns the number of rows newly queued or reset.
pub async fn enqueue_unknown_recording_mbids(
    pool: &SqlitePool,
    cfg: &EnrichmentConfig,
) -> usize {
    let now = now_ms();
    let cache_cutoff = now - (cfg.cache_ttl_days as i64).saturating_mul(86_400_000);
    let candidates: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT t.recording_mbid FROM logical_tracks t \
         WHERE t.recording_mbid IS NOT NULL AND t.merged_into_id IS NULL \
           AND NOT EXISTS (SELECT 1 FROM mb_recording_metadata m \
                           WHERE m.recording_mbid = t.recording_mbid \
                             AND m.refreshed_at >= ?) \
           AND NOT EXISTS (SELECT 1 FROM mb_misses x \
                           WHERE x.mbid = t.recording_mbid \
                             AND x.missed_at + x.ttl_secs * 1000 >= ?)",
    )
    .bind(cache_cutoff)
    .bind(now)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let mut enqueued = 0usize;
    for (mbid,) in candidates {
        // INSERT ... ON CONFLICT: reset stale terminal rows to pending,
        // but keep pending backoff state and failed quarantines.
        let res = sqlx::query(
            "INSERT INTO enrichment_queue (mbid, kind, state, created_at) \
             VALUES (?, 'recording', 'pending', ?) \
             ON CONFLICT(mbid, kind) DO UPDATE SET state = 'pending', attempts = 0, next_try_at = NULL \
             WHERE enrichment_queue.state IN ('done', 'miss')",
        )
        .bind(&mbid)
        .bind(now)
        .execute(pool)
        .await;
        if let Ok(r) = res {
            if r.rows_affected() > 0 {
                enqueued += 1;
            }
        }
    }
    enqueued
}

/// Queue msid-only listen lookups (task 8.4): the JSON `LookupItem` is
/// the `mbid` column payload for `kind = 'lookup'` rows. Existing rows
/// (any state) are left alone.
pub async fn enqueue_lookups(pool: &SqlitePool, items: &[LookupItem]) -> usize {
    let mut enqueued = 0usize;
    for item in items {
        let payload = serde_json::to_string(item).unwrap_or_default();
        let res = sqlx::query(
            "INSERT INTO enrichment_queue (mbid, kind, state, created_at) \
             VALUES (?, 'lookup', 'pending', ?) ON CONFLICT(mbid, kind) DO NOTHING",
        )
        .bind(payload)
        .bind(now_ms())
        .execute(pool)
        .await;
        if let Ok(r) = res {
            if r.rows_affected() > 0 {
                enqueued += 1;
            }
        }
    }
    enqueued
}

/// Queue missing similar-artist hints (Decision 12 optional supplement):
/// every catalog artist MBID without a cached hint. No-op when
/// `similar_artists` is disabled. Existing queue rows (any state) are
/// left alone — pending keeps its backoff, quarantines stay sticky.
pub async fn enqueue_missing_similar(pool: &SqlitePool, cfg: &EnrichmentConfig) -> usize {
    if !cfg.similar_artists {
        return 0;
    }
    let candidates: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT t.artist_mbid FROM logical_tracks t \
         WHERE t.artist_mbid IS NOT NULL AND t.merged_into_id IS NULL \
           AND NOT EXISTS (SELECT 1 FROM mb_similar_artists s \
                           WHERE s.artist_mbid = t.artist_mbid)",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut enqueued = 0usize;
    for (mbid,) in candidates {
        let res = sqlx::query(
            "INSERT INTO enrichment_queue (mbid, kind, state, created_at) \
             VALUES (?, 'artist', 'pending', ?) ON CONFLICT(mbid, kind) DO NOTHING",
        )
        .bind(&mbid)
        .bind(now_ms())
        .execute(pool)
        .await;
        if let Ok(r) = res {
            if r.rows_affected() > 0 {
                enqueued += 1;
            }
        }
    }
    enqueued
}

// ----------------------------------------------------------------- worker

#[derive(Debug, Default)]
pub struct Stats {
    pub batches: usize,
    pub stored: usize,
    pub missed: usize,
    pub quarantined: usize,
    pub deferred: usize,
    /// Similar-artist hints cached.
    pub hints: usize,
    /// msid-only lookup items processed (task 8.4).
    pub lookups: usize,
}

impl Stats {
    pub fn total(&self) -> usize {
        self.batches
            + self.stored
            + self.missed
            + self.quarantined
            + self.deferred
            + self.hints
            + self.lookups
    }
}

#[derive(sqlx::FromRow)]
struct QueueRow {
    id: i64,
    mbid: String,
    attempts: i64,
}

/// The enrichment worker: one global instance drains the persisted
/// queue under the shared interval budget.
pub struct Worker<C: MetadataClient> {
    pool: SqlitePool,
    cfg: EnrichmentConfig,
    client: C,
    wake: Arc<Notify>,
    /// Shared request budget: the instant of the last API call start.
    last_call: Mutex<Option<Instant>>,
}

impl<C: MetadataClient + Send + Sync + 'static> Worker<C> {
    pub fn new(pool: SqlitePool, cfg: EnrichmentConfig, client: C) -> Self {
        let wake = Arc::new(Notify::new());
        register_wake(Arc::clone(&wake));
        Self {
            pool,
            cfg,
            client,
            wake,
            last_call: Mutex::new(None),
        }
    }

    /// Spawn the background loop (wakes on triggers; optional daily
    /// sweep re-enqueues expired MBIDs).
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move { self.run().await })
    }

    async fn run(self) {
        let mut sweep = self
            .cfg
            .daily_sweep
            .then(|| tokio::time::interval(Duration::from_secs(86_400)));
        if let Some(s) = sweep.as_mut() {
            s.reset();
            // The first tick fires immediately; the startup index trigger
            // already covers boot, so skip it.
            s.tick().await;
        }
        loop {
            match sweep.as_mut() {
                Some(s) => {
                    tokio::select! {
                        _ = self.wake.notified() => {}
                        _ = s.tick() => {
                            let n = enqueue_unknown_recording_mbids(&self.pool, &self.cfg).await;
                            if n > 0 {
                                tracing::info!(enqueued = n, "daily enrichment sweep");
                            }
                        }
                    }
                }
                None => {
                    self.wake.notified().await;
                }
            }
            let stats = self.drain().await;
            if stats.total() > 0 {
                tracing::info!(
                    batches = stats.batches,
                    stored = stats.stored,
                    missed = stats.missed,
                    deferred = stats.deferred,
                    "enrichment pass complete"
                );
            }
        }
    }

    /// Drain until no due rows remain (the `locast enrich` CLI and tests
    /// use this directly).
    pub async fn run_once(&self) -> Stats {
        self.drain().await
    }

    /// msid-only resolution (task 8.4): one batched
    /// `POST /1/metadata/lookup/` under the shared interval budget.
    /// Used by the import flow (9.x) in-process; the import job handles
    /// retries — unresolved msids are absent from the map and stay
    /// taste-only signals.
    pub async fn resolve_lookup(
        &self,
        items: &[LookupItem],
    ) -> Result<HashMap<String, String>, ApiError> {
        if items.is_empty() {
            return Ok(HashMap::new());
        }
        // Per-item char cap respected client-side before anything is
        // sent (longer values are clipped, not rejected). Clipping here
        // — not just in the HTTP client — makes the cap a property of
        // the resolution path for every client implementation.
        let clipped: Vec<LookupItem> = items.iter().map(|i| i.clipped()).collect();
        self.wait_budget().await;
        self.client.fetch_lookup(&clipped).await
    }

    /// Shared interval budget: every API call waits until
    /// `min_request_interval_ms` has elapsed since the previous call
    /// start, then stamps the budget instant.
    async fn wait_budget(&self) {
        let min = Duration::from_millis(self.cfg.min_request_interval_ms.max(1));
        let mut last = self.last_call.lock().await;
        if let Some(t) = last.as_ref() {
            let elapsed = t.elapsed();
            if elapsed < min {
                tokio::time::sleep(min - elapsed).await;
            }
        }
        *last = Some(Instant::now());
    }

    async fn drain(&self) -> Stats {
        let mut stats = Stats::default();
        // Convergence: phase 3 (msid lookups) can create new recording
        // rows after phase 1 already ran; keep making passes until a
        // full pass did no work. Terminates: every row ends done,
        // failed, or deferred to a future time (never re-due in-run).
        loop {
            let start = stats.total();
        loop {
            let now = now_ms();
            let batch: Vec<QueueRow> = sqlx::query_as::<_, QueueRow>(
                "SELECT id, mbid, attempts FROM enrichment_queue \
                 WHERE kind = 'recording' AND state = 'pending' \
                   AND (next_try_at IS NULL OR next_try_at <= ?) \
                 ORDER BY id LIMIT ?",
            )
            .bind(now)
            .bind(self.cfg.batch_size as i64)
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default();
            if batch.is_empty() {
                break;
            }
            stats.batches += 1;

            // Client-side UUID pre-validation: one invalid UUID 400s the
            // whole batch, so garbage is quarantined without any call.
            let mut valid: Vec<QueueRow> = Vec::new();
            for row in batch {
                if uuid::Uuid::parse_str(&row.mbid).is_ok() {
                    valid.push(row);
                } else {
                    tracing::warn!(mbid = %row.mbid, "quarantining invalid UUID (no API call)");
                    let _ = sqlx::query("UPDATE enrichment_queue SET state = 'failed' WHERE id = ?")
                        .bind(row.id)
                        .execute(&self.pool)
                        .await;
                    stats.quarantined += 1;
                }
            }
            if valid.is_empty() {
                continue;
            }
            let mbids: Vec<String> = valid.iter().map(|r| r.mbid.clone()).collect();

            self.wait_budget().await;
            match self.client.fetch_recordings(&mbids).await {
                Ok(found) => {
                    for row in &valid {
                        match found.get(&row.mbid) {
                            Some(meta) => {
                                if store_meta(&self.pool, &row.mbid, meta, now).await.is_ok() {
                                    let _ = sqlx::query(
                                        "UPDATE enrichment_queue SET state = 'done', attempts = 0, next_try_at = NULL WHERE id = ?",
                                    )
                                    .bind(row.id)
                                    .execute(&self.pool)
                                    .await;
                                    stats.stored += 1;
                                }
                            }
                            // Well-formed 200 absence: a Decision-12 miss.
                            None => {
                                negative_cache(&self.pool, &row.mbid, &self.cfg, now).await;
                                let _ = sqlx::query(
                                    "UPDATE enrichment_queue SET state = 'miss', attempts = 0, next_try_at = NULL WHERE id = ?",
                                )
                                .bind(row.id)
                                .execute(&self.pool)
                                .await;
                                stats.missed += 1;
                            }
                        }
                    }
                }
                Err(err) => {
                    if err == ApiError::BadRequest {
                        // Quarantine the batch: no retry storm.
                        for row in &valid {
                            let _ = sqlx::query(
                                "UPDATE enrichment_queue SET state = 'failed' WHERE id = ?",
                            )
                            .bind(row.id)
                            .execute(&self.pool)
                            .await;
                            stats.quarantined += 1;
                        }
                        continue;
                    }
                    // Retryable class: hybrid backoff, never negative-cached.
                    for row in &valid {
                        let attempts = (row.attempts as usize) + 1;
                        let backoff = backoff_for(&err, attempts);
                        let next = now_ms() + (backoff.as_millis() as i64);
                        let _ = sqlx::query(
                            "UPDATE enrichment_queue SET attempts = ?, next_try_at = ? WHERE id = ?",
                        )
                        .bind(attempts as i64)
                        .bind(next)
                        .bind(row.id)
                        .execute(&self.pool)
                        .await;
                        stats.deferred += 1;
                    }
                    tracing::warn!(error = ?err, "enrichment batch deferred");
                }
            }
        }

        // Phase 2: similar-artist hints (optional supplement) — one call
        // per artist under the same shared interval budget.
        loop {
            let now = now_ms();
            let batch: Vec<QueueRow> = sqlx::query_as::<_, QueueRow>(
                "SELECT id, mbid, attempts FROM enrichment_queue \
                 WHERE kind = 'artist' AND state = 'pending' \
                   AND (next_try_at IS NULL OR next_try_at <= ?) \
                 ORDER BY id LIMIT ?",
            )
            .bind(now)
            .bind(self.cfg.batch_size as i64)
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default();
            if batch.is_empty() {
                break;
            }
            for row in batch {
                if uuid::Uuid::parse_str(&row.mbid).is_err() {
                    let _ = sqlx::query("UPDATE enrichment_queue SET state = 'failed' WHERE id = ?")
                        .bind(row.id)
                        .execute(&self.pool)
                        .await;
                    stats.quarantined += 1;
                    continue;
                }
                self.wait_budget().await;
                match self.client.fetch_similar(&row.mbid).await {
                    Ok(list) => {
                        let similar =
                            serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
                        let _ = sqlx::query(
                            "INSERT INTO mb_similar_artists (artist_mbid, similar, refreshed_at) \
                             VALUES (?, ?, ?) \
                             ON CONFLICT(artist_mbid) DO UPDATE SET \
                               similar = excluded.similar, refreshed_at = excluded.refreshed_at",
                        )
                        .bind(&row.mbid)
                        .bind(similar)
                        .bind(now_ms())
                        .execute(&self.pool)
                        .await;
                        let _ = sqlx::query(
                            "UPDATE enrichment_queue SET state = 'done', attempts = 0, next_try_at = NULL WHERE id = ?",
                        )
                        .bind(row.id)
                        .execute(&self.pool)
                        .await;
                        stats.hints += 1;
                    }
                    Err(ApiError::BadRequest) => {
                        let _ = sqlx::query("UPDATE enrichment_queue SET state = 'failed' WHERE id = ?")
                            .bind(row.id)
                            .execute(&self.pool)
                            .await;
                        stats.quarantined += 1;
                    }
                    Err(err) => {
                        let attempts = (row.attempts as usize) + 1;
                        let backoff = backoff_for(&err, attempts);
                        let next = now_ms() + (backoff.as_millis() as i64);
                        let _ = sqlx::query(
                            "UPDATE enrichment_queue SET attempts = ?, next_try_at = ? WHERE id = ?",
                        )
                        .bind(attempts as i64)
                        .bind(next)
                        .bind(row.id)
                        .execute(&self.pool)
                        .await;
                        stats.deferred += 1;
                    }
                }
            }
        }

        // Phase 3: msid-only lookups (task 8.4). Queue rows carry the
        // JSON `LookupItem` in the `mbid` column; each due batch is one
        // POST under the same budget. Resolved MBIDs feed the normal
        // match/enrich flow (re-queued as recording rows); unresolved
        // msids are simply done (the import flow keeps them taste-only).
        loop {
            let now = now_ms();
            let batch: Vec<QueueRow> = sqlx::query_as::<_, QueueRow>(
                "SELECT id, mbid, attempts FROM enrichment_queue \
                 WHERE kind = 'lookup' AND state = 'pending' \
                   AND (next_try_at IS NULL OR next_try_at <= ?) \
                 ORDER BY id LIMIT ?",
            )
            .bind(now)
            .bind(self.cfg.batch_size as i64)
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default();
            if batch.is_empty() {
                break;
            }
            let mut items: Vec<(i64, LookupItem, i64)> = Vec::new();
            for row in batch {
                match serde_json::from_str::<LookupItem>(&row.mbid) {
                    Ok(item) => items.push((row.id, item, row.attempts)),
                    Err(_) => {
                        let _ = sqlx::query(
                            "UPDATE enrichment_queue SET state = 'failed' WHERE id = ?",
                        )
                        .bind(row.id)
                        .execute(&self.pool)
                        .await;
                        stats.quarantined += 1;
                    }
                }
            }
            if items.is_empty() {
                break;
            }
            let payload: Vec<LookupItem> = items.iter().map(|(_, i, _)| i.clone()).collect();
            match self.resolve_lookup(&payload).await {
                Ok(map) => {
                    for (id, item, _) in &items {
                        match map.get(&item.msid) {
                            Some(mbid) => {
                                // Persist the msid → MBID mapping so
                                // later imports match without a new
                                // lookup (task 9.2).
                                let _ = sqlx::query(
                                    "INSERT INTO msid_mappings \
                                       (recording_msid, recording_mbid, resolved_at) \
                                     VALUES (?, ?, ?) \
                                     ON CONFLICT(recording_msid) DO UPDATE SET \
                                       recording_mbid = excluded.recording_mbid, \
                                       resolved_at = excluded.resolved_at",
                                )
                                .bind(&item.msid)
                                .bind(mbid)
                                .bind(now_ms())
                                .execute(&self.pool)
                                .await;
                                // Normal enrich flow: the resolved
                                // recording MBID queues for metadata.
                                let _ = sqlx::query(
                                    "INSERT INTO enrichment_queue (mbid, kind, state, created_at) \
                                     VALUES (?, 'recording', 'pending', ?) \
                                     ON CONFLICT(mbid, kind) DO NOTHING",
                                )
                                .bind(mbid)
                                .bind(now_ms())
                                .execute(&self.pool)
                                .await;
                            }
                            // Unresolved: taste-only signal on the import
                            // side; nothing to resolve here.
                            None => {}
                        }
                        let _ = sqlx::query(
                            "UPDATE enrichment_queue SET state = 'done', attempts = 0, next_try_at = NULL WHERE id = ?",
                        )
                        .bind(id)
                        .execute(&self.pool)
                        .await;
                    }
                    stats.lookups += items.len();
                }
                Err(err) => {
                    if err == ApiError::BadRequest {
                        for (id, _, _) in &items {
                            let _ = sqlx::query(
                                "UPDATE enrichment_queue SET state = 'failed' WHERE id = ?",
                            )
                            .bind(id)
                            .execute(&self.pool)
                            .await;
                            stats.quarantined += 1;
                        }
                        continue;
                    }
                    for (id, _, attempts) in &items {
                        let backoff = backoff_for(&err, (*attempts as usize) + 1);
                        let next = now_ms() + (backoff.as_millis() as i64);
                        let _ = sqlx::query(
                            "UPDATE enrichment_queue SET attempts = attempts + 1, next_try_at = ? WHERE id = ?",
                        )
                        .bind(next)
                        .bind(id)
                        .execute(&self.pool)
                        .await;
                        stats.deferred += 1;
                    }
                    tracing::warn!(error = ?err, "lookup batch deferred");
                }
            }
        }
            if stats.total() == start {
                break;
            }
        }
        stats
    }
}

// ------------------------------------------------------------- global hook

static WAKE: OnceLock<Arc<Notify>> = OnceLock::new();

fn register_wake(wake: Arc<Notify>) {
    let _ = WAKE.set(wake);
}

/// Wake the running worker (no-op when none is registered, e.g. CLI).
pub fn signal() {
    if let Some(w) = WAKE.get() {
        w.notify_one();
    }
}

/// Post-index/post-import trigger: enqueue unknown/expired MBIDs (and
/// missing similar-artist hints when enabled) and wake the worker.
/// Returns the enqueue count.
pub async fn trigger_after_index(pool: &SqlitePool, cfg: &EnrichmentConfig) -> usize {
    let enqueued =
        enqueue_unknown_recording_mbids(pool, cfg).await + enqueue_missing_similar(pool, cfg).await;
    if enqueued > 0 {
        signal();
    }
    enqueued
}

// ------------------------------------------------------------- SQL writes

/// Upsert one canonical recording metadata record (Decision 12 store:
/// genres/tags with counts, artist credits, release year, ISRCs, CAA id,
/// provenance, refresh timestamp).
async fn store_meta(
    pool: &SqlitePool,
    mbid: &str,
    meta: &RecordingMeta,
    now: i64,
) -> Result<(), sqlx::Error> {
    let genres = serde_json::to_string(&meta.genres).unwrap_or_else(|_| "[]".into());
    let tags = serde_json::to_string(&meta.tags).unwrap_or_else(|_| "[]".into());
    let isrcs = serde_json::to_string(&meta.isrcs).unwrap_or_else(|_| "[]".into());
    sqlx::query(
        "INSERT INTO mb_recording_metadata \
           (recording_mbid, artist_credits, genres, tags, release_year, isrcs, caa_id, provenance, refreshed_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'listenbrainz', ?) \
         ON CONFLICT(recording_mbid) DO UPDATE SET \
           artist_credits = excluded.artist_credits, \
           genres = excluded.genres, \
           tags = excluded.tags, \
           release_year = COALESCE(excluded.release_year, mb_recording_metadata.release_year), \
           isrcs = excluded.isrcs, \
           caa_id = COALESCE(excluded.caa_id, mb_recording_metadata.caa_id), \
           provenance = excluded.provenance, \
           refreshed_at = excluded.refreshed_at",
    )
    .bind(mbid)
    .bind(&meta.artist_credits)
    .bind(genres)
    .bind(tags)
    .bind(meta.release_year)
    .bind(isrcs)
    .bind(meta.caa_id)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Negative cache (Decision 12): only well-formed 200 absences land
/// here, with the configured miss TTL.
async fn negative_cache(
    pool: &SqlitePool,
    mbid: &str,
    cfg: &EnrichmentConfig,
    now: i64,
) {
    let ttl_secs = (cfg.miss_ttl_days as i64).saturating_mul(86_400);
    let _ = sqlx::query(
        "INSERT INTO mb_misses (mbid, kind, missed_at, ttl_secs) VALUES (?, 'recording', ?, ?) \
         ON CONFLICT(mbid) DO UPDATE SET kind = 'recording', missed_at = excluded.missed_at, ttl_secs = excluded.ttl_secs",
    )
    .bind(mbid)
    .bind(now)
    .bind(ttl_secs)
    .execute(pool)
    .await;
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("locast-enrich-{}-{}", tag, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cfg(batch_size: usize, interval_ms: u64) -> EnrichmentConfig {
        EnrichmentConfig {
            batch_size,
            min_request_interval_ms: interval_ms,
            ..Default::default()
        }
    }

    /// Scripted mock client: records every call (MBIDs + start instants).
    /// Cloneable (Arc) so tests can assert on calls after the worker
    /// takes ownership.
    #[derive(Clone)]
    struct MockClient {
        inner: Arc<MockInner>,
    }

    struct MockInner {
        script: std::sync::Mutex<std::collections::VecDeque<Result<HashMap<String, RecordingMeta>, ApiError>>>,
        calls: std::sync::Mutex<Vec<Vec<String>>>,
        call_times: std::sync::Mutex<Vec<Instant>>,
        similar_script: std::sync::Mutex<std::collections::VecDeque<Result<Vec<String>, ApiError>>>,
        similar_calls: std::sync::Mutex<Vec<String>>,
        lookup_script: std::sync::Mutex<std::collections::VecDeque<Result<HashMap<String, String>, ApiError>>>,
        lookup_calls: std::sync::Mutex<Vec<Vec<LookupItem>>>,
        lookup_times: std::sync::Mutex<Vec<Instant>>,
    }

    impl MockClient {
        fn new(script: Vec<Result<HashMap<String, RecordingMeta>, ApiError>>) -> Self {
            Self {
                inner: Arc::new(MockInner {
                    script: std::sync::Mutex::new(script.into()),
                    calls: std::sync::Mutex::new(Vec::new()),
                    call_times: std::sync::Mutex::new(Vec::new()),
                    similar_script: std::sync::Mutex::new(std::collections::VecDeque::new()),
                    similar_calls: std::sync::Mutex::new(Vec::new()),
                    lookup_script: std::sync::Mutex::new(std::collections::VecDeque::new()),
                    lookup_calls: std::sync::Mutex::new(Vec::new()),
                    lookup_times: std::sync::Mutex::new(Vec::new()),
                }),
            }
        }

        fn with_similar(
            script: Vec<Result<HashMap<String, RecordingMeta>, ApiError>>,
            similar: Vec<Result<Vec<String>, ApiError>>,
        ) -> Self {
            let m = Self::new(script);
            *m.inner.similar_script.lock().unwrap() = similar.into();
            m
        }

        fn with_lookups(
            script: Vec<Result<HashMap<String, RecordingMeta>, ApiError>>,
            lookups: Vec<Result<HashMap<String, String>, ApiError>>,
        ) -> Self {
            let m = Self::new(script);
            *m.inner.lookup_script.lock().unwrap() = lookups.into();
            m
        }
    }

    impl MetadataClient for MockClient {
        async fn fetch_recordings(
            &self,
            mbids: &[String],
        ) -> Result<HashMap<String, RecordingMeta>, ApiError> {
            self.inner.calls.lock().unwrap().push(mbids.to_vec());
            self.inner.call_times.lock().unwrap().push(Instant::now());
            self.inner
                .script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(HashMap::new()))
        }

        async fn fetch_similar(
            &self,
            artist_mbid: &str,
        ) -> Result<Vec<String>, ApiError> {
            self.inner
                .similar_calls
                .lock()
                .unwrap()
                .push(artist_mbid.to_string());
            self.inner
                .similar_script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(vec![]))
        }

        async fn fetch_lookup(
            &self,
            items: &[LookupItem],
        ) -> Result<HashMap<String, String>, ApiError> {
            self.inner.lookup_calls.lock().unwrap().push(items.to_vec());
            self.inner.lookup_times.lock().unwrap().push(Instant::now());
            self.inner
                .lookup_script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(HashMap::new()))
        }
    }

    async fn seed_tracks<'a, S: AsRef<str> + 'a>(pool: &SqlitePool, mbids: &'a [S]) {
        for mbid in mbids {
            sqlx::query(
                "INSERT INTO logical_tracks (id, artist, album, title, recording_mbid, created_at, updated_at) \
                 VALUES (?, 'A', 'B', 'C', ?, 0, 0)",
            )
            .bind(format!("track-{}", mbid.as_ref()))
            .bind(mbid.as_ref())
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn queued(pool: &SqlitePool) -> Vec<(String, String, i64, Option<i64>)> {
        sqlx::query_as(
            "SELECT mbid, state, attempts, next_try_at FROM enrichment_queue ORDER BY mbid",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    // ------------------------------------------- unknown-only selection

    #[tokio::test]
    async fn enqueue_selects_only_unknown_or_expired() {
        let dir = tempdir("sel");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap()).await.unwrap();
        let fresh = uuid::Uuid::new_v4().to_string(); // cached within TTL
        let stale = uuid::Uuid::new_v4().to_string(); // cache TTL-expired
        let fresh_miss = uuid::Uuid::new_v4().to_string(); // miss within TTL
        let stale_miss = uuid::Uuid::new_v4().to_string(); // miss TTL-expired
        let unknown = uuid::Uuid::new_v4().to_string();
        seed_tracks(
            &pool,
            &[&fresh, &stale, &fresh_miss, &stale_miss, &unknown],
        )
        .await;
        let now = now_ms();
        let old = now - 100 * 86_400_000;
        sqlx::query(
            "INSERT INTO mb_recording_metadata (recording_mbid, artist_credits, genres, tags, provenance, refreshed_at) \
             VALUES (?, '', '[]', '[]', 'listenbrainz', ?)",
        )
        .bind(&fresh)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO mb_recording_metadata (recording_mbid, artist_credits, genres, tags, provenance, refreshed_at) \
             VALUES (?, '', '[]', '[]', 'listenbrainz', ?)",
        )
        .bind(&stale)
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO mb_misses (mbid, kind, missed_at, ttl_secs) VALUES (?, 'recording', ?, 2592000)",
        )
        .bind(&fresh_miss)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO mb_misses (mbid, kind, missed_at, ttl_secs) VALUES (?, 'recording', ?, 2592000)",
        )
        .bind(&stale_miss)
        .bind(now - 40 * 86_400_000)
        .execute(&pool)
        .await
        .unwrap();

        let cfg = cfg(200, 0);
        let n = enqueue_unknown_recording_mbids(&pool, &cfg).await;
        assert_eq!(n, 3, "only stale/expired/unknown MBIDs queue");
        let rows = queued(&pool).await;
        let pending: Vec<&str> = rows
            .iter()
            .filter(|(_, s, _, _)| s == "pending")
            .map(|(m, _, _, _)| m.as_str())
            .collect();
        assert_eq!(pending.len(), 3);
        for want in [&stale, &stale_miss, &unknown] {
            assert!(pending.contains(&want.as_str()), "{want} missing");
        }
        // Idempotent re-run: nothing new (pending rows keep state).
        assert_eq!(enqueue_unknown_recording_mbids(&pool, &cfg).await, 0);
        assert_eq!(queued(&pool).await.len(), 3);

        // A done row with fresh cache is never re-requested: refreshing
        // the stale cache makes the track a non-candidate again, and the
        // done row is not reset.
        sqlx::query("UPDATE enrichment_queue SET state = 'done' WHERE mbid = ?")
            .bind(&stale)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE mb_recording_metadata SET refreshed_at = ? WHERE recording_mbid = ?")
            .bind(now)
            .bind(&stale)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            enqueue_unknown_recording_mbids(&pool, &cfg).await,
            0,
            "fresh cache stops re-enqueue"
        );
        let stale_row = queued(&pool)
            .await
            .into_iter()
            .find(|(m, ..)| *m == stale)
            .unwrap();
        assert_eq!(stale_row.1, "done", "fresh-cache done row stays done");

        std::fs::remove_dir_all(&dir).ok();
    }

    // ------------------------------------- batching + interval + misses

    #[tokio::test]
    async fn batches_of_200_under_mandatory_interval() {
        let dir = tempdir("batch");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap()).await.unwrap();
        let mbids: Vec<String> = (0..250).map(|_| uuid::Uuid::new_v4().to_string()).collect();
        seed_tracks(&pool, &mbids).await;
        enqueue_unknown_recording_mbids(&pool, &cfg(200, 1_000)).await;

        let client = MockClient::new(vec![Ok(HashMap::new()), Ok(HashMap::new())]);
        let worker = Worker::new(pool.clone(), cfg(200, 1_000), client.clone());
        let stats = worker.run_once().await;
        assert_eq!(stats.batches, 2, "250 MBIDs → 200 + 50");
        assert_eq!(stats.missed, 250, "well-formed 200 absences are misses");
        let calls = client.inner.calls.lock().unwrap();
        assert_eq!(calls[0].len(), 200);
        assert_eq!(calls[1].len(), 50);
        drop(calls);
        let times = client.inner.call_times.lock().unwrap();
        let gap = times[1].duration_since(times[0]);
        assert!(
            gap >= Duration::from_millis(990),
            "mandatory >= 1s interval enforced (gap {gap:?})"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    // ---------------------------------------------------------- backoff

    #[tokio::test]
    async fn backoff_hybrid_and_quarantine() {
        let dir = tempdir("backoff");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap()).await.unwrap();

        // Rate-limit hint wins, capped at 1h.
        let m1 = uuid::Uuid::new_v4().to_string();
        seed_tracks(&pool, &[&m1]).await;
        enqueue_unknown_recording_mbids(&pool, &cfg(10, 0)).await;
        let client = MockClient::new(vec![Err(ApiError::RateLimited {
            reset_in: Some(7_200),
            retry_after: None,
        })]);
        let worker = Worker::new(pool.clone(), cfg(10, 0), client.clone());
        worker.run_once().await;
        let rows = queued(&pool).await;
        assert_eq!(rows[0].1, "pending", "429 never negative-caches");
        assert_eq!(rows[0].2, 1);
        let delay = rows[0].3.unwrap() - now_ms();
        assert!(
            (3_590_000..=3_610_000).contains(&delay),
            "hint capped at 1h: {delay}ms"
        );

        // Bare failure: exponential from 1s doubling.
        let m2 = uuid::Uuid::new_v4().to_string();
        seed_tracks(&pool, &[&m2]).await;
        sqlx::query(
            "INSERT INTO enrichment_queue (mbid, kind, state, attempts, created_at) \
             VALUES (?, 'recording', 'pending', 3, 0)",
        )
        .bind(&m2)
        .execute(&pool)
        .await
        .unwrap();
        let client = MockClient::new(vec![Err(ApiError::Retryable("boom".into()))]);
        let worker = Worker::new(pool.clone(), cfg(10, 0), client.clone());
        worker.run_once().await;
        let row = queued(&pool)
            .await
            .into_iter()
            .find(|(m, ..)| *m == m2)
            .unwrap();
        assert_eq!(row.2, 4, "attempts incremented");
        let delay = row.3.unwrap() - now_ms();
        assert!(
            (7_900..=8_100).contains(&delay),
            "1s doubling from attempt 4: {delay}ms"
        );

        // 400 quarantines: no retry storm on re-runs.
        let m3 = uuid::Uuid::new_v4().to_string();
        seed_tracks(&pool, &[&m3]).await;
        enqueue_unknown_recording_mbids(&pool, &cfg(10, 0)).await;
        let client = MockClient::new(vec![Err(ApiError::BadRequest)]);
        let worker = Worker::new(pool.clone(), cfg(10, 0), client.clone());
        let stats = worker.run_once().await;
        assert_eq!(stats.quarantined, 1);
        let m3_row = queued(&pool)
            .await
            .into_iter()
            .find(|(m, ..)| *m == m3)
            .unwrap();
        assert_eq!(m3_row.1, "failed");
        let calls_after = client.inner.calls.lock().unwrap().len();
        worker.run_once().await;
        assert_eq!(
            client.inner.calls.lock().unwrap().len(),
            calls_after,
            "quarantine is sticky — no retry storm"
        );

        // Invalid UUIDs are quarantined client-side without any call.
        sqlx::query(
            "INSERT INTO enrichment_queue (mbid, kind, state, created_at) \
             VALUES ('garbage-not-a-uuid', 'recording', 'pending', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let client = MockClient::new(vec![]);
        let worker = Worker::new(pool.clone(), cfg(10, 0), client.clone());
        let stats = worker.run_once().await;
        assert_eq!(stats.quarantined, 1);
        assert!(client.inner.calls.lock().unwrap().is_empty(), "no API call for garbage");

        std::fs::remove_dir_all(&dir).ok();
    }

    // --------------------------------------- storage, misses, idempotency

    #[tokio::test]
    async fn stores_canonical_metadata_and_negative_caches_misses() {
        let dir = tempdir("store");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap()).await.unwrap();
        let found = uuid::Uuid::new_v4().to_string();
        let absent = uuid::Uuid::new_v4().to_string();
        seed_tracks(&pool, &[&found, &absent]).await;
        enqueue_unknown_recording_mbids(&pool, &cfg(10, 0)).await;

        let mut map = HashMap::new();
        map.insert(
            found.clone(),
            RecordingMeta {
                artist_credits: "Some Artist".into(),
                genres: vec![GenreTag { mbid: None, name: "rock".into(), count: 7 }],
                tags: vec![GenreTag { mbid: None, name: "alternative".into(), count: 3 }],
                release_year: Some(1991),
                isrcs: vec!["USBM39100928".into()],
                caa_id: Some(829_521_842),
            },
        );
        let client = MockClient::new(vec![Ok(map)]);
        let worker = Worker::new(pool.clone(), cfg(10, 0), client.clone());
        let stats = worker.run_once().await;
        assert_eq!((stats.stored, stats.missed), (1, 1));

        // Canonical store: provenance + refresh timestamp + parsed fields.
        let row: (String, String, String, Option<i64>, String, Option<i64>, String, i64) =
            sqlx::query_as(
                "SELECT artist_credits, genres, tags, release_year, isrcs, caa_id, provenance, refreshed_at \
                 FROM mb_recording_metadata WHERE recording_mbid = ?",
            )
            .bind(&found)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.0, "Some Artist");
        assert!(row.1.contains("\"rock\"") && row.1.contains("7"), "genres JSON: {}", row.1);
        assert!(row.2.contains("alternative"));
        assert_eq!(row.3, Some(1991));
        assert!(row.4.contains("USBM39100928"));
        assert_eq!(row.5, Some(829_521_842));
        assert_eq!(row.6, "listenbrainz");
        assert!(row.7 > 0);

        // The absent MBID is negatively cached with the miss TTL.
        let miss: (i64, i64) = sqlx::query_as(
            "SELECT missed_at, ttl_secs FROM mb_misses WHERE mbid = ?",
        )
        .bind(&absent)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(miss.1, 30 * 86_400);

        // Idempotent re-run: done + miss rows are not due → no calls.
        let calls_after = client.inner.calls.lock().unwrap().len();
        worker.run_once().await;
        assert_eq!(client.inner.calls.lock().unwrap().len(), calls_after);
        // And enqueue never re-selects them.
        assert_eq!(enqueue_unknown_recording_mbids(&pool, &cfg(10, 0)).await, 0);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn html_verification_200_is_retryable_not_a_miss() {
        let dir = tempdir("html");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap()).await.unwrap();
        let mbid = uuid::Uuid::new_v4().to_string();
        seed_tracks(&pool, &[&mbid]).await;
        enqueue_unknown_recording_mbids(&pool, &cfg(10, 0)).await;

        let client = MockClient::new(vec![Err(ApiError::HtmlVerification)]);
        let worker = Worker::new(pool.clone(), cfg(10, 0), client.clone());
        let stats = worker.run_once().await;
        assert_eq!(stats.deferred, 1);
        assert_eq!(stats.missed, 0);
        let row = queued(&pool).await.into_iter().next().unwrap();
        assert_eq!(row.1, "pending", "retryable failure stays pending");
        let misses: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM mb_misses")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(misses.0, 0, "never negative-cache a verification page");

        std::fs::remove_dir_all(&dir).ok();
    }

    // ------------------------------------ similar-artist hint pipeline

    #[tokio::test]
    async fn similar_artist_hints_are_cached_and_sticky() {
        let dir = tempdir("similar");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap()).await.unwrap();
        let artist = uuid::Uuid::new_v4().to_string();
        let other = uuid::Uuid::new_v4().to_string();
        let sim = uuid::Uuid::new_v4().to_string();
        for mbid in [&artist, &other] {
            sqlx::query(
                "INSERT INTO logical_tracks (id, artist, album, title, artist_mbid, created_at, updated_at) \
                 VALUES (?, 'A', 'B', 'C', ?, 0, 0)",
            )
            .bind(format!("track-{mbid}"))
            .bind(mbid)
            .execute(&pool)
            .await
            .unwrap();
        }

        // Optional feature: off by default → enqueue is a no-op.
        assert_eq!(enqueue_missing_similar(&pool, &cfg(10, 0)).await, 0);

        // Enabled: both artists queue once; a re-run is idempotent.
        let mut cfg_on = cfg(10, 0);
        cfg_on.similar_artists = true;
        assert_eq!(enqueue_missing_similar(&pool, &cfg_on).await, 2);
        assert_eq!(enqueue_missing_similar(&pool, &cfg_on).await, 0);

        let client = MockClient::with_similar(
            vec![],
            vec![Ok(vec![sim.clone()]), Ok(vec![])],
        );
        let worker = Worker::new(pool.clone(), cfg_on.clone(), client.clone());
        let stats = worker.run_once().await;
        assert_eq!(stats.hints, 2);
        assert_eq!(client.inner.similar_calls.lock().unwrap().len(), 2);

        // Cached in mb_similar_artists (JSON list).
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT artist_mbid, similar FROM mb_similar_artists ORDER BY artist_mbid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        let with_sim = rows.iter().find(|(m, _)| *m == artist).unwrap();
        assert!(with_sim.1.contains(&sim), "{}", with_sim.1);

        // Cached → re-runs never re-fetch (sticky).
        worker.run_once().await;
        assert_eq!(client.inner.similar_calls.lock().unwrap().len(), 2);

        // Failure defers like recordings (same backoff class, never cached).
        let third = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, artist_mbid, created_at, updated_at) \
             VALUES (?, 'A', 'B', 'C', ?, 0, 0)",
        )
        .bind(format!("track-{third}"))
        .bind(&third)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(enqueue_missing_similar(&pool, &cfg_on).await, 1);
        let client2 = MockClient::with_similar(vec![], vec![Err(ApiError::Retryable("down".into()))]);
        let worker2 = Worker::new(pool.clone(), cfg_on, client2.clone());
        let stats = worker2.run_once().await;
        assert_eq!(stats.deferred, 1);
        let cached: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM mb_similar_artists WHERE artist_mbid = ?",
        )
        .bind(&third)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(cached.0, 0, "failed hints are never cached");

        std::fs::remove_dir_all(&dir).ok();
    }

    // --------------------------------------- msid-only lookup (task 8.4)

    #[test]
    fn lookup_names_are_clipped_to_the_char_cap_client_side() {
        let long = "é".repeat(300); // multibyte: the cap counts chars, not bytes
        let item = LookupItem {
            msid: "m-1".into(),
            artist_name: long.clone(),
            recording_name: long.clone(),
            release_name: Some(long.clone()),
        };
        let clipped = item.clipped();
        assert_eq!(clipped.artist_name.chars().count(), MAX_LOOKUP_NAME_CHARS);
        assert_eq!(clipped.recording_name.chars().count(), MAX_LOOKUP_NAME_CHARS);
        assert_eq!(
            clipped.release_name.unwrap().chars().count(),
            MAX_LOOKUP_NAME_CHARS
        );
        assert_eq!(clipped.msid, "m-1", "msid is never clipped");
        // Short items pass through unchanged.
        let ok = LookupItem {
            msid: "m-2".into(),
            artist_name: "Band".into(),
            recording_name: "Song".into(),
            release_name: None,
        };
        assert_eq!(ok.clipped(), ok);
    }

    #[tokio::test]
    async fn msid_only_listens_resolve_into_the_enrich_flow_and_unresolved_stay_taste_only() {
        let dir = tempdir("lookup");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap()).await.unwrap();

        // Sample-export shape: 327 of 2,627 listens carried only
        // `recording_msid`. All 327 go through the lookup path; the mock
        // resolves most of the first batch and none of the second
        // (worst case: unresolved must remain taste-only signals).
        let msids: Vec<String> = (0..327).map(|_| uuid::Uuid::new_v4().to_string()).collect();
        let items: Vec<LookupItem> = msids
            .iter()
            .enumerate()
            .map(|(i, m)| LookupItem {
                msid: m.clone(),
                // One overlong name proves the client-side cap on the wire.
                artist_name: if i == 0 { "é".repeat(300) } else { format!("Artist {i}") },
                recording_name: format!("Song {i}"),
                release_name: None,
            })
            .collect();
        assert_eq!(enqueue_lookups(&pool, &items).await, 327);
        assert_eq!(enqueue_lookups(&pool, &items).await, 0, "idempotent re-enqueue");

        let resolved: HashMap<String, String> = msids[..150]
            .iter()
            .map(|m| (m.clone(), uuid::Uuid::new_v4().to_string()))
            .collect();
        // Recording script: the 150 resolved MBIDs come back as misses
        // (well-formed-200 absences → negative cache).
        let client = MockClient::with_lookups(
            vec![Ok(HashMap::new())],
            vec![Ok(resolved), Ok(HashMap::new())],
        );
        let worker = Worker::new(pool.clone(), cfg(200, 250), client.clone());
        let stats = worker.run_once().await;

        // 327 → 200 + 127 lookup batches under the shared budget.
        let lookup_calls = client.inner.lookup_calls.lock().unwrap();
        assert_eq!(lookup_calls.len(), 2);
        assert_eq!(lookup_calls[0].len(), 200);
        assert_eq!(lookup_calls[1].len(), 127);
        assert!(
            lookup_calls[0][0].artist_name.chars().count() <= MAX_LOOKUP_NAME_CHARS,
            "char cap respected on the wire"
        );
        drop(lookup_calls);
        let times = client.inner.lookup_times.lock().unwrap();
        let gap = times[1].duration_since(times[0]);
        assert!(
            gap >= Duration::from_millis(240),
            "lookup calls respect the shared interval budget (gap {gap:?})"
        );
        drop(times);

        // Resolved MBIDs feed the normal match/enrich flow in the same
        // run: one recording batch over exactly the 150 resolved.
        let rec_calls = client.inner.calls.lock().unwrap();
        assert_eq!(rec_calls.len(), 1);
        assert_eq!(rec_calls[0].len(), 150);
        drop(rec_calls);
        assert_eq!(stats.missed, 150, "resolved-but-unknown → negative cache");

        // Unresolved listens stay taste-only signals: their lookups
        // complete without fabricating metadata, no recording rows, no
        // misses, nothing left to re-fetch.
        let (done_lookups,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM enrichment_queue WHERE kind = 'lookup' AND state = 'done'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(done_lookups, 327);
        let (rec_rows,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM enrichment_queue WHERE kind = 'recording'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rec_rows, 150, "only resolved MBIDs enter the enrich flow");
        let (meta_rows,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM mb_recording_metadata")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(meta_rows, 0, "unresolved listens fabricate no metadata");

        // Re-runs are fully idempotent: nothing re-fetched.
        let stats2 = worker.run_once().await;
        assert_eq!(stats2.total(), 0);
        assert_eq!(client.inner.lookup_calls.lock().unwrap().len(), 2);
        assert_eq!(client.inner.calls.lock().unwrap().len(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn lookup_failures_defer_with_backoff_and_bad_requests_quarantine() {
        let dir = tempdir("lookup-fail");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap()).await.unwrap();
        let items: Vec<LookupItem> = (0..3)
            .map(|i| LookupItem {
                msid: uuid::Uuid::new_v4().to_string(),
                artist_name: format!("Artist {i}"),
                recording_name: format!("Song {i}"),
                release_name: None,
            })
            .collect();
        enqueue_lookups(&pool, &items).await;

        // Retryable outage: the batch defers with exponential backoff
        // (same rules as recordings) — never cached, never quarantined.
        let client =
            MockClient::with_lookups(vec![], vec![Err(ApiError::Retryable("down".into()))]);
        let worker = Worker::new(pool.clone(), cfg(10, 0), client);
        let stats = worker.run_once().await;
        assert_eq!(stats.deferred, 3);
        let rows = queued(&pool).await;
        assert_eq!(rows.len(), 3);
        for (_, state, attempts, next_try) in &rows {
            assert_eq!(state, "pending");
            assert_eq!(*attempts, 1);
            assert!(next_try.unwrap_or(0) > now_ms(), "deferred to the future");
        }

        // Bad request: quarantined without a retry storm.
        sqlx::query("UPDATE enrichment_queue SET next_try_at = NULL")
            .execute(&pool)
            .await
            .unwrap();
        let client2 = MockClient::with_lookups(vec![], vec![Err(ApiError::BadRequest)]);
        let worker2 = Worker::new(pool.clone(), cfg(10, 0), client2);
        let stats2 = worker2.run_once().await;
        assert_eq!(stats2.quarantined, 3);
        let rows = queued(&pool).await;
        assert!(rows.iter().all(|(_, state, _, _)| state == "failed"));

        std::fs::remove_dir_all(&dir).ok();
    }

    // ---------------------------------------------------------- triggers

    #[tokio::test]
    async fn trigger_after_index_enqueues_and_signals() {
        let dir = tempdir("trigger");
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap()).await.unwrap();
        let mbid = uuid::Uuid::new_v4().to_string();
        seed_tracks(&pool, &[&mbid]).await;
        let n = trigger_after_index(&pool, &cfg(200, 0)).await;
        assert_eq!(n, 1);
        assert_eq!(queued(&pool).await[0].0, mbid);
        std::fs::remove_dir_all(&dir).ok();
    }

    // -------------------------------------- outage never blocks sequencing

    /// One scripted reply from the mock metadata API.
    struct Reply {
        status: u16,
        content_type: String,
        body: String,
        headers: Vec<(String, String)>,
    }

    impl Reply {
        fn json(status: u16, body: &str) -> Self {
            Self { status, content_type: "application/json".into(), body: body.into(), headers: vec![] }
        }
    }

    /// Serve scripted replies on 127.0.0.1 and record what arrived.
    #[derive(Clone)]
    struct ApiState {
        queue: Arc<std::sync::Mutex<std::collections::VecDeque<Reply>>>,
        ua: Arc<std::sync::Mutex<Option<String>>>,
        method: Arc<std::sync::Mutex<Option<String>>>,
        body: Arc<std::sync::Mutex<Option<serde_json::Value>>>,
    }

    async fn handle(axum::extract::State(s): axum::extract::State<ApiState>, req: axum::extract::Request) -> axum::response::Response {
        *s.method.lock().unwrap() = Some(req.method().to_string());
        *s.ua.lock().unwrap() = req
            .headers()
            .get(reqwest::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(|str| str.to_string());
        if let Ok(bytes) = axum::body::to_bytes(req.into_body(), 1024 * 1024).await {
            *s.body.lock().unwrap() = serde_json::from_slice(&bytes).ok();
        }
        let reply = s.queue.lock().unwrap().pop_front().unwrap_or(Reply {
            status: 500,
            content_type: "text/plain".into(),
            body: String::new(),
            headers: vec![],
        });
        let mut res = axum::response::Response::builder().status(reply.status);
        res = res.header("content-type", reply.content_type);
        for (k, v) in &reply.headers {
            res = res.header(k.as_str(), v.as_str());
        }
        res.body(axum::body::Body::from(reply.body)).unwrap()
    }

    async fn spawn_mock_api(
        replies: Vec<Reply>,
    ) -> (
        String,
        Arc<std::sync::Mutex<Option<String>>>, // last User-Agent
        Arc<std::sync::Mutex<Option<String>>>, // last method
        Arc<std::sync::Mutex<Option<serde_json::Value>>>, // last JSON body
    ) {
        let state = ApiState {
            queue: Arc::new(std::sync::Mutex::new(replies.into())),
            ua: Arc::new(std::sync::Mutex::new(None)),
            method: Arc::new(std::sync::Mutex::new(None)),
            body: Arc::new(std::sync::Mutex::new(None)),
        };
        let app = axum::Router::new()
            .route(
                "/1/metadata/recording/",
                axum::routing::get(handle).post(handle),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (
            format!("http://{addr}"),
            Arc::clone(&state.ua),
            Arc::clone(&state.method),
            Arc::clone(&state.body),
        )
    }

    fn client_at(base: &str) -> HttpMetaClient {
        HttpMetaClient::new(&EnrichmentConfig {
            api_base: base.into(),
            ..Default::default()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn http_client_posts_batched_request_with_identifying_ua() {
        let mbid = uuid::Uuid::new_v4().to_string();
        let body = serde_json::json!({
            mbid.clone(): {
                "artist_credit": "Some Artist",
                "tags": [{ "count": 5, "tag": "rock" }],
                "isrcs": ["US1"],
                "caa_id": 42,
                "release_year": 2001,
            }
        })
        .to_string();
        let (base, ua, method, last_body) = spawn_mock_api(vec![Reply::json(200, &body)]).await;
        let client = client_at(&base);
        let found = client
            .fetch_recordings(&[mbid.clone()])
            .await
            .expect("well-formed 200");
        assert_eq!(found[&mbid].artist_credits, "Some Artist");
        assert_eq!(found[&mbid].tags[0].name, "rock");
        assert_eq!(found[&mbid].tags[0].count, 5);
        assert_eq!(found[&mbid].caa_id, Some(42));
        assert_eq!(found[&mbid].release_year, Some(2001));
        assert_eq!(found[&mbid].isrcs, vec!["US1".to_string()]);
        // Identifying User-Agent + POST body shape (`inc` as JSON string).
        assert!(
            ua.lock().unwrap().as_deref().unwrap().contains("locast"),
            "identifying User-Agent required"
        );
        assert_eq!(method.lock().unwrap().as_deref(), Some("POST"));
        let sent = last_body.lock().unwrap().clone().expect("JSON body recorded");
        assert_eq!(sent["recording_mbids"][0].as_str(), Some(mbid.as_str()));
        assert_eq!(sent["inc"].as_str(), Some("artist tag"));
    }

    #[tokio::test]
    async fn http_client_classifies_rate_limit_and_verification_pages() {
        // 429 with headers: RateLimited with max(reset-in, retry-after).
        let (base, _ua, _m, _b) = spawn_mock_api(vec![Reply {
            status: 429,
            content_type: "text/plain".into(),
            body: String::new(),
            headers: vec![
                ("x-ratelimit-reset-in".into(), "30".into()),
                ("retry-after".into(), "10".into()),
            ],
        }])
        .await;
        let err = client_at(&base)
            .fetch_recordings(&[uuid::Uuid::new_v4().to_string()])
            .await
            .expect_err("429 is an error");
        assert_eq!(
            err,
            ApiError::RateLimited { reset_in: Some(30), retry_after: Some(10) }
        );

        // Bare 429 (no headers): retryable, with GET fallback succeeding.
        let (base, _ua, m, _b) = spawn_mock_api(vec![
            Reply { status: 429, content_type: "text/html".into(), body: String::new(), headers: vec![] },
            Reply::json(200, "{}"),
        ])
        .await;
        let found = client_at(&base)
            .fetch_recordings(&[])
            .await
            .expect("GET fallback recovers");
        assert!(found.is_empty());
        assert_eq!(m.lock().unwrap().as_deref(), Some("GET"));

        // 200 HTML browser-verification page: retryable, never a miss —
        // and the GET fallback sees the same artifact.
        let (base, _ua, _m, _b) = spawn_mock_api(vec![
            Reply { status: 200, content_type: "text/html".into(), body: "<html>verify</html>".into(), headers: vec![] },
            Reply { status: 200, content_type: "text/html".into(), body: "<html>verify</html>".into(), headers: vec![] },
        ])
        .await;
        let err = client_at(&base)
            .fetch_recordings(&[])
            .await
            .expect_err("HTML 200 is retryable");
        assert_eq!(err, ApiError::HtmlVerification);

        // 5xx: retryable; GET fallback recovers with JSON.
        let (base, _ua, _m, _b) = spawn_mock_api(vec![
            Reply { status: 503, content_type: "text/plain".into(), body: "down".into(), headers: vec![] },
            Reply::json(200, "{}"),
        ])
        .await;
        assert!(client_at(&base).fetch_recordings(&[]).await.is_ok());

        // 400: BadRequest — no GET fallback, no retry storm.
        let (base, _ua, m, _b) = spawn_mock_api(vec![Reply::json(400, "{\"error\":\"bad uuid\"}")])
        .await;
        let err = client_at(&base)
            .fetch_recordings(&[])
            .await
            .expect_err("400 quarantines");
        assert_eq!(err, ApiError::BadRequest);
        assert_eq!(m.lock().unwrap().as_deref(), Some("POST"));
    }

    #[tokio::test]
    async fn api_outage_never_blocks_sequencing() {
        // A failing enrichment backend (every call deferred) must not
        // affect the listen path: queue materialization keeps working.
        let c = crate::testkit::ctx().await;
        let root = c.dir.join("music");
        std::fs::create_dir_all(&root).unwrap();
        crate::testkit::seed_playable_track(
            &c.pool, &root, "t1", "s1", "one.flac", "Outage", "Band", 2,
        )
        .await;
        // Bind a recording MBID and queue it for a failing worker.
        let mbid = uuid::Uuid::new_v4().to_string();
        sqlx::query("UPDATE logical_tracks SET recording_mbid = ? WHERE id = 't1'")
            .bind(&mbid)
            .execute(&c.pool)
            .await
            .unwrap();
        enqueue_unknown_recording_mbids(&c.pool, &cfg(10, 0)).await;
        let client = MockClient::new(vec![
            Err(ApiError::Retryable("down".into())),
            Err(ApiError::Retryable("down".into())),
        ]);
        let worker = Worker::new(c.pool.clone(), cfg(10, 0), client.clone());
        let stats = worker.run_once().await;
        assert_eq!(stats.deferred, 1, "outage defers, never caches");

        // The listen path is unaffected: authenticated queue read works.
        let user_id = crate::auth::create_user(&c.pool, "kim", "user").await.unwrap();
        let session = crate::session::create_session(&c.pool, &user_id, 30, 5)
            .await
            .unwrap();
        let (status, _, bytes) = crate::testkit::request(
            &c.app,
            "GET",
            "/api/me/queue",
            Some(&session),
            None,
            None,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let q = crate::testkit::json_of(&bytes);
        assert!(q["nowPlaying"]["trackId"].is_string(), "queue served: {q}");

        std::fs::remove_dir_all(&c.dir).ok();
    }
}
