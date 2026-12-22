//! Dashboard accounts: passwords, browser sessions, and a user's own API
//! tokens.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use chrono::{DateTime, Utc};
use rand::RngExt;
use serde::Serialize;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::auth::{Caller, hash_token};
use crate::error::{Error, Result};

pub const SESSION_COOKIE: &str = "commons_session";
pub const SESSION_DAYS: i64 = 30;
pub const MIN_PASSWORD_LEN: usize = 10;

/// The signed-in user behind a dashboard request.
#[derive(Clone, Debug)]
pub struct Session {
    pub caller: Caller,
    pub csrf: String,
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill(&mut buf[..]);
    hex::encode(buf)
}

pub fn hash_password(password: &str) -> Result<String> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(Error::BadRequest(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    let hash = Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|e| Error::Internal(anyhow::anyhow!("hashing password: {e}")))?;
    Ok(hash.to_string())
}

pub async fn set_password(pool: &PgPool, user_id: Uuid, password: &str) -> Result<()> {
    let hash = hash_password(password)?;
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE users SET password_hash = $2 WHERE id = $1")
        .bind(user_id)
        .bind(hash)
        .execute(&mut *tx)
        .await?;
    // A new password signs out every browser.
    sqlx::query("DELETE FROM sessions WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Checks a user name and password. Returns the user id on success.
pub async fn verify_login(pool: &PgPool, name: &str, password: &str) -> Result<Option<Uuid>> {
    let row: Option<(Uuid, Option<String>)> =
        sqlx::query_as("SELECT id, password_hash FROM users WHERE name = $1")
            .bind(name)
            .fetch_optional(pool)
            .await?;
    let password = password.to_string();
    // Hash even for unknown users so response time does not reveal which
    // names exist.
    let (id, hash) = match row {
        Some((id, Some(hash))) => (Some(id), hash),
        _ => (None, DUMMY_HASH.clone()),
    };
    let ok = tokio::task::spawn_blocking(move || {
        Argon2::default()
            .verify_password(password.as_bytes(), hash.as_str())
            .is_ok()
    })
    .await
    .map_err(|e| Error::Internal(e.into()))?;
    Ok(if ok { id } else { None })
}

// Hash of a random string nobody knows, checked against when the user does
// not exist or has no password.
static DUMMY_HASH: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    Argon2::default()
        .hash_password(random_hex(16).as_bytes())
        .expect("hashing dummy password")
        .to_string()
});

/// Creates a session and returns the cookie value.
pub async fn create_session(pool: &PgPool, user_id: Uuid) -> Result<String> {
    let token = random_hex(32);
    sqlx::query(
        "INSERT INTO sessions (hash, user_id, csrf, expires_at)
         VALUES ($1, $2, $3, now() + make_interval(days => $4))",
    )
    .bind(hash_token(&token))
    .bind(user_id)
    .bind(random_hex(16))
    .bind(SESSION_DAYS as i32)
    .execute(pool)
    .await?;
    Ok(token)
}

pub async fn load_session(pool: &PgPool, token: &str) -> Result<Option<Session>> {
    let row: Option<(Uuid, String, bool, String)> = sqlx::query_as(
        "SELECT u.id, u.name, u.is_admin, s.csrf FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.hash = $1 AND s.expires_at > now()",
    )
    .bind(hash_token(token))
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(user_id, user, is_admin, csrf)| Session {
        caller: Caller {
            user_id,
            user,
            is_admin,
            agent: "dashboard".into(),
            default_project: None,
        },
        csrf,
    }))
}

pub async fn delete_session(pool: &PgPool, token: &str) -> Result<()> {
    sqlx::query("DELETE FROM sessions WHERE hash = $1 OR expires_at < now()")
        .bind(hash_token(token))
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(Serialize, FromRow)]
pub struct TokenInfo {
    pub id: Uuid,
    pub label: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

pub async fn list_tokens(pool: &PgPool, user_id: Uuid) -> Result<Vec<TokenInfo>> {
    let rows = sqlx::query_as(
        "SELECT id, label, created_at, last_used_at, revoked_at FROM tokens
         WHERE user_id = $1 ORDER BY revoked_at IS NOT NULL, created_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn revoke_token(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<()> {
    let n = sqlx::query(
        "UPDATE tokens SET revoked_at = now()
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .execute(pool)
    .await?
    .rows_affected();
    if n == 0 {
        return Err(Error::NotFound("no active token with that id".into()));
    }
    Ok(())
}

/// Slows down password guessing: after five failures for one user name,
/// further attempts are refused for a minute.
#[derive(Clone, Default)]
pub struct LoginThrottle {
    failures: Arc<Mutex<HashMap<String, (u32, Instant)>>>,
}

const MAX_FAILURES: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(60);

impl LoginThrottle {
    pub fn locked(&self, name: &str) -> bool {
        let map = self.failures.lock().expect("throttle lock");
        matches!(map.get(name), Some((n, at)) if *n >= MAX_FAILURES && at.elapsed() < LOCKOUT)
    }

    pub fn fail(&self, name: &str) {
        let mut map = self.failures.lock().expect("throttle lock");
        map.retain(|_, (_, at)| at.elapsed() < LOCKOUT);
        let entry = map.entry(name.to_string()).or_insert((0, Instant::now()));
        entry.0 += 1;
        entry.1 = Instant::now();
    }

    pub fn clear(&self, name: &str) {
        self.failures.lock().expect("throttle lock").remove(name);
    }
}
