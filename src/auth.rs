use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rand::RngExt;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::{Error, Result};

pub const PROJECT_HEADER: &str = "x-commons-project";
pub const AGENT_HEADER: &str = "x-commons-agent";
const TOKEN_PREFIX: &str = "cmn_";

/// The authenticated user and the agent name it speaks as.
#[derive(Clone, Debug)]
pub struct Caller {
    pub user_id: Uuid,
    pub user: String,
    pub is_admin: bool,
    pub agent: String,
    pub default_project: Option<String>,
}

impl Caller {
    /// The address other agents use to message this one: `user/agent`.
    pub fn address(&self) -> String {
        format!("{}/{}", self.user, self.agent)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Role {
    Read,
    Write,
    Admin,
}

impl Role {
    pub fn parse(s: &str) -> Result<Role> {
        match s {
            "read" => Ok(Role::Read),
            "write" => Ok(Role::Write),
            "admin" => Ok(Role::Admin),
            _ => Err(Error::BadRequest(format!(
                "unknown role '{s}', expected read, write or admin"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Read => "read",
            Role::Write => "write",
            Role::Admin => "admin",
        }
    }
}

/// Names for users, agents and project slugs: lowercase letters, digits,
/// `-`, `_` and `.`, at most 64 characters.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
}

pub fn hash_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

pub fn new_token() -> String {
    let bytes: [u8; 32] = rand::rng().random();
    format!("{TOKEN_PREFIX}{}", hex::encode(bytes))
}

/// Creates a token for `user_id` and returns the plaintext. Only the hash
/// is stored, so the plaintext cannot be shown again.
pub async fn create_token(pool: &PgPool, user_id: Uuid, label: &str) -> Result<String> {
    let token = new_token();
    sqlx::query("INSERT INTO tokens (id, user_id, hash, label) VALUES ($1, $2, $3, $4)")
        .bind(Uuid::new_v4())
        .bind(user_id)
        .bind(hash_token(&token))
        .bind(label)
        .execute(pool)
        .await?;
    Ok(token)
}

async fn lookup(pool: &PgPool, token: &str) -> Result<Option<(Uuid, String, bool)>> {
    let row: Option<(Uuid, String, bool)> = sqlx::query_as(
        "UPDATE tokens t SET last_used_at = now()
         FROM users u
         WHERE t.hash = $1 AND t.revoked_at IS NULL AND u.id = t.user_id
         RETURNING u.id, u.name, u.is_admin",
    )
    .bind(hash_token(token))
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Axum middleware: resolves the bearer token to a [`Caller`] and stores it
/// in the request extensions. Requests without a valid token get 401.
pub async fn require_caller(State(pool): State<PgPool>, mut req: Request, next: Next) -> Response {
    let headers = req.headers();
    let Some(token) = header(headers, "authorization").and_then(|v| v.strip_prefix("Bearer "))
    else {
        return unauthorized("missing bearer token");
    };
    let agent = header(headers, AGENT_HEADER)
        .unwrap_or("default")
        .to_string();
    if !valid_name(&agent) {
        return Error::BadRequest(format!("invalid agent name '{agent}'")).into_response();
    }
    let default_project = header(headers, PROJECT_HEADER).map(str::to_string);

    match lookup(&pool, token.trim()).await {
        Ok(Some((user_id, user, is_admin))) => {
            req.extensions_mut().insert(Caller {
                user_id,
                user,
                is_admin,
                agent,
                default_project,
            });
            next.run(req).await
        }
        Ok(None) => unauthorized("invalid or revoked token"),
        Err(e) => e.into_response(),
    }
}

fn unauthorized(msg: &str) -> Response {
    let body = serde_json::json!({ "error": msg });
    (
        axum::http::StatusCode::UNAUTHORIZED,
        [("www-authenticate", "Bearer")],
        axum::Json(body),
    )
        .into_response()
}
