//! OAuth 2.1 for MCP clients that cannot send custom headers, such as the
//! Claude desktop, web and mobile apps. Clients register themselves
//! (RFC 7591), send the user through the dashboard sign-in and a consent
//! page, and exchange the code with PKCE for an ordinary commons API token.

use askama::Template;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::auth::{hash_token, new_token, valid_name};
use crate::error::Error;
use crate::store::ProjectInfo;
use crate::web::{PageError, SignedIn, Web, check_csrf};

pub fn router(web: Web) -> Router {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(server_metadata),
        )
        .route("/register", post(register))
        .route("/authorize", get(authorize_page).post(authorize))
        .route("/token", post(token))
        .with_state(web)
}

async fn resource_metadata(State(web): State<Web>, headers: HeaderMap) -> Response {
    let base = web.base_url(&headers);
    Json(json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "bearer_methods_supported": ["header"],
    }))
    .into_response()
}

async fn server_metadata(State(web): State<Web>, headers: HeaderMap) -> Response {
    let base = web.base_url(&headers);
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
    }))
    .into_response()
}

fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "error": error, "error_description": description })),
    )
        .into_response()
}

/// Redirect URIs must be https, or http on a loopback address for desktop
/// clients, and carry no fragment.
fn valid_redirect(uri: &str) -> bool {
    let Ok(u) = uri.parse::<axum::http::Uri>() else {
        return false;
    };
    if uri.contains('#') {
        return false;
    }
    matches!(
        (u.scheme_str(), u.host()),
        (Some("https"), Some(_)) | (Some("http"), Some("localhost" | "127.0.0.1" | "[::1]"))
    )
}

#[derive(Deserialize)]
struct RegisterRequest {
    #[serde(default)]
    redirect_uris: Vec<String>,
    client_name: Option<String>,
}

async fn register(State(web): State<Web>, Json(req): Json<RegisterRequest>) -> Response {
    if req.redirect_uris.is_empty() || req.redirect_uris.len() > 10 {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "give 1 to 10 redirect_uris",
        );
    }
    if let Some(bad) = req.redirect_uris.iter().find(|u| !valid_redirect(u)) {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            &format!("{bad} is not https or a loopback http address"),
        );
    }
    let name: String = req
        .client_name
        .unwrap_or_else(|| "MCP client".into())
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    let client_id = format!("cmc_{}", Uuid::new_v4().simple());
    let res = sqlx::query(
        "INSERT INTO oauth_clients (client_id, client_name, redirect_uris) VALUES ($1, $2, $3)",
    )
    .bind(&client_id)
    .bind(&name)
    .bind(&req.redirect_uris)
    .execute(&web.store.pool)
    .await;
    if let Err(e) = res {
        tracing::error!("registering oauth client: {e}");
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "could not register",
        );
    }
    (
        StatusCode::CREATED,
        Json(json!({
            "client_id": client_id,
            "client_id_issued_at": chrono::Utc::now().timestamp(),
            "client_name": name,
            "redirect_uris": req.redirect_uris,
            "grant_types": ["authorization_code"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        })),
    )
        .into_response()
}

async fn client(web: &Web, client_id: &str) -> Result<Option<(String, Vec<String>)>, Error> {
    Ok(
        sqlx::query_as("SELECT client_name, redirect_uris FROM oauth_clients WHERE client_id = $1")
            .bind(client_id)
            .fetch_optional(&web.store.pool)
            .await?,
    )
}

#[derive(Deserialize, Clone)]
struct AuthorizeQuery {
    response_type: Option<String>,
    client_id: String,
    redirect_uri: String,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    state: Option<String>,
}

#[derive(Template)]
#[template(path = "consent.html")]
struct ConsentPage {
    user: String,
    csrf: String,
    client_name: String,
    redirect_host: String,
    q: AuthorizeQuery,
    projects: Vec<ProjectInfo>,
    /// Agent names of apps the user already connected.
    connected: Vec<String>,
}

fn with_params(uri: &str, params: &[(&str, &str)]) -> String {
    let mut out = uri.to_string();
    for (i, (k, v)) in params.iter().enumerate() {
        let sep = if i == 0 && !uri.contains('?') {
            '?'
        } else {
            '&'
        };
        out.push(sep);
        out.push_str(k);
        out.push('=');
        out.push_str(&crate::web::urlencode(v));
    }
    out
}

/// Checks the request against the registered client. Problems with the
/// client or redirect URI are shown to the user, never redirected, so a
/// forged request cannot bounce the browser to an attacker's site.
async fn check_request(web: &Web, q: &AuthorizeQuery) -> Result<String, PageError> {
    let bad = |m: &str| PageError(Error::BadRequest(m.to_string()));
    let Some((name, uris)) = client(web, &q.client_id).await? else {
        return Err(bad(
            "This app is not registered with commons. Remove the connector and add it again.",
        ));
    };
    if !uris.iter().any(|u| u == &q.redirect_uri) {
        return Err(bad(
            "The app asked to return to an address it did not register.",
        ));
    }
    if q.response_type.as_deref() != Some("code") {
        return Err(bad("The app sent an unsupported response_type."));
    }
    if q.code_challenge.as_deref().unwrap_or("").len() < 43
        || q.code_challenge_method.as_deref() != Some("S256")
    {
        return Err(bad("The app must use PKCE with S256."));
    }
    Ok(name)
}

async fn authorize_page(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Query(q): Query<AuthorizeQuery>,
) -> Result<Response, PageError> {
    let client_name = check_request(&web, &q).await?;
    let redirect_host = q
        .redirect_uri
        .parse::<axum::http::Uri>()
        .ok()
        .and_then(|u| u.host().map(str::to_string))
        .unwrap_or_default();
    let projects = web.store.list_projects(&s.caller).await?;
    let connected = sqlx::query_scalar(
        "SELECT DISTINCT agent FROM tokens
         WHERE user_id = $1 AND agent IS NOT NULL AND revoked_at IS NULL ORDER BY 1",
    )
    .bind(s.caller.user_id)
    .fetch_all(&web.store.pool)
    .await?;
    let page = ConsentPage {
        connected,
        user: s.caller.user.clone(),
        csrf: s.csrf.clone(),
        client_name,
        redirect_host,
        q,
        projects,
    };
    Ok(crate::web::render_page(&page))
}

#[derive(Deserialize)]
struct ConsentForm {
    csrf: String,
    decision: String,
    agent: String,
    /// Set when the app is an agent that already exists, not a new one.
    same: Option<String>,
    project: String,
    response_type: Option<String>,
    client_id: String,
    redirect_uri: String,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    state: Option<String>,
}

async fn authorize(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Form(f): Form<ConsentForm>,
) -> Result<Response, PageError> {
    check_csrf(&s, &f.csrf)?;
    let q = AuthorizeQuery {
        response_type: f.response_type,
        client_id: f.client_id,
        redirect_uri: f.redirect_uri,
        code_challenge: f.code_challenge,
        code_challenge_method: f.code_challenge_method,
        state: f.state,
    };
    check_request(&web, &q).await?;
    let state = q.state.clone().unwrap_or_default();
    let mut params: Vec<(&str, &str)> = Vec::new();

    if f.decision != "allow" {
        params.push(("error", "access_denied"));
        if !state.is_empty() {
            params.push(("state", &state));
        }
        return Ok(Redirect::to(&with_params(&q.redirect_uri, &params)).into_response());
    }

    let agent = f.agent.trim().to_lowercase();
    if !valid_name(&agent) {
        return Err(PageError(Error::BadRequest(
            "Agent names use lowercase letters, digits, '-', '_' or '.'. Go back and pick another."
                .into(),
        )));
    }
    let project = Some(f.project.trim().to_string()).filter(|p| !p.is_empty());
    if let Some(p) = &project {
        web.store
            .project(&s.caller, Some(p), crate::auth::Role::Read)
            .await?;
    }

    let code = new_token();
    sqlx::query(
        "INSERT INTO oauth_codes (hash, client_id, user_id, redirect_uri, code_challenge, agent, project, same_agent, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now() + interval '10 minutes')",
    )
    .bind(hash_token(&code))
    .bind(&q.client_id)
    .bind(s.caller.user_id)
    .bind(&q.redirect_uri)
    .bind(q.code_challenge.as_deref().unwrap_or(""))
    .bind(&agent)
    .bind(&project)
    .bind(f.same.is_some())
    .execute(&web.store.pool)
    .await?;

    params.push(("code", &code));
    if !state.is_empty() {
        params.push(("state", &state));
    }
    Ok(Redirect::to(&with_params(&q.redirect_uri, &params)).into_response())
}

#[derive(Deserialize)]
struct TokenRequest {
    grant_type: String,
    code: Option<String>,
    redirect_uri: Option<String>,
    client_id: Option<String>,
    code_verifier: Option<String>,
}

async fn token(State(web): State<Web>, Form(req): Form<TokenRequest>) -> Response {
    if req.grant_type != "authorization_code" {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "only authorization_code is supported",
        );
    }
    let (Some(code), Some(verifier)) = (req.code, req.code_verifier) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code and code_verifier are required",
        );
    };
    // Codes are single use: deleting it here makes a replay fail.
    type CodeRow = (String, Uuid, String, String, String, Option<String>, bool);
    let row: Result<Option<CodeRow>, _> = sqlx::query_as(
        "DELETE FROM oauth_codes WHERE hash = $1 AND expires_at > now()
         RETURNING client_id, user_id, redirect_uri, code_challenge, agent, project, same_agent",
    )
    .bind(hash_token(&code))
    .fetch_optional(&web.store.pool)
    .await;
    let invalid = || {
        oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "the code is invalid, used or expired",
        )
    };
    let (client_id, user_id, redirect_uri, challenge, asked, project, same) = match row {
        Ok(Some(r)) => r,
        Ok(None) => return invalid(),
        Err(e) => {
            tracing::error!("token exchange: {e}");
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "try again",
            );
        }
    };
    if req.client_id.as_deref().is_some_and(|c| c != client_id)
        || req
            .redirect_uri
            .as_deref()
            .is_some_and(|r| r != redirect_uri)
    {
        return invalid();
    }
    let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    if computed != challenge {
        return invalid();
    }

    // Named only now, so an attempt that was abandoned halfway does not use
    // up a number.
    let agent = if same {
        asked
    } else {
        match crate::agents::claim(&web.store.pool, user_id, &asked, None).await {
            Ok(name) => name,
            Err(e) => {
                tracing::error!("naming the agent: {e}");
                return oauth_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "server_error",
                    "try again",
                );
            }
        }
    };

    let name: String =
        sqlx::query_scalar("SELECT client_name FROM oauth_clients WHERE client_id = $1")
            .bind(&client_id)
            .fetch_optional(&web.store.pool)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| "MCP client".into());
    let access = new_token();
    let res = sqlx::query(
        "INSERT INTO tokens (id, user_id, hash, label, agent, default_project, client_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(Uuid::new_v4())
    .bind(user_id)
    .bind(hash_token(&access))
    .bind(format!("{name} as {agent}"))
    .bind(&agent)
    .bind(&project)
    .bind(&client_id)
    .execute(&web.store.pool)
    .await;
    if let Err(e) = res {
        tracing::error!("issuing token: {e}");
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "try again",
        );
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "access_token": access, "token_type": "Bearer" })),
    )
        .into_response()
}
