//! Shared test fixtures and harness (`cfg(test)` only): WebAuthn ceremony
//! fixtures (deterministic ES256 key, registration/assertion credentials),
//! the router harness builder, HTTP helpers, and real ffmpeg audio
//! fixtures + catalog seeding. Consumed by the webauthn and e2e module
//! test suites.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use data_encoding::BASE64URL_NOPAD;
use ecdsa::signature::hazmat::PrehashSigner;
use p256::ecdsa::SigningKey;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tower::ServiceExt as _;

use crate::webauthn::WebauthnContext;

pub const RP_ID: &str = "localhost";
pub const ORIGIN: &str = "https://localhost";

// ---------------------------------------------------------- crypto fixtures

pub fn b64url_decode(s: &str) -> Vec<u8> {
    BASE64URL_NOPAD.decode(s.as_bytes()).unwrap()
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

/// Deterministic test signing key (fixed non-zero scalar).
pub fn test_signing_key() -> SigningKey {
    let mut secret = [0u8; 32];
    secret[31] = 42;
    SigningKey::from_slice(&secret).unwrap()
}

pub fn client_data(type_: &str, challenge: &[u8]) -> String {
    client_data_with_origin(type_, challenge, ORIGIN)
}

pub fn client_data_with_origin(type_: &str, challenge: &[u8], origin: &str) -> String {
    json!({
        "type": type_,
        "challenge": BASE64URL_NOPAD.encode(challenge),
        "origin": origin,
        "crossOrigin": false,
    })
    .to_string()
}

/// Flat CBOR for the COSE EC2 key: {1: 2, 3: -7, -1: 1, -2: h'x', -3: h'y'}
/// (kty=EC2, alg=ES256, crv=P-256 — webauthn-rs parses this flat shape).
pub fn cose_key_cbor(x: &[u8], y: &[u8]) -> Vec<u8> {
    let mut out = vec![0xA5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x58, 0x20];
    out.extend_from_slice(x);
    out.extend_from_slice(&[0x22, 0x58, 0x20]);
    out.extend_from_slice(y);
    out
}

/// A valid `fmt: "none"` registration credential (attestation
/// conveyance none ⇒ no attestation signature to produce).
pub fn registration_fixture(
    challenge: &[u8],
    key: &SigningKey,
) -> (Vec<u8>, serde_json::Value) {
    registration_fixture_with_origin(challenge, key, ORIGIN)
}

pub fn registration_fixture_with_origin(
    challenge: &[u8],
    key: &SigningKey,
    origin: &str,
) -> (Vec<u8>, serde_json::Value) {
    let encoded = key
        .verifying_key()
        .to_sec1_point(false)
        .as_bytes()
        .to_vec();
    let (x, y) = (&encoded[1..33], &encoded[33..65]);
    let cred_id: Vec<u8> = (0u8..32).map(|i| i.wrapping_mul(7).wrapping_add(1)).collect();

    let mut auth_data = Vec::new();
    auth_data.extend_from_slice(&sha256(RP_ID.as_bytes()));
    auth_data.push(0x45); // UP | UV | AT
    auth_data.extend_from_slice(&0u32.to_be_bytes()); // signCount
    auth_data.extend_from_slice(&[0u8; 16]); // AAGUID
    auth_data.extend_from_slice(&(cred_id.len() as u16).to_be_bytes());
    auth_data.extend_from_slice(&cred_id);
    auth_data.extend_from_slice(&cose_key_cbor(x, y));

    // attestationObject: {fmt: "none", authData: b'<authData>', attStmt: {}}
    // (webauthn-rs-core's camelCase serde expects the key `authData`.)
    let mut att_obj = vec![0xA3, 0x63, b'f', b'm', b't', 0x64, b'n', b'o', b'n', b'e'];
    att_obj.extend_from_slice(&[0x68, b'a', b'u', b't', b'h', b'D', b'a', b't', b'a']);
    att_obj.push(0x58);
    att_obj.push(auth_data.len() as u8);
    att_obj.extend_from_slice(&auth_data);
    att_obj.extend_from_slice(&[0x67, b'a', b't', b't', b'S', b't', b'm', b't', 0xA0]);

    let cd = client_data_with_origin("webauthn.create", challenge, origin);
    let payload = json!({
        "id": BASE64URL_NOPAD.encode(&cred_id),
        "rawId": BASE64URL_NOPAD.encode(&cred_id),
        "response": {
            "clientDataJSON": BASE64URL_NOPAD.encode(cd.as_bytes()),
            "attestationObject": BASE64URL_NOPAD.encode(&att_obj),
            "transports": ["internal"],
        },
        "type": "public-key",
        "clientExtensionResults": {},
    });
    (cred_id, payload)
}

pub fn der_encode_int(v: &[u8]) -> Vec<u8> {
    let mut bytes = v.to_vec();
    if bytes[0] & 0x80 != 0 {
        bytes.insert(0, 0x00);
    }
    let mut out = vec![0x02u8, bytes.len() as u8];
    out.extend_from_slice(&bytes);
    out
}

/// A valid assertion credential: ES256 signature (DER per WebAuthn
/// §6.5.5) over authenticatorData || SHA-256(clientDataJSON).
pub fn assertion_fixture(
    challenge: &[u8],
    cred_id: &[u8],
    key: &SigningKey,
    counter: u32,
) -> serde_json::Value {
    let mut auth_data = Vec::new();
    auth_data.extend_from_slice(&sha256(RP_ID.as_bytes()));
    auth_data.push(0x05); // UP | UV
    auth_data.extend_from_slice(&counter.to_be_bytes());
    let cd = client_data("webauthn.get", challenge);
    let mut preimage = Vec::new();
    preimage.extend_from_slice(&auth_data);
    preimage.extend_from_slice(&sha256(cd.as_bytes()));
    // ES256 signs the SHA-256 digest of the preimage.
    let raw: p256::ecdsa::Signature =
        key.sign_prehash(&sha256(&preimage)).unwrap();
    let (r, s) = raw.split_bytes();
    let mut content = der_encode_int(r.as_slice());
    content.extend_from_slice(&der_encode_int(s.as_slice()));
    let mut der = vec![0x30u8, content.len() as u8];
    der.extend_from_slice(&content);

    json!({
        "id": BASE64URL_NOPAD.encode(cred_id),
        "rawId": BASE64URL_NOPAD.encode(cred_id),
        "response": {
            "clientDataJSON": BASE64URL_NOPAD.encode(cd.as_bytes()),
            "authenticatorData": BASE64URL_NOPAD.encode(&auth_data),
            "signature": BASE64URL_NOPAD.encode(&der),
            "userHandle": null,
        },
        "type": "public-key",
        "clientExtensionResults": {},
    })
}

// ---------------------------------------------------------------- harness

pub struct Ctx {
    pub pool: SqlitePool,
    pub app: axum::Router,
    pub dir: PathBuf,
    /// Handle on the same transcode cache instance the router serves from.
    pub cache: Arc<crate::stream::StreamCache>,
}

/// Router harness with WebAuthn enabled (ceremony fixtures) and a real
/// stream cache; library roots are empty — tests seed catalog rows.
pub async fn ctx() -> Ctx {
    ctx_with(10_000).await
}

pub async fn ctx_with(auth_limit: usize) -> Ctx {
    build(auth_limit, |_| {}).await
}

/// Router harness with a config hook (limit/rate overrides for tests).
pub async fn ctx_custom(configure: impl FnOnce(&mut crate::config::Config)) -> Ctx {
    build(10_000, configure).await
}

async fn build(
    auth_limit: usize,
    configure: impl FnOnce(&mut crate::config::Config),
) -> Ctx {
    let dir = std::env::temp_dir().join(format!("locast-tk-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pool = crate::db::connect(dir.join("t.db").to_str().unwrap())
        .await
        .unwrap();
    let mut config = crate::config::Config::default();
    config.webauthn = Some(crate::config::WebauthnConfig {
        native_key_hashes: Vec::new(),
        native_origins: Vec::new(),
        rp_id: RP_ID.into(),
        origins: vec![ORIGIN.into()],
    });
    configure(&mut config);
    let webauthn = Some(WebauthnContext::build(&config).unwrap());
    let cache = Arc::new(
        crate::stream::StreamCache::new(
            &dir.join("cache"),
            64 * 1024 * 1024,
            2,
            "opus",
            "ogg",
            600,
        )
        .unwrap(),
    );
    let import_rate = config.imports.rate_per_hour as usize;
    let state = crate::AppState {
        pool: pool.clone(),
        roots: vec![],
        config,
        local_roots: vec![],
        webauthn,
        auth_limiter: Arc::new(crate::ratelimit::RateLimiter::new(auth_limit, 60)),
        stream_limiter: Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
        // Mirrors the server wiring: the import limiter is sized from
        // the (possibly test-overridden) config.
        import_limiter: Arc::new(crate::ratelimit::RateLimiter::new(import_rate, 3600)),
        stream_cache: Arc::clone(&cache),
    };
    let app = crate::router(state);
    Ctx {
        pool,
        app,
        dir,
        cache,
    }
}

// ----------------------------------------------------------- HTTP helpers

pub async fn request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    body: Option<serde_json::Value>,
    range: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header("cookie", format!("locast_session={cookie}"));
    }
    if let Some(range) = range {
        builder = builder.header("range", range);
    }
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let req = builder
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes =
        axum::body::to_bytes(res.into_body(), 16 * 1024 * 1024).await.unwrap();
    (status, headers, bytes.to_vec())
}

pub async fn post_json(
    app: &axum::Router,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value, Option<String>) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let cookie = res
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    (status, value, cookie)
}

/// Multipart POST helper: one file field (`file`) with the given bytes,
/// optional session cookie and Origin header (CSRF-path tests).
pub async fn request_multipart(
    app: &axum::Router,
    uri: &str,
    cookie: Option<&str>,
    filename: &str,
    bytes: &[u8],
    origin: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    const BOUNDARY: &str = "----locastTestBoundary7MA4YWxkTrZu0gW";
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        );
    if let Some(cookie) = cookie {
        builder = builder.header("cookie", format!("locast_session={cookie}"));
    }
    if let Some(origin) = origin {
        builder = builder.header("origin", origin);
    }
    let req = builder.body(Body::from(body)).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes =
        axum::body::to_bytes(res.into_body(), 16 * 1024 * 1024).await.unwrap();
    (status, headers, bytes.to_vec())
}

pub fn json_of(bytes: &[u8]) -> serde_json::Value {
    serde_json::from_slice(bytes).unwrap_or_default()
}

/// Authenticated JSON POST (session cookie); mirrors [`post_json`].
pub async fn post_json_cookie(
    app: &axum::Router,
    uri: &str,
    cookie: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("cookie", format!("locast_session={cookie}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    (status, value)
}

pub fn session_id_from_cookie(cookie: &str) -> String {
    cookie
        .split("locast_session=")
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .unwrap_or("")
        .to_string()
}

pub fn challenge_from_options(value: &serde_json::Value) -> Vec<u8> {
    b64url_decode(value["publicKey"]["challenge"].as_str().unwrap())
}

// -------------------------------------------------------- audio fixtures

/// Generate a real audio fixture (ffmpeg sine, indexer/stream-test pattern).
pub fn make_sine_fixture(path: &Path, duration_s: u32) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let status = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:duration={duration_s}"))
        .arg(path)
        .status()
        .expect("ffmpeg available");
    assert!(status.success(), "ffmpeg fixture generation failed");
}

pub fn ffprobe_field(path: &Path, entries: &str) -> String {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            entries,
            "-of",
            "default=nw=1:nk=1",
            path.to_str().unwrap(),
        ])
        .output()
        .expect("ffprobe available");
    assert!(out.status.success(), "ffprobe failed on {}", path.display());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Seed a playable catalog track: a real file fixture plus the
/// logical_tracks/file_sources rows (stream-test pattern).
pub async fn seed_playable_track(
    pool: &SqlitePool,
    root: &Path,
    track_id: &str,
    source_id: &str,
    rel_path: &str,
    title: &str,
    artist: &str,
    duration_s: u32,
) {
    let src = root.join(rel_path);
    make_sine_fixture(&src, duration_s);
    let meta = std::fs::metadata(&src).unwrap();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    sqlx::query(
        "INSERT INTO logical_tracks (id, artist, album, title, genre, created_at, \
         updated_at) VALUES (?, ?, ?, ?, 'Rock', 0, 0)",
    )
    .bind(track_id)
    .bind(artist)
    .bind(format!("Album of {title}"))
    .bind(title)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO file_sources (id, track_id, root_path, rel_path, format, encoding, \
         bitrate, size_bytes, mtime, fingerprint, duration_ms, added_at) \
         VALUES (?, ?, ?, ?, 'flac', 'flac', 1411, ?, ?, 'fp', ?, ?)",
    )
    .bind(source_id)
    .bind(track_id)
    .bind(root.to_string_lossy().to_string())
    .bind(rel_path)
    .bind(meta.len() as i64)
    .bind(mtime)
    .bind(duration_s as i64 * 1000)
    .bind(crate::auth::now_ms_public())
    .execute(pool)
    .await
    .unwrap();
}