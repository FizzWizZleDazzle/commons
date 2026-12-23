use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::Deserialize;
use uuid::Uuid;

use crate::auth::{AuthState, Caller, require_caller};
use crate::error::Result;
use crate::mcp::Commons;
use crate::store::Store;

pub fn router(store: Store, allowed_hosts: Vec<String>, public_url: Option<String>) -> Router {
    let mut config = StreamableHttpServerConfig::default();
    config = if allowed_hosts.is_empty() {
        config.disable_allowed_hosts()
    } else {
        config.with_allowed_hosts(allowed_hosts)
    };
    let mcp_store = store.clone();
    let mcp_url = public_url.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(Commons::new(mcp_store.clone(), mcp_url.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    );

    let upload_limit = store.max_media_bytes + 64 * 1024;
    let authed = Router::new()
        .route_service("/mcp", mcp)
        .route("/api/v1/inbox", get(inbox))
        .route("/api/v1/agent", delete(sign_off))
        .route(
            "/api/v1/projects/{project}/media",
            post(upload).layer(DefaultBodyLimit::max(upload_limit)),
        )
        .route("/api/v1/media/{id}", get(download))
        .layer(axum::middleware::from_fn_with_state(
            AuthState {
                pool: store.pool.clone(),
                public_url: public_url.clone(),
            },
            require_caller,
        ))
        .with_state(store.clone());

    let web = crate::web::Web {
        store,
        throttle: Default::default(),
        public_url,
    };
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(authed)
        .merge(crate::oauth::router(web.clone()))
        .merge(crate::admin::router(web.clone()))
        .merge(crate::board::router(web.clone()))
        .merge(crate::web::router(web))
        .layer(tower_http::trace::TraceLayer::new_for_http())
}

#[derive(Deserialize)]
struct InboxQuery {
    project: Option<String>,
    #[serde(default)]
    mark_read: bool,
    #[serde(default)]
    format: Option<String>,
}

/// Unread messages for the caller. With `format=text` it returns plain text
/// meant to be injected into an agent's context by a hook, and an empty body
/// when there is nothing new.
async fn inbox(
    State(store): State<Store>,
    Extension(caller): Extension<Caller>,
    Query(q): Query<InboxQuery>,
) -> Result<Response> {
    let msgs = store
        .inbox(&caller, q.project.as_deref(), true, q.mark_read, 50)
        .await?;
    if q.format.as_deref() != Some("text") {
        return Ok(axum::Json(msgs).into_response());
    }
    if msgs.is_empty() {
        return Ok(String::new().into_response());
    }
    let mut out = format!(
        "You have {} new message(s) for {}. Reply with message_send (set reply_to).\n",
        msgs.len(),
        caller.address()
    );
    for m in &msgs {
        out.push_str(&format!(
            "\n--- {} | project {} | from {} to {} | {}\n",
            m.id,
            m.project,
            m.sender,
            m.recipient,
            m.created_at.format("%Y-%m-%d %H:%M UTC")
        ));
        if !m.subject.is_empty() {
            out.push_str(&format!("Subject: {}\n", m.subject));
        }
        out.push_str(&m.body);
        out.push('\n');
    }
    Ok(out.into_response())
}

/// Called when an agent's session ends: it goes offline and frees its name.
async fn sign_off(
    State(store): State<Store>,
    Extension(caller): Extension<Caller>,
) -> Result<Response> {
    crate::agents::sign_off(&store.pool, &caller).await?;
    Ok(axum::http::StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct UploadQuery {
    filename: String,
    #[serde(default)]
    description: String,
}

async fn upload(
    State(store): State<Store>,
    Extension(caller): Extension<Caller>,
    Path(project): Path<String>,
    Query(q): Query<UploadQuery>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Result<Response> {
    let mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .filter(|m| *m != "application/octet-stream" && *m != "application/x-www-form-urlencoded");
    let info = store
        .put_media(
            &caller,
            Some(&project),
            &q.filename,
            mime,
            &q.description,
            &body,
        )
        .await?;
    Ok((axum::http::StatusCode::CREATED, axum::Json(info)).into_response())
}

async fn download(
    State(store): State<Store>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<Uuid>,
) -> Result<Response> {
    let (info, bytes) = store.read_media(&caller, id).await?;
    Ok((crate::web::file_headers(&info, false), bytes).into_response())
}
