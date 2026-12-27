//! Session handling (design.md Decision 8): opaque server-side sessions in the
//! `sessions` table behind an HttpOnly cookie. The full login ceremonies
//! (WebAuthn passkey for users, three-factor for admin) land with task 3.2;
//! this module provides the session lifecycle and request authentication used
//! by the authenticated views/endpoints built before the login UI (task 2.4),
//! plus the server-local `locast session create` bridge.
//!
//! Security notes (Decision 9): session cookies are `Secure` + `HttpOnly` +
//! `SameSite=Lax` (flags applied where cookies are set — login flows and the
//! CLI bridge print the value for manual use until task 3.2); every request
//! re-checks the user row so disabling an account or revoking passkeys takes
//! effect immediately, not only at next login.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::FromRequestParts,
    http::{header::CACHE_CONTROL, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use data_encoding::BASE64URL_NOPAD;
// OS entropy: getrandom (rand_core 0.10 dropped OsRng).
use sqlx::SqlitePool;

/// Name of the session cookie carrying the opaque session id.
pub const COOKIE_NAME: &str = "locast_session";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Authenticated user attached to a request by the extractors below.
#[derive(Debug, Clone)]
pub struct SessionUser {
    pub id: String,
    pub login: String,
    pub role: String,
}

impl SessionUser {
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
}

/// Create a session for `user_id` with a sliding lifetime of `lifetime_days`.
/// Disabled accounts are rejected (Decision 8: no session for disabled users).
/// Oldest sessions beyond `max_concurrent` are evicted (Decision 8: at most
/// `max_concurrent` concurrent sessions per user, oldest evicted beyond cap).
pub async fn create_session(
    pool: &SqlitePool,
    user_id: &str,
    lifetime_days: u64,
    max_concurrent: usize,
) -> anyhow::Result<String> {
    let row: Option<(String, Option<i64>)> =
        sqlx::query_as("SELECT id, disabled_at FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    let Some((_, disabled_at)) = row else {
        anyhow::bail!("unknown user {user_id}");
    };
    if disabled_at.is_some() {
        anyhow::bail!("account disabled");
    }
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("system RNG failure");
    let id = BASE64URL_NOPAD.encode(&bytes);
    let now = now_ms();
    let expires = now + (lifetime_days.max(1) as i64) * 86_400_000;
    sqlx::query(
        "INSERT INTO sessions (id, user_id, created_at, expires_at, last_seen_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(now)
    .bind(expires)
    .bind(now)
    .execute(pool)
    .await?;
    // Evict the oldest sessions beyond the configured cap.
    let cap = max_concurrent.max(1) as i64;
    sqlx::query(
        "DELETE FROM sessions WHERE user_id = ? AND id NOT IN ( \
            SELECT id FROM sessions WHERE user_id = ? \
            ORDER BY created_at DESC, rowid DESC LIMIT ?)",
    )
    .bind(user_id)
    .bind(user_id)
    .bind(cap)
    .execute(pool)
    .await?;
    Ok(id)
}

/// Validate a session cookie value: the session must be unexpired, the user
/// must exist and not be disabled (immediate revocation, Decision 8). Active
/// sessions slide: `last_seen_at` is refreshed and expiry extended when less
/// than half the lifetime remains. Returns `None` for anything invalid.
pub async fn validate_session(
    pool: &SqlitePool,
    cookie_value: &str,
    lifetime_days: u64,
) -> Option<SessionUser> {
    let row = sqlx::query_as::<_, (String, String, String, String, Option<i64>, i64)>(
        "SELECT s.id, u.id, u.login, u.role, u.disabled_at, s.expires_at \
         FROM sessions s JOIN users u ON u.id = s.user_id WHERE s.id = ?",
    )
    .bind(cookie_value)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()?;
    let (_session_id, user_id, login, role, disabled_at, expires_at) = row;
    if disabled_at.is_some() || expires_at <= now_ms() {
        return None;
    }
    let now = now_ms();
    let lifetime_ms = (lifetime_days.max(1) as i64) * 86_400_000;
    // Sliding renewal: extend when within the second half of the lifetime.
    if expires_at - now < lifetime_ms / 2 {
        let _ = sqlx::query("UPDATE sessions SET expires_at = ? WHERE id = ?")
            .bind(now + lifetime_ms)
            .bind(cookie_value)
            .execute(pool)
            .await;
    }
    let _ = sqlx::query("UPDATE sessions SET last_seen_at = ? WHERE id = ?")
        .bind(now)
        .bind(cookie_value)
        .execute(pool)
        .await;
    Some(SessionUser {
        id: user_id,
        login,
        role,
    })
}

/// Parse one cookie value out of a `Cookie` request header.
pub fn parse_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    for value in headers.get_all(axum::http::header::COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        for part in raw.split(';') {
            let part = part.trim();
            if let Some(rest) = part.strip_prefix(&prefix) {
                let trimmed = rest.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

/// Auth responses are `no-store` (Decision 9): authenticated surfaces must
/// never be cached by a proxy/CDN.
fn auth_rejection(status: StatusCode, message: &str) -> Response {
    let mut res = (status, message.to_string()).into_response();
    res.headers_mut()
        .insert(CACHE_CONTROL, "no-store".parse().unwrap());
    res
}

/// Extractor: any authenticated user. Rejects with 401 + `no-store`.
pub struct AuthUser(pub SessionUser);

impl FromRequestParts<crate::AppState> for AuthUser {
    type Rejection = Response;

    fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &crate::AppState,
    ) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        async move {
            let cookie = parse_cookie(&parts.headers, COOKIE_NAME).ok_or_else(|| {
                auth_rejection(StatusCode::UNAUTHORIZED, "authentication required")
            })?;
            match validate_session(&state.pool, &cookie, state.config.session.lifetime_days).await {
                Some(user) => Ok(AuthUser(user)),
                None => Err(auth_rejection(
                    StatusCode::UNAUTHORIZED,
                    "authentication required",
                )),
            }
        }
    }
}

/// Extractor: authenticated admin (admin role only) with all three admin
/// factors enrolled (password + TOTP + passkey, design.md Decision 8: admin
/// web access is enabled only after all three). Rejects with 403 + `no-store`
/// for authenticated non-admins or factor-incomplete admins, 401 otherwise.
pub struct AdminUser(pub SessionUser);

impl FromRequestParts<crate::AppState> for AdminUser {
    type Rejection = Response;

    fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &crate::AppState,
    ) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        async move {
            let cookie = parse_cookie(&parts.headers, COOKIE_NAME).ok_or_else(|| {
                auth_rejection(StatusCode::UNAUTHORIZED, "authentication required")
            })?;
            match validate_session(&state.pool, &cookie, state.config.session.lifetime_days).await
            {
                Some(user) if user.is_admin() => {
                    if crate::auth::admin_factors_complete(&state.pool, &user.id)
                        .await
                        .unwrap_or(false)
                    {
                        Ok(AdminUser(user))
                    } else {
                        Err(auth_rejection(
                            StatusCode::FORBIDDEN,
                            "admin factors incomplete: password, TOTP, and passkey are required",
                        ))
                    }
                }
                Some(_) => Err(auth_rejection(
                    StatusCode::FORBIDDEN,
                    "admin role required",
                )),
                None => Err(auth_rejection(
                    StatusCode::UNAUTHORIZED,
                    "authentication required",
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> SqlitePool {
        let dir = std::env::temp_dir().join(format!("locast-session-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::db::connect(dir.join("s.db").to_str().unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn session_lifecycle_disabled_and_expiry() {
        let pool = test_pool().await;
        let user = crate::auth::create_user(&pool, "listener", "user").await.unwrap();

        // Unknown user rejected; disabled user rejected.
        assert!(create_session(&pool, "nope", 30, 5).await.is_err());
        let other = crate::auth::create_user(&pool, "temp", "user").await.unwrap();
        crate::auth::set_disabled(&pool, "temp", true).await.unwrap();
        assert!(create_session(&pool, &other, 30, 5).await.is_err());

        let id = create_session(&pool, &user, 30, 5).await.unwrap();
        let u = validate_session(&pool, &id, 30).await.expect("valid");
        assert_eq!(u.login, "listener");
        assert_eq!(u.role, "user");

        // Disabling revokes existing sessions immediately (Decision 8).
        crate::auth::set_disabled(&pool, "listener", true).await.unwrap();
        assert!(validate_session(&pool, &id, 30).await.is_none());

        // Expired session rejected; unknown/garbage rejected.
        let other_user = crate::auth::create_user(&pool, "expiry-guy", "user").await.unwrap();
        let id2 = create_session(&pool, &other_user, 30, 5).await.unwrap();
        sqlx::query("UPDATE sessions SET expires_at = ? WHERE id = ?")
            .bind(now_ms() - 1)
            .bind(&id2)
            .execute(&pool)
            .await
            .unwrap();
        assert!(validate_session(&pool, &id2, 30).await.is_none());
        assert!(validate_session(&pool, "garbage", 30).await.is_none());
    }

    #[tokio::test]
    async fn session_cap_evicts_oldest() {
        let pool = test_pool().await;
        let user = crate::auth::create_user(&pool, "multi-device", "user").await.unwrap();
        let mut ids = Vec::new();
        for _ in 0..7 {
            let id = create_session(&pool, &user, 30, 5).await.unwrap();
            // Distinct created_at so eviction order is deterministic.
            sqlx::query("UPDATE sessions SET created_at = created_at + 1 WHERE id = ?")
                .bind(&id)
                .execute(&pool)
                .await
                .unwrap();
            ids.push(id);
        }
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM sessions WHERE user_id = ?")
                .bind(&user)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count.0, 5, "cap enforced");
        // Oldest evicted, newest kept.
        assert!(validate_session(&pool, &ids[0], 30).await.is_none());
        assert!(validate_session(&pool, &ids[6], 30).await.is_some());
    }

    #[tokio::test]
    async fn sliding_renewal_extends_expiry() {
        let pool = test_pool().await;
        let user = crate::auth::create_user(&pool, "slider", "user").await.unwrap();
        let id = create_session(&pool, &user, 30, 5).await.unwrap();
        // Near expiry: within the second half of the lifetime.
        sqlx::query("UPDATE sessions SET expires_at = ? WHERE id = ?")
            .bind(now_ms() + 60_000)
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(validate_session(&pool, &id, 30).await.is_some());
        let expires: (i64,) = sqlx::query_as("SELECT expires_at FROM sessions WHERE id = ?")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            expires.0 > now_ms() + 29 * 86_400_000,
            "expiry should slide forward"
        );
    }

    #[test]
    fn cookie_parsing() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            "other=1; locast_session=abc123; x=2".parse().unwrap(),
        );
        assert_eq!(
            parse_cookie(&headers, COOKIE_NAME).as_deref(),
            Some("abc123")
        );
        assert_eq!(parse_cookie(&headers, "missing"), None);
        headers.insert(axum::http::header::COOKIE, "locast_session=".parse().unwrap());
        assert_eq!(parse_cookie(&headers, COOKIE_NAME), None);
    }
}