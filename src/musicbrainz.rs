//! MusicBrainz `ws/2` fallback (design.md Decision 12): normalized
//! `(artist, title)` recording search with the duration acceptance
//! criteria, rate-limited to 1 req/s, results cached in the shared MB
//! metadata cache. Auto-binding happens only on a single strong
//! candidate (normalized artist+title match, duration within ±5s);
//! ambiguous matches are left for manual mapping.

use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use tokio::sync::Mutex;

use crate::dedupe::normalize;

/// Decision 12 acceptance limits: at most 5 candidates are fetched, and
/// a binding needs the duration within ±5s.
pub const MAX_CANDIDATES: usize = 5;
pub const DURATION_TOLERANCE_MS: i64 = 5_000;
/// Mandatory ws/2 rate limit: 1 request per second (shared budget).
pub const MIN_REQUEST_INTERVAL: Duration = Duration::from_secs(1);

/// One recording-search candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct Ws2Candidate {
    pub recording_mbid: String,
    pub title: String,
    pub artist: String,
    /// ws/2 `length` in ms (absent/zero → unknown).
    pub duration_ms: Option<i64>,
}

/// Acceptance outcome (Decision 12): exactly one strong candidate binds;
/// several strong candidates are ambiguous and left for manual mapping.
#[derive(Debug, Clone, PartialEq)]
pub enum BindOutcome {
    /// Auto-bound recording MBID.
    Bound(String),
    /// No candidate met the criteria.
    NoMatch,
    /// Multiple strong candidates — ambiguous, never auto-bound.
    Ambiguous(Vec<String>),
}

/// The ws/2 surface the fallback needs (real HTTP client + test mocks).
pub trait Ws2Client: Send + Sync {
    fn search(
        &self,
        query: &str,
        limit: usize,
    ) -> impl std::future::Future<Output = Result<Vec<Ws2Candidate>, String>> + Send;
}

/// Lucene-style ws/2 query: `recording:"…" AND artist:"…"`.
pub fn build_query(artist: &str, title: &str) -> String {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "recording:\"{}\" AND artist:\"{}\"",
        esc(title),
        esc(artist)
    )
}

/// Decision 12 acceptance criteria: at most [`MAX_CANDIDATES`] candidates;
/// strong = normalized artist+title match AND duration within ±5s;
/// exactly one strong candidate auto-binds, several are ambiguous.
pub fn evaluate(
    candidates: &[Ws2Candidate],
    artist: &str,
    title: &str,
    duration_ms: i64,
) -> BindOutcome {
    let strong: Vec<&Ws2Candidate> = candidates
        .iter()
        .take(MAX_CANDIDATES)
        .filter(|c| {
            normalize(&c.title) == normalize(title)
                && normalize(&c.artist) == normalize(artist)
                && c.duration_ms
                    .is_some_and(|d| (d - duration_ms).abs() <= DURATION_TOLERANCE_MS)
        })
        .collect();
    match strong.len() {
        1 => BindOutcome::Bound(strong[0].recording_mbid.clone()),
        0 => BindOutcome::NoMatch,
        _ => BindOutcome::Ambiguous(
            strong
                .iter()
                .map(|c| c.recording_mbid.clone())
                .collect(),
        ),
    }
}

/// Real ws/2 client: `GET {base}/recording/?query=…&fmt=json&limit=…`
/// under a shared 1 req/s budget.
pub struct HttpWs2Client {
    http: reqwest::Client,
    base: String,
    last_call: Mutex<Option<Instant>>,
}

impl HttpWs2Client {
    pub fn new() -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(format!(
                "locast/{} (self-hosted personal music radio; MusicBrainz ws/2 fallback)",
                env!("CARGO_PKG_VERSION")
            ))
            .build()?;
        Ok(Self {
            http,
            base: "https://musicbrainz.org".to_string(),
            last_call: Mutex::new(None),
        })
    }

    /// Test seam: point at a mock server.
    #[cfg(test)]
    pub fn with_base(base: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base,
            last_call: Mutex::new(None),
        }
    }

    async fn wait_rate(&self) {
        let mut last = self.last_call.lock().await;
        if let Some(t) = last.as_ref() {
            let elapsed = t.elapsed();
            if elapsed < MIN_REQUEST_INTERVAL {
                tokio::time::sleep(MIN_REQUEST_INTERVAL - elapsed).await;
            }
        }
        *last = Some(Instant::now());
    }
}

impl Ws2Client for HttpWs2Client {
    async fn search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Ws2Candidate>, String> {
        self.wait_rate().await;
        // (No reqwest "query" feature: encode manually with the
        // already-vendored percent-encoding crate.)
        let enc = |s: &str| {
            percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC)
                .to_string()
        };
        let res = self
            .http
            .get(format!(
                "{}/recording/?query={}&fmt=json&limit={limit}",
                self.base,
                enc(query)
            ))
            .send()
            .await
            .map_err(|e| format!("ws/2 transport: {e}"))?;
        let status = res.status();
        if !status.is_success() {
            return Err(format!("ws/2 HTTP {status}"));
        }
        let value: serde_json::Value = res
            .json()
            .await
            .map_err(|e| format!("ws/2 JSON parse: {e}"))?;
        let mut out: Vec<Ws2Candidate> = value
            .get("recordings")
            .and_then(|r| r.as_array())
            .map(|arr| {
                arr.iter()
                    .take(MAX_CANDIDATES)
                    .filter_map(|rec| {
                        let id = rec.get("id").and_then(|v| v.as_str())?;
                        uuid::Uuid::parse_str(id).ok()?; // canonicalize; skip garbage
                        let title = rec
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let artist = rec
                            .get("artist-credit")
                            .and_then(|v| v.as_array())
                            .and_then(|a| a.first())
                            .and_then(|c| c.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let duration_ms = rec
                            .get("length")
                            .and_then(|v| v.as_i64())
                            .filter(|d| *d > 0);
                        Some(Ws2Candidate {
                            recording_mbid: uuid::Uuid::parse_str(id).unwrap().to_string(),
                            title,
                            artist,
                            duration_ms,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.truncate(MAX_CANDIDATES);
        Ok(out)
    }
}

/// Cache-miss fallback for one track: when the logical track has no
/// bound recording MBID, search the normalized `(artist, title)` and
/// auto-bind per the Decision 12 acceptance criteria. An existing
/// binding is never overwritten. Bound MBIDs are cached in
/// `mb_recording_metadata` (provenance `musicbrainz-ws2`) so the shared
/// cache serves later reads.
pub async fn resolve_track<C: Ws2Client>(
    pool: &SqlitePool,
    track_id: &str,
    client: &C,
) -> anyhow::Result<BindOutcome> {
    let track: Option<(Option<String>, Option<String>, Option<String>, Option<i64>)> =
        sqlx::query_as(
            "SELECT t.artist, t.title, t.recording_mbid, \
              (SELECT MAX(s.duration_ms) FROM track_sources s WHERE s.track_id = t.id) \
             FROM logical_tracks t WHERE t.id = ? AND t.merged_into_id IS NULL",
        )
        .bind(track_id)
        .fetch_optional(pool)
        .await?;
    let Some((artist, title, existing_mbid, duration)) = track else {
        anyhow::bail!("unknown or tombstoned track {track_id}");
    };
    if let Some(mbid) = existing_mbid {
        return Ok(BindOutcome::Bound(mbid));
    }
    let (Some(artist), Some(title)) = (artist, title) else {
        anyhow::bail!("track {track_id} lacks artist/title tags — cannot search");
    };
    let Some(duration) = duration else {
        anyhow::bail!("track {track_id} has no playable source duration — cannot verify ±5s");
    };

    let candidates = client
        .search(&build_query(&artist, &title), MAX_CANDIDATES)
        .await
        .map_err(|e| anyhow::anyhow!("ws/2 search failed: {e}"))?;
    match evaluate(&candidates, &artist, &title, duration) {
        BindOutcome::Bound(mbid) => {
            auto_bind(pool, track_id, &mbid, &candidates).await?;
            Ok(BindOutcome::Bound(mbid))
        }
        other => Ok(other),
    }
}

/// Persist an auto-bind: set the track's recording MBID (only when
/// empty) and cache the artist credit in the shared metadata cache
/// (an existing richer cache entry is kept).
async fn auto_bind(
    pool: &SqlitePool,
    track_id: &str,
    mbid: &str,
    candidates: &[Ws2Candidate],
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE logical_tracks SET recording_mbid = ?, updated_at = ? \
         WHERE id = ? AND recording_mbid IS NULL",
    )
    .bind(mbid)
    .bind(chrono::Utc::now().timestamp_millis())
    .bind(track_id)
    .execute(pool)
    .await?;
    let credit = candidates
        .iter()
        .find(|c| c.recording_mbid == mbid)
        .map(|c| c.artist.clone())
        .unwrap_or_default();
    sqlx::query(
        "INSERT INTO mb_recording_metadata \
           (recording_mbid, artist_credits, genres, tags, provenance, refreshed_at) \
         VALUES (?, ?, '[]', '[]', 'musicbrainz-ws2', ?) \
         ON CONFLICT(recording_mbid) DO NOTHING",
    )
    .bind(mbid)
    .bind(credit)
    .bind(chrono::Utc::now().timestamp_millis())
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(mbid: &str, title: &str, artist: &str, dur: Option<i64>) -> Ws2Candidate {
        Ws2Candidate {
            recording_mbid: mbid.into(),
            title: title.into(),
            artist: artist.into(),
            duration_ms: dur,
        }
    }

    #[test]
    fn acceptance_criteria_bind_only_single_strong_candidate() {
        let a = cand("aaaa0000-0000-0000-0000-000000000001", "Song", "Band", Some(180_000));
        let b = cand("bbbb0000-0000-0000-0000-000000000002", "Song", "Band", Some(182_000));

        // Exact match within ±5s binds.
        assert_eq!(
            evaluate(&[a.clone()], "Band", "Song", 180_000),
            BindOutcome::Bound(a.recording_mbid.clone())
        );
        // Normalized match (case/diacritics) binds.
        assert_eq!(
            evaluate(&[cand("c0000000-0000-0000-0000-000000000003", "SÖNG", "BÄND", Some(181_000))],
                     "Band", "Song", 180_000),
            BindOutcome::Bound("c0000000-0000-0000-0000-000000000003".into())
        );
        // Duration beyond ±5s does not bind.
        assert_eq!(
            evaluate(&[cand("d0000000-0000-0000-0000-000000000004", "Song", "Band", Some(200_000))],
                     "Band", "Song", 180_000),
            BindOutcome::NoMatch
        );
        // Unknown duration cannot be verified: no bind.
        assert_eq!(
            evaluate(&[cand("e0000000-0000-0000-0000-000000000005", "Song", "Band", None)],
                     "Band", "Song", 180_000),
            BindOutcome::NoMatch
        );
        // Artist mismatch does not bind.
        assert_eq!(
            evaluate(&[cand("f0000000-0000-0000-0000-000000000006", "Song", "Other Band", Some(180_000))],
                     "Band", "Song", 180_000),
            BindOutcome::NoMatch
        );
        // Two strong candidates: ambiguous, left for manual mapping.
        assert_eq!(
            evaluate(&[a.clone(), b.clone()], "Band", "Song", 180_000),
            BindOutcome::Ambiguous(vec![
                a.recording_mbid.clone(),
                b.recording_mbid.clone()
            ])
        );
        // More than 5 candidates are truncated before evaluation.
        let mut many: Vec<Ws2Candidate> = (0..8)
            .map(|i| cand(&format!("{:08x}-0000-0000-0000-000000000000", i + 1), "Song", "Band", Some(180_000)))
            .collect();
        many.push(cand("ffff0000-0000-0000-0000-000000000009", "Song", "Band", Some(180_000)));
        match evaluate(&many, "Band", "Song", 180_000) {
            BindOutcome::Ambiguous(ids) => assert_eq!(ids.len(), MAX_CANDIDATES),
            other => panic!("expected ambiguous within the 5-candidate cap: {other:?}"),
        }
    }

    #[test]
    fn query_is_lucene_style_and_escaped() {
        assert_eq!(
            build_query("Band", "Song"),
            "recording:\"Song\" AND artist:\"Band\""
        );
        assert!(build_query("B\"and", "S\"ong").contains("\\\""));
    }

    // ------------------------------------------------------ http + binding

    /// Scripted mock ws/2 client.
    #[derive(Clone)]
    struct MockWs2 {
        result: std::sync::Arc<std::sync::Mutex<Option<Result<Vec<Ws2Candidate>, String>>>>,
        calls: std::sync::Arc<std::sync::Mutex<Vec<(String, usize)>>>,
    }

    impl MockWs2 {
        fn new(result: Result<Vec<Ws2Candidate>, String>) -> Self {
            Self {
                result: std::sync::Arc::new(std::sync::Mutex::new(Some(result))),
                calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
    }

    impl Ws2Client for MockWs2 {
        async fn search(
            &self,
            query: &str,
            limit: usize,
        ) -> Result<Vec<Ws2Candidate>, String> {
            self.calls
                .lock()
                .unwrap()
                .push((query.to_string(), limit));
            self.result.lock().unwrap().take().unwrap_or(Ok(vec![]))
        }
    }

    async fn seed_track(
        pool: &SqlitePool,
        id: &str,
        artist: &str,
        title: &str,
        duration_ms: i64,
    ) {
        sqlx::query(
            "INSERT INTO logical_tracks (id, artist, album, title, created_at, updated_at) \
             VALUES (?, ?, 'Album', ?, 0, 0)",
        )
        .bind(id)
        .bind(artist)
        .bind(title)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO file_sources (id, track_id, root_path, rel_path, size_bytes, mtime, \
             duration_ms, added_at) \
             VALUES (?, ?, '/r', 'a.flac', 100, 0, ?, 0)",
        )
        .bind(format!("src-{id}"))
        .bind(id)
        .bind(duration_ms)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn resolve_binds_single_strong_candidate_and_caches() {
        let dir = std::env::temp_dir().join(format!("locast-ws2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap())
            .await
            .unwrap();
        seed_track(&pool, "t1", "Mötley Crüe", "Same Song", 180_000).await;
        let mbid = "12345678-1234-1234-1234-123456789abc";
        let client = MockWs2::new(Ok(vec![cand(
            mbid,
            "Same Song",
            "Mötley Crüe",
            Some(181_000),
        )]));

        match resolve_track(&pool, "t1", &client).await.unwrap() {
            BindOutcome::Bound(bound) => assert_eq!(bound, mbid),
            other => panic!("expected bind: {other:?}"),
        }
        // Query shape + candidate cap.
        let calls = client.calls.lock().unwrap();
        assert_eq!(calls[0].1, MAX_CANDIDATES);
        assert!(calls[0].0.contains("recording:\"Same Song\""), "{}", calls[0].0);
        drop(calls);

        // Binding stored; artist credit cached under the shared provenance.
        let (bound,): (String,) =
            sqlx::query_as("SELECT recording_mbid FROM logical_tracks WHERE id = 't1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(bound, mbid);
        let (credit, provenance): (String, String) = sqlx::query_as(
            "SELECT artist_credits, provenance FROM mb_recording_metadata WHERE recording_mbid = ?",
        )
        .bind(mbid)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(credit, "Mötley Crüe");
        assert_eq!(provenance, "musicbrainz-ws2");

        // Re-resolve: the existing binding short-circuits (no new search).
        let calls_after = client.calls.lock().unwrap().len();
        resolve_track(&pool, "t1", &client).await.unwrap();
        assert_eq!(client.calls.lock().unwrap().len(), calls_after);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn resolve_leaves_ambiguous_and_unmatched_alone() {
        let dir = std::env::temp_dir().join(format!("locast-ws2b-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("t.db").to_str().unwrap())
            .await
            .unwrap();
        seed_track(&pool, "t1", "Band", "Song", 180_000).await;

        // Ambiguous: two strong candidates — manual mapping, no binding.
        let client = MockWs2::new(Ok(vec![
            cand("aaaaaaaa-0000-0000-0000-000000000001", "Song", "Band", Some(180_000)),
            cand("bbbbbbbb-0000-0000-0000-000000000002", "Song", "Band", Some(181_000)),
        ]));
        assert_eq!(
            resolve_track(&pool, "t1", &client).await.unwrap(),
            BindOutcome::Ambiguous(vec![
                "aaaaaaaa-0000-0000-0000-000000000001".into(),
                "bbbbbbbb-0000-0000-0000-000000000002".into()
            ])
        );
        let (mbid,): (Option<String>,) =
            sqlx::query_as("SELECT recording_mbid FROM logical_tracks WHERE id = 't1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mbid, None, "ambiguous stays unbound");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn ws2_http_client_parses_and_rate_limits() {
        // Mock ws/2 server: scripted JSON + call timestamps.
        let body = serde_json::json!({
            "recordings": [
                { "id": "12345678-1234-1234-1234-123456789abc", "title": "Same Song",
                  "length": 181000, "artist-credit": [{ "name": "Mötley Crüe" }] },
                { "id": "not-a-uuid", "title": "Skipped", "length": 1000,
                  "artist-credit": [] }
            ]
        })
        .to_string();
        let times = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Instant>::new()));
        let t2 = std::sync::Arc::clone(&times);
        let app = axum::Router::new().route(
            "/recording/",
            axum::routing::get(move || {
                let t = std::sync::Arc::clone(&t2);
                let body = body.clone();
                async move {
                    t.lock().unwrap().push(Instant::now());
                    axum::response::Response::builder()
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = HttpWs2Client::with_base(format!("http://{addr}"));
        let found = client
            .search(&build_query("Mötley Crüe", "Same Song"), MAX_CANDIDATES)
            .await
            .expect("search ok");
        assert_eq!(found.len(), 1, "garbage UUID candidates are skipped");
        assert_eq!(found[0].duration_ms, Some(181_000));
        assert_eq!(found[0].artist, "Mötley Crüe");

        // Second call: the 1 req/s budget makes the gap ≥ ~1s.
        client
            .search(&build_query("Mötley Crüe", "Same Song"), MAX_CANDIDATES)
            .await
            .expect("second search ok");
        let times = times.lock().unwrap();
        let gap = times[1].duration_since(times[0]);
        assert!(gap >= Duration::from_millis(990), "1 req/s enforced: {gap:?}");
    }
}