//! WebAuthn ceremonies (design.md Decision 8) via webauthn-rs: passkey
//! registration bound to enrollment tokens, assertion login, and the
//! three-factor admin login (passkey + password + TOTP submitted in one
//! step; session established only after all three verify).
//!
//! Ceremony state (challenges + allow-lists) lives in an in-memory TTL'd
//! store keyed by a ceremony id the client echoes back — single-node
//! service; a restart only forces a ceremony retry. Policy per Decision 8:
//! `userVerification: required`, resident key preferred (webauthn-rs
//! passkey API default with device-bound fallback), attestation
//! conveyance `none`.
//!
//! Login identification per Decision 8: the client sends its remembered
//! (or typed) login; options are scoped to that user's credentials via
//! `allowCredentials`. Unknown logins, disabled accounts, and accounts
//! without credentials receive an identically shaped ceremony built on a
//! random dummy credential, so options responses never enumerate and every
//! verify fails uniformly under the auth rate limit.
//!
//! Enrollment redemption: the admin CLI prints a URL carrying the
//! single-use token; the redemption page (`/enroll`) starts the ceremony,
//! which consumes the token at options time (first ceremony). Enrollment
//! ends in a session (Decision 8).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use askama::Template;
use axum::{
    extract::State,
    http::{
        header::{SET_COOKIE, CACHE_CONTROL},
        HeaderMap, StatusCode,
    },
    response::{Html, IntoResponse, Response},
    Json,
};
use data_encoding::BASE64URL_NOPAD;
// OS entropy: getrandom (rand_core 0.10 dropped OsRng).
use serde::Deserialize;
use serde_json::json;
use sqlx::SqlitePool;
use uuid::Uuid;
use webauthn_rs::prelude::{
    Credential, Passkey, PasskeyAuthentication, PasskeyRegistration, PublicKeyCredential,
    RegisterPublicKeyCredential, Url, Webauthn, WebauthnBuilder,
};

use crate::config::Config;
use crate::ratelimit;
use crate::session::{self, SessionUser};

/// Ceremony TTL: a registration/login ceremony not completed within this
/// window is dropped (client retries with a fresh options call).
const CEREMONY_TTL: Duration = Duration::from_secs(300);

/// RP display name used in passkey prompts.
pub const RP_NAME: &str = "locast";

// ------------------------------------------------------------ ceremony store

/// Pending ceremony variants. Each verify endpoint consumes only its own
/// variant, so a ceremony started on one endpoint cannot be replayed on
/// another.
pub enum PendingCeremony {
    Registration {
        user_id: String,
        login: String,
        state: PasskeyRegistration,
    },
    Login {
        user_id: String,
        login: String,
        state: PasskeyAuthentication,
    },
    AdminLogin {
        user_id: String,
        login: String,
        state: PasskeyAuthentication,
    },
}

/// In-memory ceremony state keyed by ceremony id. Single-use: `take`
/// removes the entry (challenges must not be replayable); expired entries
/// are swept on insert.
pub struct CeremonyStore {
    pending: Mutex<HashMap<Uuid, (Instant, PendingCeremony)>>,
}

impl CeremonyStore {
    pub fn new() -> Self {
        CeremonyStore {
            pending: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, (Instant, PendingCeremony)>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn insert(&self, ceremony: PendingCeremony) -> Uuid {
        let id = Uuid::new_v4();
        let mut guard = self.lock();
        let now = Instant::now();
        guard.retain(|_, (created, _)| now.duration_since(*created) < CEREMONY_TTL);
        guard.insert(id, (now, ceremony));
        id
    }

    /// Single-use take with TTL check.
    pub fn take(&self, id: Uuid) -> Option<PendingCeremony> {
        let mut guard = self.lock();
        let (created, ceremony) = guard.remove(&id)?;
        if Instant::now().duration_since(created) >= CEREMONY_TTL {
            return None;
        }
        Some(ceremony)
    }
}

/// Shared WebAuthn context: the configured `Webauthn` instance plus the
/// ceremony store.
#[derive(Clone)]
pub struct WebauthnContext {
    pub webauthn: Arc<Webauthn>,
    pub ceremonies: Arc<CeremonyStore>,
}

impl WebauthnContext {
    /// Build from config: rp_id + origins are the pinned public hostname
    /// behind the TLS proxy (Decision 9). Returns `None`-worthy errors when
    /// webauthn config is missing/invalid.
    pub fn build(config: &Config) -> anyhow::Result<Self> {
        let wa = config
            .webauthn
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("webauthn rp_id/origins not configured"))?;
        let origins: Vec<Url> = wa
            .origins
            .iter()
            .map(|o| {
                Url::parse(o)
                    .map_err(|e| anyhow::anyhow!("webauthn origin '{o}': {e}"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let primary = origins
            .first()
            .ok_or_else(|| anyhow::anyhow!("webauthn.origins must not be empty"))?;
        let mut builder = WebauthnBuilder::new(&wa.rp_id, primary)?
            .rp_name(RP_NAME)
            .allow_any_port(true);
        for extra in origins.iter().skip(1) {
            builder = builder.append_allowed_origin(extra);
        }
        // Native app facet origins (android-app design D12): companion
        // native apps carry OS-specific clientDataJSON origins
        // (`android:apk-key-hash:<hash>`), not web origins.
        for native in &wa.native_origins {
            let url = Url::parse(native)
                .map_err(|e| anyhow::anyhow!("webauthn native origin '{native}': {e}"))?;
            builder = builder.append_allowed_origin(&url);
        }
        // Hash spelling of the same trust: colon-hex SHA-256 hashes
        // expand to facet origins here, so operators paste keytool/
        // assetlinks values directly (several keys = several hashes).
        for hash in &wa.native_key_hashes {
            builder = builder.append_allowed_origin(&facet_origin_for_key_hash(hash)?);
        }
        Ok(WebauthnContext {
            webauthn: Arc::new(builder.build()?),
            ceremonies: Arc::new(CeremonyStore::new()),
        })
    }
}

/// Expands one APK signing certificate SHA-256 hash (colon-hex or bare
/// hex, as keytool prints / assetlinks.json stores) into its
/// `android:apk-key-hash:<base64url>` facet origin URL. Fail-fast on
/// anything but a 32-byte SHA-256: a mistyped hash must not silently
/// configure a trust entry that never matches.
fn facet_origin_for_key_hash(hash: &str) -> anyhow::Result<Url> {
    let raw = data_encoding::HEXUPPER
        .decode(hash.replace(':', "").to_uppercase().as_bytes())
        .map_err(|e| anyhow::anyhow!("webauthn native key hash '{hash}': {e}"))?;
    if raw.len() != 32 {
        anyhow::bail!(
            "webauthn native key hash '{hash}': SHA-256 must be 32 bytes, got {}",
            raw.len()
        );
    }
    let facet = format!(
        "android:apk-key-hash:{}",
        data_encoding::BASE64URL_NOPAD.encode(&raw)
    );
    Url::parse(&facet).map_err(|e| anyhow::anyhow!("webauthn native origin '{facet}': {e}"))
}

// ------------------------------------------------------------- credential DB

/// Persist a freshly registered passkey. The full `Credential` is stored
/// as JSON in `public_key`; `sign_count` mirrors the counter (the column
/// stays authoritative for loads).
pub async fn store_credential(pool: &SqlitePool, user_id: &str, passkey: &Passkey) -> anyhow::Result<()> {
    let cred: Credential = passkey.clone().into();
    let blob = serde_json::to_vec(&cred)?;
    sqlx::query(
        "INSERT INTO webauthn_credentials (id, user_id, credential_id, public_key, sign_count, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(user_id)
    .bind(cred.cred_id.clone())
    .bind(blob)
    .bind(i64::from(cred.counter))
    .bind(crate::auth::now_ms_public())
    .execute(pool)
    .await?;
    Ok(())
}

/// Load a user's credentials as webauthn-rs `Passkey`s (empty when the
/// account has none). Corrupt rows are skipped with a log line.
pub async fn load_passkeys(pool: &SqlitePool, user_id: &str) -> anyhow::Result<Vec<Passkey>> {
    let rows: Vec<(Vec<u8>, Vec<u8>, i64)> = sqlx::query_as(
        "SELECT credential_id, public_key, sign_count FROM webauthn_credentials WHERE user_id = ?",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for (cred_id, blob, sign_count) in rows {
        match serde_json::from_slice::<Credential>(&blob) {
            Ok(mut cred) => {
                // The sign_count column is authoritative for the counter.
                cred.counter = sign_count.max(0) as u32;
                cred.cred_id = cred_id;
                out.push(Passkey::from(cred));
            }
            Err(err) => {
                tracing::warn!(error = %err, "skipping corrupt webauthn credential row");
            }
        }
    }
    Ok(out)
}

/// Record a successful assertion: counter + last-used timestamp.
pub async fn mark_credential_used(
    pool: &SqlitePool,
    credential_id: &[u8],
    counter: u32,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE webauthn_credentials SET sign_count = ?, last_used_at = ? WHERE credential_id = ?",
    )
    .bind(i64::from(counter))
    .bind(crate::auth::now_ms_public())
    .bind(credential_id.to_vec())
    .execute(pool)
    .await?;
    Ok(())
}

// ------------------------------------------------------------------ responses

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(CACHE_CONTROL, "no-store".parse().unwrap());
    res
}

fn json_error(status: StatusCode, message: &str) -> Response {
    no_store(
        (
            status,
            Json(json!({ "error": message })),
        )
            .into_response(),
    )
}

fn rate_limited() -> Response {
    let mut res = json_error(
        StatusCode::TOO_MANY_REQUESTS,
        "too many requests — slow down",
    );
    res.headers_mut()
        .insert("retry-after", "60".parse().unwrap());
    res
}

/// Session cookie per Decision 9: `Secure` (when configured) + `HttpOnly` +
/// `SameSite`, proxy-aware only through the configured secure-cookie flag.
fn session_cookie(session_id: &str, config: &Config, clear: bool) -> String {
    let mut cookie = format!(
        "{}={}; Path=/; HttpOnly; SameSite={}",
        session::COOKIE_NAME,
        if clear { String::new() } else { session_id.to_string() },
        config.session.same_site
    );
    if clear {
        cookie.push_str("; Max-Age=0");
    }
    if config.session.cookie_secure {
        cookie.push_str("; Secure");
    }
    cookie
}

fn with_set_cookie(res: Response, cookie: String) -> Response {
    let mut res = res;
    if let Ok(value) = cookie.parse() {
        res.headers_mut().append(SET_COOKIE, value);
    }
    res
}

/// Options response: the webauthn-rs challenge response (`publicKey`) plus
/// the ceremony id the client echoes back on verify.
fn options_response(challenge_response: serde_json::Value, ceremony_id: Uuid) -> Response {
    let mut body = challenge_response;
    if let Some(obj) = body.as_object_mut() {
        obj.insert("ceremonyId".to_string(), json!(ceremony_id.to_string()));
    }
    no_store(Json(body).into_response())
}

fn ip_of(state: &crate::AppState, peer: &ratelimit::PeerAddr, headers: &HeaderMap) -> String {
    ratelimit::client_ip(peer.0, headers, &state.config.security.trusted_proxy_cidrs)
}

fn context(state: &crate::AppState) -> anyhow::Result<WebauthnContext> {
    state
        .webauthn
        .clone()
        .ok_or_else(|| anyhow::anyhow!("auth not configured"))
}

// ------------------------------------------------------------------ handlers

#[derive(Deserialize)]
pub(crate) struct RegisterOptionsBody {
    token: String,
}

/// `POST /api/auth/webauthn/register/options` — enrollment ceremony start.
/// The single-use token is consumed here (first ceremony, Decision 8).
pub async fn register_options(
    State(state): State<crate::AppState>,
    peer: ratelimit::PeerAddr,
    headers: HeaderMap,
    Json(body): Json<RegisterOptionsBody>,
) -> Response {
    let ip = ip_of(&state, &peer, &headers);
    if !state.auth_limiter.allow(&format!("register-options|{ip}")) {
        return rate_limited();
    }
    let ctx = match context(&state) {
        Ok(c) => c,
        Err(_) => return json_error(StatusCode::SERVICE_UNAVAILABLE, "auth not configured"),
    };
    // Single-use enrollment token, consumed atomically at ceremony start.
    let user_id = match crate::auth::consume_enrollment_token(&state.pool, &body.token).await {
        Ok(id) => id,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    let login_row = sqlx::query_as::<_, (String,)>("SELECT login FROM users WHERE id = ?")
        .bind(&user_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let Some((login,)) = login_row else {
        return json_error(StatusCode::BAD_REQUEST, "invalid enrollment");
    };
    let unique_id = match Uuid::parse_str(&user_id) {
        Ok(u) => u,
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "invalid user id"),
    };
    // Exclude the user's existing credentials (no duplicate registration).
    let exclude = match load_passkeys(&state.pool, &user_id).await {
        Ok(keys) if !keys.is_empty() => Some(keys.iter().map(|k| k.cred_id().clone()).collect()),
        _ => None,
    };
    let result = ctx.webauthn.start_passkey_registration(unique_id, &login, &login, exclude);
    match result {
        Ok((ccr, reg_state)) => {
            let ceremony_id = ctx.ceremonies.insert(PendingCeremony::Registration {
                user_id: user_id.clone(),
                login: login.clone(),
                state: reg_state,
            });
            match serde_json::to_value(&ccr) {
                Ok(value) => options_response(value, ceremony_id),
                Err(_) => json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "options serialization failed",
                ),
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "registration options failed");
            json_error(StatusCode::BAD_REQUEST, "registration failed")
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RegisterVerifyBody {
    ceremony_id: Uuid,
    credential: RegisterPublicKeyCredential,
}

/// `POST /api/auth/webauthn/register/verify` — completes enrollment. On
/// success the credential is stored and a session is established (Decision
/// 8: "enrollment ends in a session").
pub async fn register_verify(
    State(state): State<crate::AppState>,
    peer: ratelimit::PeerAddr,
    headers: HeaderMap,
    Json(body): Json<RegisterVerifyBody>,
) -> Response {
    let ip = ip_of(&state, &peer, &headers);
    if !state.auth_limiter.allow(&format!("register-verify|{ip}")) {
        return rate_limited();
    }
    let ctx = match context(&state) {
        Ok(c) => c,
        Err(_) => return json_error(StatusCode::SERVICE_UNAVAILABLE, "auth not configured"),
    };
    let pending = match ctx.ceremonies.take(body.ceremony_id) {
        Some(PendingCeremony::Registration { user_id, login, state }) => (user_id, login, state),
        _ => return json_error(StatusCode::BAD_REQUEST, "invalid or expired ceremony"),
    };
    let (user_id, login, reg_state) = pending;
    let passkey = match ctx.webauthn.finish_passkey_registration(&body.credential, &reg_state) {
        Ok(p) => p,
        Err(err) => {
            tracing::info!(error = %err, "registration verification failed");
            return json_error(StatusCode::BAD_REQUEST, "registration failed");
        }
    };
    if let Err(err) = store_credential(&state.pool, &user_id, &passkey).await {
        tracing::error!(error = %err, "credential store failed");
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "credential storage failed",
        );
    }
    let session_id = match session::create_session(
        &state.pool,
        &user_id,
        state.config.session.lifetime_days,
        state.config.session.max_concurrent,
    )
    .await
    {
        Ok(id) => id,
        Err(err) => {
            tracing::error!(error = %err, "session creation failed after enrollment");
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "session creation failed",
            );
        }
    };
    tracing::info!(user_id, "passkey enrolled; session established");
    let res = no_store(Json(json!({ "ok": true, "login": login })).into_response());
    with_set_cookie(res, session_cookie(&session_id, &state.config, false))
}

#[derive(Deserialize)]
pub(crate) struct LoginOptionsBody {
    /// Remembered (or typed) login; missing/empty behaves as unknown.
    #[serde(default)]
    login: String,
}

/// `POST /api/auth/webauthn/login/options` — assertion ceremony scoped to
/// the login's credentials. Unknown logins, disabled accounts, and accounts
/// without credentials get an identically shaped dummy ceremony (no
/// enumeration, Decision 8).
pub async fn login_options(
    State(state): State<crate::AppState>,
    peer: ratelimit::PeerAddr,
    headers: HeaderMap,
    Json(body): Json<LoginOptionsBody>,
) -> Response {
    let ip = ip_of(&state, &peer, &headers);
    if !state
        .auth_limiter
        .allow(&format!("login-options|{ip}|{}", body.login))
    {
        return rate_limited();
    }
    let ctx = match context(&state) {
        Ok(c) => c,
        Err(_) => return json_error(StatusCode::SERVICE_UNAVAILABLE, "auth not configured"),
    };
    let user: Option<(String, String)> = sqlx::query_as(
        "SELECT id, login FROM users WHERE login = ? AND disabled_at IS NULL",
    )
    .bind(&body.login)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);

    let (user_id, login, passkeys) = match user {
        Some((user_id, login)) => {
            let keys = load_passkeys(&state.pool, &user_id).await.unwrap_or_default();
            (user_id, login, keys)
        }
        None => (String::new(), body.login.clone(), Vec::new()),
    };

    // No credentials (unknown login, disabled account, or unenrolled): run
    // the ceremony on an empty allow-list and mask the serialized options
    // with a random credential id, so the response shape is identical and
    // nothing enumerates (Decision 8). The empty state can never verify an
    // assertion.
    let masked = passkeys.is_empty();
    match ctx.webauthn.start_passkey_authentication(&passkeys) {
        Ok((rcr, auth_state)) => {
            let ceremony_id = ctx.ceremonies.insert(PendingCeremony::Login {
                user_id: user_id.clone(),
                login: login.clone(),
                state: auth_state,
            });
            match serde_json::to_value(&rcr) {
                Ok(mut value) => {
                    if masked {
                        mask_allow_credentials(&mut value);
                    }
                    options_response(value, ceremony_id)
                }
                Err(_) => json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "options serialization failed",
                ),
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "login options failed");
            json_error(StatusCode::BAD_REQUEST, "login failed")
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoginVerifyBody {
    ceremony_id: Uuid,
    credential: PublicKeyCredential,
}

/// `POST /api/auth/webauthn/login/verify` — assertion login. All failures
/// (unknown login, bad assertion, disabled account) return the same
/// indistinguishable error under the auth rate limit.
pub async fn login_verify(
    State(state): State<crate::AppState>,
    peer: ratelimit::PeerAddr,
    headers: HeaderMap,
    Json(body): Json<LoginVerifyBody>,
) -> Response {
    let ip = ip_of(&state, &peer, &headers);
    if !state.auth_limiter.allow(&format!("login-verify|{ip}")) {
        return rate_limited();
    }
    let ctx = match context(&state) {
        Ok(c) => c,
        Err(_) => return json_error(StatusCode::SERVICE_UNAVAILABLE, "auth not configured"),
    };
    let (user_id, login, auth_state) = match ctx.ceremonies.take(body.ceremony_id) {
        Some(PendingCeremony::Login {
            user_id,
            login,
            state,
        }) => (user_id, login, state),
        _ => return login_failed(),
    };
    // Unknown-login dummy ceremonies carry an empty user id: always fail.
    if user_id.is_empty() {
        return login_failed();
    }
    let result = match ctx.webauthn.finish_passkey_authentication(&body.credential, &auth_state) {
        Ok(r) => r,
        Err(err) => {
            tracing::info!(error = %err, "assertion verification failed");
            return login_failed();
        }
    };
    let _ = mark_credential_used(&state.pool, result.cred_id(), result.counter()).await;
    let session_id = match session::create_session(
        &state.pool,
        &user_id,
        state.config.session.lifetime_days,
        state.config.session.max_concurrent,
    )
    .await
    {
        Ok(id) => id,
        Err(_) => return login_failed(),
    };
    tracing::info!(user_id, "passkey login established a session");
    let res = no_store(Json(json!({ "ok": true, "login": login })).into_response());
    with_set_cookie(res, session_cookie(&session_id, &state.config, false))
}

/// Uniform login failure (Decision 8: indistinguishable errors).
fn login_failed() -> Response {
    json_error(StatusCode::UNAUTHORIZED, "login failed")
}

/// `POST /api/auth/admin/login/options` — three-factor admin ceremony.
/// Same non-enumeration dummy handling as user login.
pub async fn admin_login_options(
    State(state): State<crate::AppState>,
    peer: ratelimit::PeerAddr,
    headers: HeaderMap,
) -> Response {
    let ip = ip_of(&state, &peer, &headers);
    if !state
        .auth_limiter
        .allow(&format!("admin-login-options|{ip}"))
    {
        return rate_limited();
    }
    let ctx = match context(&state) {
        Ok(c) => c,
        Err(_) => return json_error(StatusCode::SERVICE_UNAVAILABLE, "auth not configured"),
    };
    let admin: Option<(String, String)> = sqlx::query_as(
        "SELECT id, login FROM users WHERE role = 'admin' AND disabled_at IS NULL LIMIT 1",
    )
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);

    let (user_id, login, passkeys) = match admin {
        Some((user_id, login)) => {
            let keys = load_passkeys(&state.pool, &user_id).await.unwrap_or_default();
            (user_id, login, keys)
        }
        None => (String::new(), String::new(), Vec::new()),
    };
    let masked = passkeys.is_empty();
    match ctx.webauthn.start_passkey_authentication(&passkeys) {
        Ok((rcr, auth_state)) => {
            let ceremony_id = ctx.ceremonies.insert(PendingCeremony::AdminLogin {
                user_id,
                login,
                state: auth_state,
            });
            match serde_json::to_value(&rcr) {
                Ok(mut value) => {
                    if masked {
                        mask_allow_credentials(&mut value);
                    }
                    options_response(value, ceremony_id)
                }
                Err(_) => json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "options serialization failed",
                ),
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "admin login options failed");
            json_error(StatusCode::BAD_REQUEST, "admin login failed")
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminVerifyBody {
    ceremony_id: Uuid,
    credential: PublicKeyCredential,
    password: String,
    totp: String,
}

/// `POST /api/auth/admin/login/verify` — three-factor admin login in a
/// single step: the WebAuthn assertion, password, and TOTP are submitted
/// together; the session is established only after all three verify
/// (Decision 8). Any missing/invalid factor fails uniformly.
pub async fn admin_login_verify(
    State(state): State<crate::AppState>,
    peer: ratelimit::PeerAddr,
    headers: HeaderMap,
    Json(body): Json<AdminVerifyBody>,
) -> Response {
    let ip = ip_of(&state, &peer, &headers);
    if !state
        .auth_limiter
        .allow(&format!("admin-login-verify|{ip}"))
    {
        return rate_limited();
    }
    let ctx = match context(&state) {
        Ok(c) => c,
        Err(_) => return json_error(StatusCode::SERVICE_UNAVAILABLE, "auth not configured"),
    };
    let (user_id, login, auth_state) = match ctx.ceremonies.take(body.ceremony_id) {
        Some(PendingCeremony::AdminLogin {
            user_id,
            login,
            state,
        }) => (user_id, login, state),
        _ => return admin_login_failed(),
    };
    if user_id.is_empty() {
        return admin_login_failed();
    }
    // Factor 1: passkey assertion.
    let result =
        match ctx.webauthn.finish_passkey_authentication(&body.credential, &auth_state) {
            Ok(r) => r,
            Err(err) => {
                tracing::info!(error = %err, "admin assertion verification failed");
                return admin_login_failed();
            }
        };
    // Factor 2: password.
    let pw_hash: Option<(String,)> = sqlx::query_as(
        "SELECT password_hash FROM user_passwords WHERE user_id = ?",
    )
    .bind(&user_id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let password_ok = match pw_hash {
        Some((hash,)) => crate::auth::verify_password(&body.password, &hash),
        None => false,
    };
    if !password_ok {
        return admin_login_failed();
    }
    // Factor 3: TOTP.
    let secret: Option<(String,)> =
        sqlx::query_as("SELECT secret FROM user_totp WHERE user_id = ?")
            .bind(&user_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
    let totp_ok = match secret {
        Some((secret,)) => crate::auth::verify_totp(
            &secret,
            &body.totp,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or_default(),
        ),
        None => false,
    };
    if !totp_ok {
        return admin_login_failed();
    }
    let _ =
        mark_credential_used(&state.pool, result.cred_id(), result.counter()).await;
    let session_id = match session::create_session(
        &state.pool,
        &user_id,
        state.config.session.lifetime_days,
        state.config.session.max_concurrent,
    )
    .await
    {
        Ok(id) => id,
        Err(_) => return admin_login_failed(),
    };
    tracing::info!(user_id, "three-factor admin login established a session");
    let res = no_store(Json(json!({ "ok": true, "login": login })).into_response());
    with_set_cookie(res, session_cookie(&session_id, &state.config, false))
}

fn admin_login_failed() -> Response {
    json_error(StatusCode::UNAUTHORIZED, "admin login failed")
}

/// `POST /api/auth/logout` — idempotent: drops the session behind the
/// cookie (if any) and clears the cookie.
pub async fn logout(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
) -> Response {
    if let Some(cookie) = session::parse_cookie(&headers, session::COOKIE_NAME) {
        let _ = sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(&cookie)
            .execute(&state.pool)
            .await;
    }
    let res = no_store(Json(json!({ "ok": true })).into_response());
    with_set_cookie(res, session_cookie("", &state.config, true))
}

/// `GET /api/me` — the authenticated user's identity (Decision 14).
pub async fn me(
    State(_state): State<crate::AppState>,
    session_user: crate::session::AuthUser,
) -> Response {
    let SessionUser { id, login, role } = session_user.0;
    no_store(
        Json(json!({ "login": login, "role": role, "userId": id })).into_response(),
    )
}

// -------------------------------------------------------------- enroll page

#[derive(Template)]
#[template(path = "enroll.html")]
struct EnrollPage;

/// `GET /enroll?token=...` — enrollment redemption page. The page itself
/// is static; its TS bundle consumes the token in the first ceremony.
pub async fn enroll_page() -> Response {
    match EnrollPage.render() {
        Ok(html) => no_store(Html(html).into_response()),
        Err(err) => {
            tracing::error!(%err, "enroll page render failed");
            no_store((StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response())
        }
    }
}

// ------------------------------------------------------------------- helpers

/// Replace a masked ceremony's `allowCredentials` with one random
/// credential id so unknown/disabled/unenrolled options responses are
/// shape-identical to real ones (no enumeration). The ceremony state stays
/// empty, so no assertion can ever verify.
fn mask_allow_credentials(value: &mut serde_json::Value) {
    let mut id = [0u8; 32];
    getrandom::fill(&mut id).expect("system RNG failure");
    if let Some(pk) = value.get_mut("publicKey").and_then(|v| v.as_object_mut()) {
        pk.insert(
            "allowCredentials".to_string(),
            json!([
                { "type": "public-key", "id": BASE64URL_NOPAD.encode(&id) }
            ]),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use p256::ecdsa::SigningKey;
    use tower::ServiceExt as _;
    use crate::testkit::{
        assertion_fixture, b64url_decode, challenge_from_options, ctx, ctx_with,
        post_json, registration_fixture, session_id_from_cookie, test_signing_key,
        Ctx, ORIGIN,
    };

    /// Enroll a passkey for `login` through the full ceremony; returns the
    /// user id, credential id, and signing key (for later assertions).
    async fn enroll_passkey(c: &Ctx, login: &str) -> (String, Vec<u8>, SigningKey) {
        let role = if login == "admin" { "admin" } else { "user" };
        let user_id = crate::auth::create_user(&c.pool, login, role).await.unwrap();
        let (token, _) = crate::auth::issue_enrollment_token(&c.pool, &user_id)
            .await
            .unwrap();
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/register/options",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "enroll options: {value}");
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);
        let key = test_signing_key();
        let (cred_id, credential) = registration_fixture(&challenge, &key);
        let (status, value, cookie) = post_json(
            &c.app,
            "/api/auth/webauthn/register/verify",
            json!({ "ceremonyId": ceremony_id, "credential": credential }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "enroll verify: {value}");
        assert!(cookie.is_some(), "enrollment ends in a session");
        (user_id, cred_id, key)
    }

    // ------------------------------------------------------------- tests

    #[tokio::test]
    async fn native_facet_origin_accepted_when_configured() {
        // Android Credential Manager stamps clientDataJSON.origin as
        // `android:apk-key-hash:<base64url(signing-cert SHA-256)>` — never
        // a web origin (W3C WebAuthn L3 §13.4.9 companion-native pattern;
        // android-app design D12). A configured facet origin is accepted;
        // without the config the same credential fails origin validation.
        const FACET: &str =
            "android:apk-key-hash:xDBtgkbZNoRja6W0HAEXfZ3x4AKEo-gssOXY7zaupb8";

        async fn enroll_with_facet(
            c: &Ctx,
            login: &str,
        ) -> (StatusCode, serde_json::Value, Option<String>) {
            let user_id = crate::auth::create_user(&c.pool, login, "user").await.unwrap();
            let (token, _) =
                crate::auth::issue_enrollment_token(&c.pool, &user_id).await.unwrap();
            let (status, value, _) = post_json(
                &c.app,
                "/api/auth/webauthn/register/options",
                json!({ "token": token }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "options: {value}");
            let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
            let challenge = challenge_from_options(&value);
            let key = test_signing_key();
            let (_cred_id, credential) = crate::testkit::registration_fixture_with_origin(
                &challenge, &key, FACET,
            );
            post_json(
                &c.app,
                "/api/auth/webauthn/register/verify",
                json!({ "ceremonyId": ceremony_id, "credential": credential }),
            )
            .await
        }

        // Pre-fix behavior: the facet origin is rejected.
        let plain = ctx().await;
        let (status, value, cookie) = enroll_with_facet(&plain, "lee").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(value["error"], json!("registration failed"));
        assert!(cookie.is_none());

        // With the facet origin configured: the ceremony completes and ends
        // in a session (same trust statement as hosting the DAL file).
        let configured = crate::testkit::ctx_custom(|config| {
            config.webauthn.as_mut().unwrap().native_origins = vec![FACET.into()];
        })
        .await;
        let (status, value, cookie) = enroll_with_facet(&configured, "lee").await;
        assert_eq!(status, StatusCode::OK, "enroll with facet origin: {value}");
        assert!(cookie.is_some(), "enrollment ends in a session");
    }

    #[test]
    fn native_key_hash_expands_to_facet_origin() {
        let hash = "C4:30:6D:82:46:D9:36:84:63:6B:A5:B4:1C:01:17:7D:9D:F1:E0:02:84:A3:E8:2C:B0:E5:D8:EF:36:AE:A5:BF";
        let facet = "android:apk-key-hash:xDBtgkbZNoRja6W0HAEXfZ3x4AKEo-gssOXY7zaupb8";
        assert_eq!(
            super::facet_origin_for_key_hash(hash).unwrap(),
            Url::parse(facet).unwrap()
        );
        // bare hex (no colons) is the same hash
        assert_eq!(
            super::facet_origin_for_key_hash(&hash.replace(':', "")).unwrap(),
            Url::parse(facet).unwrap()
        );
        // fail-fast on malformed hashes: a mistyped entry must never
        // silently configure a trust line that never matches
        assert!(super::facet_origin_for_key_hash("C4:30").is_err());
        assert!(super::facet_origin_for_key_hash("zz:zz").is_err());
    }

    #[tokio::test]
    async fn native_key_hash_list_configures_facet_acceptance() {
        // Hash spelling: paste keytool/assetlinks values, several keys
        // as several hashes. The debug-key hash configures acceptance
        // of the facet its builds stamp.
        let c = crate::testkit::ctx_custom(|config| {
            config.webauthn.as_mut().unwrap().native_key_hashes = vec![
                "C4:30:6D:82:46:D9:36:84:63:6B:A5:B4:1C:01:17:7D:9D:F1:E0:02:84:A3:E8:2C:B0:E5:D8:EF:36:AE:A5:BF"
                    .into(),
            ];
        })
        .await;
        let user_id = crate::auth::create_user(&c.pool, "lee", "user").await.unwrap();
        let (token, _) =
            crate::auth::issue_enrollment_token(&c.pool, &user_id).await.unwrap();
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/register/options",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "options: {value}");
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);
        let key = test_signing_key();
        let (_cred_id, credential) = crate::testkit::registration_fixture_with_origin(
            &challenge,
            &key,
            "android:apk-key-hash:xDBtgkbZNoRja6W0HAEXfZ3x4AKEo-gssOXY7zaupb8",
        );
        let (status, value, cookie) = post_json(
            &c.app,
            "/api/auth/webauthn/register/verify",
            json!({ "ceremonyId": ceremony_id, "credential": credential }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "enroll via hash-spelled config: {value}"
        );
        assert!(cookie.is_some(), "enrollment ends in a session");
    }

    #[tokio::test]
    async fn enrollment_ceremony_stores_credential_single_use_token_session() {
        let c = ctx().await;
        let user_id = crate::auth::create_user(&c.pool, "lee", "user").await.unwrap();
        let (token, _) = crate::auth::issue_enrollment_token(&c.pool, &user_id)
            .await
            .unwrap();

        // Options: 200 with ceremonyId + publicKey options.
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/register/options",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(value["publicKey"]["user"]["name"].is_string());
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);

        // Verify: credential stored, session established.
        let key = test_signing_key();
        let (cred_id, credential) = registration_fixture(&challenge, &key);
        let (status, value, cookie) = post_json(
            &c.app,
            "/api/auth/webauthn/register/verify",
            json!({ "ceremonyId": ceremony_id, "credential": credential }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "verify: {value}");
        assert_eq!(value["ok"], json!(true));
        assert_eq!(value["login"], json!("lee"));
        let cookie = cookie.expect("session cookie");
        let session_id = session_id_from_cookie(&cookie);
        assert!(session_id.len() > 20);
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Lax"));
        assert!(cookie.contains("Secure"));

        let count: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM webauthn_credentials WHERE user_id = ? AND credential_id = ?",
        )
        .bind(&user_id)
        .bind(cred_id.clone())
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(count.0, 1);

        // Session is usable.
        let user = crate::session::validate_session(&c.pool, &session_id, 30)
            .await
            .expect("session valid");
        assert_eq!(user.login, "lee");

        // Token is single-use: a second ceremony with it is rejected.
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/register/options",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "single use: {value}");
    }

    #[tokio::test]
    async fn enrollment_rejects_invalid_credential_and_token() {
        let c = ctx().await;
        let user_id = crate::auth::create_user(&c.pool, "lee", "user").await.unwrap();
        let (token, _) = crate::auth::issue_enrollment_token(&c.pool, &user_id)
            .await
            .unwrap();
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/register/options",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();

        // Garbage credential: rejected (axum Json rejection), no session.
        let (status, _, cookie) = post_json(
            &c.app,
            "/api/auth/webauthn/register/verify",
            json!({ "ceremonyId": ceremony_id, "credential": { "id": "x" } }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(cookie.is_none());

        // Wrong token rejected.
        let (status, _, _) = post_json(
            &c.app,
            "/api/auth/webauthn/register/options",
            json!({ "token": "bogus-token" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn passkey_login_establishes_session_and_updates_counter() {
        let c = ctx().await;
        let (_user_id, cred_id, key) = enroll_passkey(&c, "lee").await;

        // First login: counter 1 (> stored 0).
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/options",
            json!({ "login": "lee" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // Real user: allowCredentials scoped to the stored credential.
        let allow = value["publicKey"]["allowCredentials"].as_array().unwrap();
        assert_eq!(allow.len(), 1);
        assert_eq!(
            b64url_decode(allow[0]["id"].as_str().unwrap()),
            cred_id,
            "allow-list scoped to the user's credentials"
        );
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);
        let credential = assertion_fixture(&challenge, &cred_id, &key, 1);
        let (status, value, cookie) = post_json(
            &c.app,
            "/api/auth/webauthn/login/verify",
            json!({ "ceremonyId": ceremony_id, "credential": credential }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "login: {value}");
        assert_eq!(value["login"], json!("lee"));
        let cookie = cookie.expect("session cookie");
        let session_id = session_id_from_cookie(&cookie);
        assert!(
            crate::session::validate_session(&c.pool, &session_id, 30)
                .await
                .is_some()
        );

        // sign_count updated (authoritative column).
        let sc: (i64,) = sqlx::query_as(
            "SELECT sign_count FROM webauthn_credentials WHERE credential_id = ?",
        )
        .bind(cred_id.clone())
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(sc.0, 1);

        // Second login with a STALE counter (1 again) is rejected —
        // clone signal under require_valid_counter_value.
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/options",
            json!({ "login": "lee" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ceremony_id2 = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge2 = challenge_from_options(&value);
        let stale = assertion_fixture(&challenge2, &cred_id, &key, 1);
        let (status, _, cookie) = post_json(
            &c.app,
            "/api/auth/webauthn/login/verify",
            json!({ "ceremonyId": ceremony_id2, "credential": stale }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(cookie.is_none());

        // Ceremonies are single-use: replay the consumed id.
        let (status, _, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/verify",
            json!({ "ceremonyId": ceremony_id2, "credential": stale }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn login_failures_are_indistinguishable_and_non_enumerating() {
        let c = ctx().await;
        let (_user_id, cred_id, key) = enroll_passkey(&c, "lee").await;

        // Unknown login: options still 200 with a masked (random) credential.
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/options",
            json!({ "login": "nobody" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let allow = value["publicKey"]["allowCredentials"].as_array().unwrap();
        assert_eq!(allow.len(), 1, "masked options keep the real shape");
        assert_ne!(b64url_decode(allow[0]["id"].as_str().unwrap()), cred_id);

        // A well-formed assertion for the masked id still fails uniformly.
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);
        let bogus_id = b64url_decode(allow[0]["id"].as_str().unwrap());
        let credential = assertion_fixture(&challenge, &bogus_id, &key, 1);
        let (status, value2, cookie) = post_json(
            &c.app,
            "/api/auth/webauthn/login/verify",
            json!({ "ceremonyId": ceremony_id, "credential": credential }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(value2["error"], json!("login failed"));
        assert!(cookie.is_none());

        // Disabled account: identical shape + identical failure.
        crate::auth::set_disabled(&c.pool, "lee", true).await.unwrap();
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/options",
            json!({ "login": "lee" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let allow = value["publicKey"]["allowCredentials"].as_array().unwrap();
        assert_eq!(allow.len(), 1, "disabled account is masked");
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);
        let credential = assertion_fixture(&challenge, &cred_id, &key, 2);
        let (status, value2, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/verify",
            json!({ "ceremonyId": ceremony_id, "credential": credential }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(value2["error"], json!("login failed"));

        // Re-enabled, bad signature: same uniform error.
        crate::auth::set_disabled(&c.pool, "lee", false).await.unwrap();
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/options",
            json!({ "login": "lee" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);
        let mut credential = assertion_fixture(&challenge, &cred_id, &key, 3);
        credential["response"]["signature"] =
            json!(BASE64URL_NOPAD.encode(&[0u8; 70]));
        let (status, value2, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/verify",
            json!({ "ceremonyId": ceremony_id, "credential": credential }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(value2["error"], json!("login failed"));
    }

    #[tokio::test]
    async fn admin_web_issues_enrollment_token_with_qr_image() {
        let c = ctx().await;
        let (admin_id, cred_id, key) = enroll_passkey(&c, "admin").await;
        let hash = crate::auth::hash_password("s3cret").unwrap();
        sqlx::query(
            "INSERT INTO user_passwords (user_id, password_hash, updated_at) VALUES (?, ?, 0)",
        )
        .bind(&admin_id)
        .bind(&hash)
        .execute(&c.pool)
        .await
        .unwrap();
        let secret = crate::auth::generate_totp_secret();
        sqlx::query("INSERT INTO user_totp (user_id, secret, updated_at) VALUES (?, ?, 0)")
            .bind(&admin_id)
            .bind(&secret)
            .execute(&c.pool)
            .await
            .unwrap();
        let (status, _, cookie) = admin_login(
            &c,
            "s3cret",
            &crate::auth::totp_code(&secret, crate::auth::now_ms_public()).unwrap(),
            &key,
            &cred_id,
            1,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let admin_cookie = session_id_from_cookie(cookie.as_ref().unwrap());

        // Unauthenticated issuance is rejected.
        let (status, _, _) = crate::testkit::post_json(
            &c.app,
            "/api/admin/enrollment/issue",
            json!({ "login": "admin" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // An authenticated admin issues for a known login: url + SVG QR.
        crate::auth::create_user(&c.pool, "lee", "user").await.unwrap();
        let (status, value) = crate::testkit::post_json_cookie(
            &c.app,
            "/api/admin/enrollment/issue",
            &admin_cookie,
            json!({ "login": "lee" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "issue: {value}");
        assert_eq!(value["login"], json!("lee"));
        let url = value["url"].as_str().unwrap();
        assert!(url.contains("/enroll?token="), "url: {url}");
        let svg = value["svg"].as_str().unwrap();
        assert!(svg.starts_with("<svg"), "svg: {svg}");

        // Unknown login: 404.
        let (status, _) = crate::testkit::post_json_cookie(
            &c.app,
            "/api/admin/enrollment/issue",
            &admin_cookie,
            json!({ "login": "nobody" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // The page renders for the admin session.
        let (status, _, bytes) = crate::testkit::request(
            &c.app,
            "GET",
            "/admin/enrollment",
            Some(&admin_cookie),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8_lossy(&bytes).contains("Enrollment tokens"));
    }

    #[tokio::test]
    async fn admin_three_factor_login_single_step() {
        let c = ctx().await;
        let (admin_id, cred_id, key) = enroll_passkey(&c, "admin").await;
        // Password + TOTP factors (passkey already enrolled above).
        let hash = crate::auth::hash_password("s3cret").unwrap();
        sqlx::query(
            "INSERT INTO user_passwords (user_id, password_hash, updated_at) VALUES (?, ?, 0)",
        )
        .bind(&admin_id)
        .bind(&hash)
        .execute(&c.pool)
        .await
        .unwrap();
        let secret = crate::auth::generate_totp_secret();
        sqlx::query("INSERT INTO user_totp (user_id, secret, updated_at) VALUES (?, ?, 0)")
            .bind(&admin_id)
            .bind(&secret)
            .execute(&c.pool)
            .await
            .unwrap();
        let totp = |bump: u32| {
            crate::auth::totp_code(
                &secret,
                crate::auth::now_ms_public() + i64::from(bump) * 30_000,
            )
            .unwrap()
        };

        // Counter must advance per assertion for the same credential
        // (require_valid_counter_value rejects stale counters).
        let mut counter = 1u32;

        // All three factors: session established.
        let (status, value, cookie) =
            admin_login(&c, "s3cret", &totp(0), &key, &cred_id, counter).await;
        counter += 1;
        assert_eq!(status, StatusCode::OK, "admin login: {value}");
        let session_id = session_id_from_cookie(cookie.as_ref().unwrap());
        let user = crate::session::validate_session(&c.pool, &session_id, 30)
            .await
            .expect("admin session");
        assert_eq!(user.role, "admin");

        // Wrong password: rejected, no session.
        let (status, value, cookie) =
            admin_login(&c, "wrong", &totp(1), &key, &cred_id, counter).await;
        counter += 1;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(value["error"], json!("admin login failed"));
        assert!(cookie.is_none());

        // Wrong TOTP: rejected.
        let (status, _, cookie) = admin_login(&c, "s3cret", "000000", &key, &cred_id, counter).await;
        counter += 1;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(cookie.is_none());

        // Missing password factor (empty): rejected — no subset grants access.
        let (status, _, cookie) = admin_login(&c, "", &totp(2), &key, &cred_id, counter).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(cookie.is_none());
    }

    async fn admin_login(
        c: &Ctx,
        password: &str,
        totp_code: &str,
        key: &SigningKey,
        cred_id: &[u8],
        counter: u32,
    ) -> (StatusCode, serde_json::Value, Option<String>) {
        let (status, value, _) =
            post_json(&c.app, "/api/auth/admin/login/options", json!({})).await;
        assert_eq!(status, StatusCode::OK, "admin options: {value}");
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);
        let credential = assertion_fixture(&challenge, cred_id, key, counter);
        post_json(
            &c.app,
            "/api/auth/admin/login/verify",
            json!({
                "ceremonyId": ceremony_id,
                "credential": credential,
                "password": password,
                "totp": totp_code,
            }),
        )
        .await
    }

    #[tokio::test]
    async fn logout_deletes_session_and_clears_cookie() {
        let c = ctx().await;
        enroll_passkey(&c, "lee").await;
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/options",
            json!({ "login": "lee" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);
        let key = test_signing_key();
        // Re-derive the credential id from the DB (enroll helper's key matches).
        let cred_row: (Vec<u8>,) = sqlx::query_as("SELECT credential_id FROM webauthn_credentials")
            .fetch_one(&c.pool)
            .await
            .unwrap();
        let credential = assertion_fixture(&challenge, &cred_row.0, &key, 1);
        let (_, _, cookie) = post_json(
            &c.app,
            "/api/auth/webauthn/login/verify",
            json!({ "ceremonyId": ceremony_id, "credential": credential }),
        )
        .await;
        let session_id = session_id_from_cookie(cookie.unwrap().as_str());

        // Logout with the session cookie.
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/logout")
            .header("cookie", format!("locast_session={session_id}"))
            .body(Body::empty())
            .unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let set_cookie = res
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(set_cookie.contains("Max-Age=0"), "cookie cleared: {set_cookie}");

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sessions WHERE id = ?")
            .bind(&session_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0, "session row deleted");
        assert!(
            crate::session::validate_session(&c.pool, &session_id, 30)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn me_returns_identity_and_requires_auth() {
        let c = ctx().await;
        enroll_passkey(&c, "lee").await;
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/options",
            json!({ "login": "lee" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);
        let cred_row: (Vec<u8>,) = sqlx::query_as("SELECT credential_id FROM webauthn_credentials")
            .fetch_one(&c.pool)
            .await
            .unwrap();
        let credential = assertion_fixture(&challenge, &cred_row.0, &test_signing_key(), 1);
        let (_, _, cookie) = post_json(
            &c.app,
            "/api/auth/webauthn/login/verify",
            json!({ "ceremonyId": ceremony_id, "credential": credential }),
        )
        .await;
        let session_id = session_id_from_cookie(cookie.unwrap().as_str());

        let req = Request::builder()
            .method("GET")
            .uri("/api/me")
            .header("cookie", format!("locast_session={session_id}"))
            .body(Body::empty())
            .unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["login"], json!("lee"));
        assert_eq!(value["role"], json!("user"));

        // Unauthenticated → 401.
        let req = Request::builder()
            .method("GET")
            .uri("/api/me")
            .body(Body::empty())
            .unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn auth_rate_limit_triggers() {
        // Default auth rate: 10/min per IP+login.
        let c = ctx_with(10).await;
        for i in 0..10 {
            let (status, _, _) = post_json(
                &c.app,
                "/api/auth/webauthn/login/options",
                json!({ "login": "nobody" }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "call {i} within limit");
        }
        let (status, _, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/options",
            json!({ "login": "nobody" }),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "11th call blocked");
    }

    #[tokio::test]
    async fn origin_check_on_state_changing_requests() {
        let c = ctx().await;
        // Evil origin → 403.
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/webauthn/login/options")
            .header("content-type", "application/json")
            .header("origin", "https://evil.example")
            .body(Body::from(json!({ "login": "x" }).to_string()))
            .unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // Pinned origin (webauthn.origins) → passes the check.
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/webauthn/login/options")
            .header("content-type", "application/json")
            .header("origin", ORIGIN)
            .body(Body::from(json!({ "login": "x" }).to_string()))
            .unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // No Origin/Referer (non-browser client) → passes (SameSite=Lax
        // cookies already block cross-site form posts).
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/webauthn/login/options")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "login": "x" }).to_string()))
            .unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // GET requests are never origin-checked.
        let req = Request::builder()
            .method("GET")
            .uri("/enroll")
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn enroll_page_renders() {
        let c = ctx().await;
        let req = Request::builder()
            .method("GET")
            .uri("/enroll?token=abc")
            .body(Body::empty())
            .unwrap();
        let res = c.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("passkey enrollment"));
        assert!(text.contains("/static/enroll.js"));
    }

    #[tokio::test]
    async fn degraded_mode_auth_endpoints_return_503() {
        let dir = std::env::temp_dir().join(format!("locast-wa-deg-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("d.db").to_str().unwrap())
            .await
            .unwrap();
        let state = crate::AppState {
            pool,
            roots: vec![],
            config: crate::config::Config::default(),
            local_roots: vec![],
            webauthn: None,
            auth_limiter: Arc::new(crate::ratelimit::RateLimiter::new(100, 60)),
            stream_limiter: Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            import_limiter: std::sync::Arc::new(crate::ratelimit::RateLimiter::new(10_000, 60)),
            stream_cache: Arc::new(
                crate::stream::StreamCache::new(&dir.join("cache"), 64 * 1024 * 1024, 2, "opus", "ogg", 600)
                    .unwrap(),
            ),
        };
        let app = crate::router(state);
        let (status, _, _) = post_json(
            &app,
            "/api/auth/webauthn/login/options",
            json!({ "login": "x" }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }





}
