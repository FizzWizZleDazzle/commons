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
pub const INSTANCE_HEADER: &str = "x-commons-instance";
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

struct TokenRow {
    user_id: Uuid,
    user: String,
    is_admin: bool,
    agent: Option<String>,
    default_project: Option<String>,
}

async fn lookup(pool: &PgPool, token: &str) -> Result<Option<TokenRow>> {
    type Row = (Uuid, String, bool, Option<String>, Option<String>);
    let row: Option<Row> = sqlx::query_as(
        "UPDATE tokens t SET last_used_at = now()
         FROM users u
         WHERE t.hash = $1 AND t.revoked_at IS NULL AND u.id = t.user_id
         RETURNING u.id, u.name, u.is_admin, t.agent, t.default_project",
    )
    .bind(hash_token(token))
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(user_id, user, is_admin, agent, default_project)| TokenRow {
            user_id,
            user,
            is_admin,
            agent,
            default_project,
        },
    ))
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// What the bearer-token middleware needs: the database, and where to point
/// clients that have no token yet.
#[derive(Clone)]
pub struct AuthState {
    pub pool: PgPool,
    pub public_url: Option<String>,
}

/// Axum middleware: resolves the bearer token to a [`Caller`] and stores it
/// in the request extensions. Requests without a valid token get 401 with a
/// pointer to the OAuth metadata, which is how MCP clients find the sign-in.
///
/// The agent name and default project come from the request headers, or
/// else from the token (set when a connected app was authorized).
pub async fn require_caller(State(st): State<AuthState>, mut req: Request, next: Next) -> Response {
    let headers = req.headers();
    let metadata = resource_metadata_url(&st, headers);
    let Some(token) = header(headers, "authorization").and_then(|v| v.strip_prefix("Bearer "))
    else {
        return unauthorized("missing bearer token", &metadata);
    };
    let header_agent = header(headers, AGENT_HEADER).map(str::to_string);
    let instance = header(headers, INSTANCE_HEADER).map(str::to_string);
    let header_project = header(headers, PROJECT_HEADER).map(str::to_string);

    match lookup(&st.pool, token.trim()).await {
        Ok(Some(t)) => {
            let agent = header_agent
                .or(t.agent)
                .unwrap_or_else(|| "default".to_string());
            if !valid_name(&agent) {
                return Error::BadRequest(format!("invalid agent name '{agent}'")).into_response();
            }
            if instance.as_ref().is_some_and(|i| i.len() > 200) {
                return Error::BadRequest("instance id is too long".into()).into_response();
            }
            let agent =
                match crate::agents::check_in(&st.pool, t.user_id, &agent, instance.as_deref())
                    .await
                {
                    Ok(name) => name,
                    Err(e) => return e.into_response(),
                };
            req.extensions_mut().insert(Caller {
                user_id: t.user_id,
                user: t.user,
                is_admin: t.is_admin,
                agent,
                default_project: header_project.or(t.default_project),
            });
            next.run(req).await
        }
        Ok(None) => unauthorized("invalid or revoked token", &metadata),
        Err(e) => e.into_response(),
    }
}

fn resource_metadata_url(st: &AuthState, headers: &HeaderMap) -> String {
    let base = match &st.public_url {
        Some(u) => u.trim_end_matches('/').to_string(),
        None => {
            let host = header(headers, "host").unwrap_or("localhost");
            let proto = header(headers, "x-forwarded-proto").unwrap_or(
                if host.starts_with("localhost") || host.starts_with("127.") {
                    "http"
                } else {
                    "https"
                },
            );
            format!("{proto}://{host}")
        }
    };
    format!("{base}/.well-known/oauth-protected-resource/mcp")
}

fn unauthorized(msg: &str, metadata: &str) -> Response {
    let body = serde_json::json!({ "error": msg });
    let challenge = format!("Bearer resource_metadata=\"{metadata}\"");
    (
        axum::http::StatusCode::UNAUTHORIZED,
        [("www-authenticate", challenge)],
        axum::Json(body),
    )
        .into_response()
}
