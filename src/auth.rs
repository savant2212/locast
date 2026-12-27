//! Authentication primitives (design.md Decision 8): argon2 password hashing,
//! TOTP secrets/codes, single-use expiring enrollment tokens, user lifecycle,
//! and admin bootstrap state. WebAuthn ceremonies live in `crate::webauthn`;
//! session handling in `crate::session`.

use std::time::{SystemTime, UNIX_EPOCH};

use argon2::{password_hash, Argon2, PasswordHasher, PasswordVerifier};
use data_encoding::{BASE32_NOPAD, BASE64URL_NOPAD, HEXLOWER};
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use sqlx::SqlitePool;
use uuid::Uuid;

type HmacSha1 = Hmac<Sha1>;

const TOKEN_TTL_SECS: i64 = 24 * 3600;
const TOTP_STEP_SECS: i64 = 30;
const TOTP_DIGITS: u32 = 6;
const TOTP_WINDOW: i64 = 1;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Epoch-millis helper for other modules (credential timestamps).
pub fn now_ms_public() -> i64 {
    now_ms()
}

// ---------------------------------------------------------------- passwords

pub fn hash_password(password: &str) -> anyhow::Result<String> {
    // password-hash 0.6: salts are raw bytes from the system RNG (no
    // SaltString); hashing takes the salt slice and returns a PHC hash.
    let salt = password_hash::generate_salt();
    let hash = Argon2::default()
        .hash_password_with_salt(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("argon2 hash: {e}"))?;
    Ok(hash.to_string())
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    // argon2 0.6: PasswordVerifier<str> parses the PHC hash directly.
    Argon2::default()
        .verify_password(password.as_bytes(), hash)
        .is_ok()
}

// ---------------------------------------------------------------------- totp

/// Random base32 secret for TOTP enrolment.
pub fn generate_totp_secret() -> String {
    let mut bytes = [0u8; 20];
    getrandom::fill(&mut bytes).expect("system RNG failure");
    BASE32_NOPAD.encode(&bytes)
}

pub fn totp_uri(secret: &str, account: &str, issuer: &str) -> String {
    format!("otpauth://totp/{issuer}:{account}?secret={secret}&issuer={issuer}")
}

fn hotp(secret: &str, counter: i64) -> anyhow::Result<String> {
    let key = BASE32_NOPAD
        .decode(secret.as_bytes())
        .map_err(|e| anyhow::anyhow!("base32 secret: {e}"))?;
    let mut mac = HmacSha1::new_from_slice(&key)
        .map_err(|e| anyhow::anyhow!("hmac: {e}"))?;
    mac.update(&counter.to_be_bytes());
    let out = mac.finalize().into_bytes();
    let offset = (out[19] & 0x0f) as usize;
    let code = ((u32::from(out[offset]) & 0x7f) << 24)
        | ((u32::from(out[offset + 1]) & 0xff) << 16)
        | ((u32::from(out[offset + 2]) & 0xff) << 8)
        | u32::from(out[offset + 3]);
    Ok(format!("{:0width$}", code % 10u32.pow(TOTP_DIGITS), width = TOTP_DIGITS as usize))
}

pub fn totp_code(secret: &str, at_ms: i64) -> anyhow::Result<String> {
    let counter = at_ms.div_euclid(TOTP_STEP_SECS * 1000);
    hotp(secret, counter)
}

pub fn verify_totp(secret: &str, code: &str, at_ms: i64) -> bool {
    let counter = at_ms.div_euclid(TOTP_STEP_SECS * 1000);
    (-TOTP_WINDOW..=TOTP_WINDOW).any(|offset| {
        hotp(secret, counter + offset)
            .map(|c| c == code)
            .unwrap_or(false)
    })
}

// ------------------------------------------------------- enrollment tokens

/// Issue a single-use, time-limited enrollment token bound to `user_id`.
/// Returns (plaintext token, expires_at_ms). Only the SHA-256 hash is stored.
pub async fn issue_enrollment_token(
    pool: &SqlitePool,
    user_id: &str,
) -> anyhow::Result<(String, i64)> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("system RNG failure");
    let token = BASE64URL_NOPAD.encode(&bytes);
    let hash = sha256_hex(token.as_bytes());
    let expires = now_ms() + TOKEN_TTL_SECS * 1000;
    sqlx::query(
        "INSERT INTO enrollment_tokens (id, user_id, token_hash, expires_at, created_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(user_id)
    .bind(hash)
    .bind(expires)
    .bind(now_ms())
    .execute(pool)
    .await?;
    Ok((token, expires))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    // digest 0.11: finalize returns a fixed-size array (no LowerHex impl).
    HEXLOWER.encode(hasher.finalize().as_ref())
}

/// Consume an enrollment token: rejects unknown, expired, used, or disabled-user
/// tokens; marks the token used atomically enough for single-node use.
pub async fn consume_enrollment_token(
    pool: &SqlitePool,
    token: &str,
) -> anyhow::Result<String> {
    let hash = sha256_hex(token.as_bytes());
    let row: Option<(String, i64, Option<i64>)> = sqlx::query_as(
        "SELECT user_id, expires_at, used_at FROM enrollment_tokens WHERE token_hash = ?",
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await?;
    let (user_id, expires_at, used_at) = row.ok_or_else(|| anyhow::anyhow!("invalid token"))?;
    if used_at.is_some() {
        anyhow::bail!("token already used");
    }
    if expires_at < now_ms() {
        anyhow::bail!("token expired");
    }
    let disabled: Option<(Option<i64>,)> = sqlx::query_as("SELECT disabled_at FROM users WHERE id = ?")
        .bind(&user_id)
        .fetch_optional(pool)
        .await?;
    match disabled {
        Some((Some(_),)) => anyhow::bail!("account disabled"),
        None => anyhow::bail!("unknown user"),
        _ => {}
    }
    sqlx::query("UPDATE enrollment_tokens SET used_at = ? WHERE token_hash = ? AND used_at IS NULL")
        .bind(now_ms())
        .bind(&hash)
        .execute(pool)
        .await?;
    Ok(user_id)
}

// --------------------------------------------------------- user lifecycle

pub async fn create_user(pool: &SqlitePool, login: &str, role: &str) -> anyhow::Result<String> {
    let id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO users (id, login, role, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(login)
    .bind(role)
    .bind(now_ms())
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn set_disabled(pool: &SqlitePool, login: &str, disabled: bool) -> anyhow::Result<()> {
    let value = if disabled { Some(now_ms()) } else { None };
    let res = sqlx::query("UPDATE users SET disabled_at = ? WHERE login = ?")
        .bind(value)
        .bind(login)
        .execute(pool)
        .await?;
    if res.rows_affected() == 0 {
        anyhow::bail!("unknown login {login}");
    }
    Ok(())
}

pub async fn revoke_passkey(
    pool: &SqlitePool,
    login: &str,
    credential_id_hex: &str,
) -> anyhow::Result<()> {
    let cred = data_encoding::HEXUPPER
        .decode(credential_id_hex.as_bytes())
        .map_err(|e| anyhow::anyhow!("credential id: {e}"))?;
    let res = sqlx::query(
        "DELETE FROM webauthn_credentials WHERE credential_id = ? AND user_id = \
         (SELECT id FROM users WHERE login = ?)",
    )
    .bind(cred)
    .bind(login)
    .execute(pool)
    .await?;
    if res.rows_affected() == 0 {
        anyhow::bail!("no such passkey for {login}");
    }
    Ok(())
}

/// Admin bootstrap state: password + TOTP enrolled; passkey presence checked
/// separately (all three factors required before admin web access).
pub async fn admin_factors_complete(pool: &SqlitePool, user_id: &str) -> anyhow::Result<bool> {
    let pw: Option<(String,)> =
        sqlx::query_as("SELECT password_hash FROM user_passwords WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    let totp: Option<(String,)> =
        sqlx::query_as("SELECT secret FROM user_totp WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    let cred: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM webauthn_credentials WHERE user_id = ?")
        .bind(user_id)
        .fetch_one(pool)
        .await?;
    Ok(pw.is_some() && totp.is_some() && cred.0 > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> SqlitePool {
        let dir = std::env::temp_dir().join(format!("locast-auth-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(dir.join("a.db").to_str().unwrap())
            .await
            .unwrap();
        pool
    }

    #[test]
    fn password_roundtrip_and_rejection() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(verify_password("correct horse battery staple", &hash));
        assert!(!verify_password("wrong", &hash));
        assert!(!verify_password("x", "not-a-hash"));
    }

    #[test]
    fn totp_codes_verify_with_window() {
        let secret = generate_totp_secret();
        let now = now_ms();
        let code = totp_code(&secret, now).unwrap();
        assert!(verify_totp(&secret, &code, now));
        // Previous/next step still within window.
        assert!(verify_totp(&secret, &code, now - TOTP_STEP_SECS * 1000));
        assert!(!verify_totp(&secret, "000000", now - 3600_000));
    }

    #[tokio::test]
    async fn token_single_use_and_expiry_and_disabled() {
        let pool = test_pool().await;
        let user = create_user(&pool, "listener", "user").await.unwrap();
        let (token, _) = issue_enrollment_token(&pool, &user).await.unwrap();
        let first = consume_enrollment_token(&pool, &token).await.unwrap();
        assert_eq!(first, user);
        assert!(consume_enrollment_token(&pool, &token).await.is_err(), "single use");
        assert!(consume_enrollment_token(&pool, "bogus").await.is_err());

        // Expired token rejected.
        let (token2, _) = issue_enrollment_token(&pool, &user).await.unwrap();
        sqlx::query("UPDATE enrollment_tokens SET expires_at = ? WHERE token_hash = ?")
            .bind(now_ms() - 1000)
            .bind(sha256_hex(token2.as_bytes()))
            .execute(&pool)
            .await
            .unwrap();
        assert!(consume_enrollment_token(&pool, &token2).await.is_err(), "expired");

        // Disabled account cannot redeem.
        let user2 = create_user(&pool, "disabled-guy", "user").await.unwrap();
        let (token3, _) = issue_enrollment_token(&pool, &user2).await.unwrap();
        set_disabled(&pool, "disabled-guy", true).await.unwrap();
        assert!(
            consume_enrollment_token(&pool, &token3).await.is_err(),
            "disabled account cannot enroll"
        );
    }

    #[tokio::test]
    async fn admin_bootstrap_requires_three_factors() {
        let pool = test_pool().await;
        let admin = create_user(&pool, "admin", "admin").await.unwrap();
        assert!(!admin_factors_complete(&pool, &admin).await.unwrap());
        let hash = hash_password("pw").unwrap();
        sqlx::query("INSERT INTO user_passwords (user_id, password_hash, updated_at) VALUES (?, ?, ?)")
            .bind(&admin)
            .bind(&hash)
            .bind(now_ms())
            .execute(&pool)
            .await
            .unwrap();
        assert!(!admin_factors_complete(&pool, &admin).await.unwrap());
        let secret = generate_totp_secret();
        sqlx::query("INSERT INTO user_totp (user_id, secret, updated_at) VALUES (?, ?, ?)")
            .bind(&admin)
            .bind(&secret)
            .bind(now_ms())
            .execute(&pool)
            .await
            .unwrap();
        assert!(!admin_factors_complete(&pool, &admin).await.unwrap());
        let bytes = [1u8; 16];
        sqlx::query(
            "INSERT INTO webauthn_credentials (id, user_id, credential_id, public_key, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&admin)
        .bind(bytes.to_vec())
        .bind(vec![2u8])
        .bind(now_ms())
        .execute(&pool)
        .await
        .unwrap();
        assert!(admin_factors_complete(&pool, &admin).await.unwrap());
    }
}
