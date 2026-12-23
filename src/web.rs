//! The HTML dashboard and public share links.

use askama::Template;
use axum::Router;
use axum::extract::{Form, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use uuid::Uuid;

use crate::account::{self, LoginThrottle, SESSION_COOKIE, SESSION_DAYS, Session, TokenInfo};
use crate::agents::AgentInfo;
use crate::auth::create_token;
use crate::error::Error;
use crate::store::{
    Hit, MediaInfo, Memory, MemorySummary, Message, Plan, PlanSummary, ProjectInfo, ShareInfo,
    Store,
};

#[derive(Clone)]
pub struct Web {
    pub store: Store,
    pub throttle: LoginThrottle,
    pub public_url: Option<String>,
}

pub fn router(web: Web) -> Router {
    Router::new()
        .route("/", get(home))
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/p/{project}", get(memories))
        .route("/p/{project}/plans", get(plans))
        .route("/p/{project}/files", get(files))
        .route("/p/{project}/messages", get(messages).post(send_message))
        .route("/search", get(search))
        .route("/message/{id}", get(message))
        .route("/memory/{id}", get(memory))
        .route("/plan/{id}", get(plan))
        .route("/file/{id}", get(file))
        .route("/file/{id}/raw", get(file_raw))
        .route("/file/{id}/share", post(share))
        .route("/share/{slug}/revoke", post(revoke_share))
        .route("/account", get(account_page))
        .route("/account/password", post(change_password))
        .route("/account/tokens", post(new_token))
        .route("/account/tokens/{id}/revoke", post(revoke_token))
        .route("/media/{slug}", get(open_share))
        .route("/static/app.css", get(css))
        .route("/static/app.js", get(js))
        .route("/favicon.svg", get(favicon_svg))
        .route("/favicon.ico", get(favicon_ico))
        .route("/apple-touch-icon.png", get(touch_icon))
        .layer(axum::middleware::from_fn(page_headers))
        .with_state(web)
}

/// Security headers for every dashboard response. File responses set their
/// own, stricter policy.
async fn page_headers(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.entry(header::CONTENT_SECURITY_POLICY).or_insert(HeaderValue::from_static(
        "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
         frame-ancestors 'none'; form-action 'self' https: http://localhost:* http://127.0.0.1:*; base-uri 'none'",
    ));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

// ---------------------------------------------------------------- errors

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage {
    status: u16,
    message: String,
}

pub struct PageError(pub Error);

impl From<Error> for PageError {
    fn from(e: Error) -> Self {
        PageError(e)
    }
}

impl From<sqlx::Error> for PageError {
    fn from(e: sqlx::Error) -> Self {
        PageError(e.into())
    }
}

impl IntoResponse for PageError {
    fn into_response(self) -> Response {
        let status = self.0.status();
        if let Error::Internal(e) = &self.0 {
            tracing::error!("{e:#}");
        }
        let message = match &self.0 {
            Error::Internal(_) => "Something went wrong on the server. Try again.".to_string(),
            e => e.to_string(),
        };
        let page = ErrorPage {
            status: status.as_u16(),
            message,
        };
        (status, render(&page)).into_response()
    }
}

type PageResult = Result<Response, PageError>;

pub fn render_page<T: Template>(t: &T) -> Response {
    render(t)
}

fn render<T: Template>(t: &T) -> Response {
    match t.render() {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("template: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "template error").into_response()
        }
    }
}

// ---------------------------------------------------------------- sessions

pub fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

/// Extractor for pages that need a signed-in user. Without a valid session
/// it redirects to the sign-in page and comes back afterwards.
pub struct SignedIn(pub Session);

impl FromRequestParts<Web> for SignedIn {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, web: &Web) -> Result<Self, Self::Rejection> {
        if let Some(token) = cookie(&parts.headers, SESSION_COOKIE) {
            match account::load_session(&web.store.pool, &token).await {
                Ok(Some(s)) => return Ok(SignedIn(s)),
                Ok(None) => {}
                Err(e) => return Err(PageError(e).into_response()),
            }
        }
        let next = parts
            .uri
            .path_and_query()
            .map(|p| p.as_str())
            .unwrap_or("/");
        let to = format!("/login?next={}", urlencode(next));
        Err(Redirect::to(&to).into_response())
    }
}

pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Only same-site paths are allowed as a post-login destination.
fn safe_next(next: Option<&str>) -> String {
    match next {
        Some(n) if n.starts_with('/') && !n.starts_with("//") && !n.contains('\\') => n.to_string(),
        _ => "/".to_string(),
    }
}

pub fn check_csrf(session: &Session, token: &str) -> Result<(), PageError> {
    use subtle::ConstantTimeEq;
    if bool::from(session.csrf.as_bytes().ct_eq(token.as_bytes())) {
        Ok(())
    } else {
        Err(PageError(Error::Forbidden(
            "the form expired; reload the page and try again".into(),
        )))
    }
}

#[derive(Deserialize)]
pub struct CsrfForm {
    csrf: String,
}

// ---------------------------------------------------------------- helpers used by templates

/// The author tag. Each user name maps to a stable hue.
pub fn who(address: &str) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    if address == "*" {
        return r#"<span class="who all">everyone</span>"#.to_string();
    }
    let (user, agent) = match address.split_once('/') {
        Some((u, a)) => (u, Some(a)),
        None => (address, None),
    };
    // Eight hues far apart on the wheel, so two users rarely look alike.
    const HUES: [u32; 8] = [212, 152, 28, 330, 262, 88, 2, 186];
    let hue = HUES[(user
        .bytes()
        .fold(2166136261u32, |h, b| (h ^ b as u32).wrapping_mul(16777619))
        % 8) as usize];
    match agent {
        Some(a) => format!(
            r#"<span class="who" style="--hue:{hue}"><b>{}</b>/{}</span>"#,
            esc(user),
            esc(a)
        ),
        None => format!(
            r#"<span class="who" style="--hue:{hue}"><b>{}</b></span>"#,
            esc(user)
        ),
    }
}

/// Renders markdown to HTML. Raw HTML in the source is shown as text, and
/// links may only point to http, https, mailto or relative targets.
pub fn markdown(src: &str) -> String {
    use pulldown_cmark::{CowStr, Event, Options, Parser, Tag};
    let safe_url = |u: &CowStr| {
        let l = u.to_ascii_lowercase();
        !l.contains(':')
            || l.starts_with("http:")
            || l.starts_with("https:")
            || l.starts_with("mailto:")
    };
    let events = Parser::new_ext(src, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH).map(
        |e| match e {
            Event::Html(h) | Event::InlineHtml(h) => Event::Text(h),
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            }) if !safe_url(&dest_url) => Event::Start(Tag::Link {
                link_type,
                dest_url: "#".into(),
                title,
                id,
            }),
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            }) if !safe_url(&dest_url) => Event::Start(Tag::Image {
                link_type,
                dest_url: "#".into(),
                title,
                id,
            }),
            e => e,
        },
    );
    let mut out = String::new();
    pulldown_cmark::html::push_html(&mut out, events);
    out
}

/// Where a search hit opens, and what its kind is called on the page.
pub fn hit_path(h: &Hit) -> String {
    let page = if h.kind == "media" { "file" } else { &h.kind };
    format!("/{page}/{}", h.id)
}

/// A one-line preview, used as the title of messages without a subject.
pub fn hit_title(h: &Hit) -> String {
    if h.title.trim().is_empty() {
        plain(&h.snippet)
    } else {
        h.title.clone()
    }
}

/// "5m ago", "3h ago", "2d ago", then a date.
pub fn ago(t: &chrono::DateTime<chrono::Utc>) -> String {
    let secs = (chrono::Utc::now() - *t).num_seconds().max(0);
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        86400..604800 => format!("{}d ago", secs / 86400),
        _ => t.format("%b %-d, %Y").to_string(),
    }
}

/// Markdown reduced to its text on one line, for previews.
pub fn plain(src: &str) -> String {
    use pulldown_cmark::{Event, Parser};
    let mut out = String::new();
    for e in Parser::new(src) {
        match e {
            Event::Text(t) | Event::Code(t) | Event::Html(t) | Event::InlineHtml(t) => {
                out.push_str(&t)
            }
            Event::SoftBreak | Event::HardBreak | Event::End(_) => out.push(' '),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn human_size(n: &i64) -> String {
    let n = *n as f64;
    if n < 1024.0 {
        format!("{n} B")
    } else if n < 1024.0 * 1024.0 {
        format!("{:.1} KB", n / 1024.0)
    } else if n < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} MB", n / 1024.0 / 1024.0)
    } else {
        format!("{:.1} GB", n / 1024.0 / 1024.0 / 1024.0)
    }
}

/// The surrounding page: who is signed in and which projects they can open.
pub struct Chrome {
    pub user: String,
    pub admin: bool,
    pub csrf: String,
    pub projects: Vec<ProjectInfo>,
    pub current: String,
    pub tab: &'static str,
    /// Agents of the current project, for its header.
    pub agents: Vec<AgentInfo>,
    /// Text in the search box.
    pub query: String,
}

impl Chrome {
    pub fn online(&self) -> usize {
        self.agents.iter().filter(|a| a.online).count()
    }
}

impl Web {
    pub async fn chrome(
        &self,
        s: &Session,
        current: &str,
        tab: &'static str,
    ) -> Result<Chrome, PageError> {
        Ok(Chrome {
            user: s.caller.user.clone(),
            admin: s.caller.is_admin,
            csrf: s.csrf.clone(),
            projects: self.store.list_projects(&s.caller).await?,
            current: current.to_string(),
            tab,
            agents: if matches!(tab, "memories" | "board" | "plans" | "files" | "messages") {
                self.store.agents(&s.caller, Some(current)).await?
            } else {
                Vec::new()
            },
            query: String::new(),
        })
    }

    /// Absolute base URL for links shown to people: the configured public
    /// URL, or one built from the request.
    pub fn base_url(&self, headers: &HeaderMap) -> String {
        if let Some(u) = &self.public_url {
            return u.trim_end_matches('/').to_string();
        }
        let host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost");
        let proto = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(
                if host.starts_with("localhost") || host.starts_with("127.") {
                    "http"
                } else {
                    "https"
                },
            );
        format!("{proto}://{host}")
    }
}

// ---------------------------------------------------------------- sign in

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    next: String,
    error: Option<String>,
    name: String,
}

#[derive(Deserialize)]
struct NextQuery {
    next: Option<String>,
}

async fn login_page(Query(q): Query<NextQuery>) -> Response {
    render(&LoginPage {
        next: safe_next(q.next.as_deref()),
        error: None,
        name: String::new(),
    })
}

#[derive(Deserialize)]
struct LoginForm {
    name: String,
    password: String,
    next: Option<String>,
}

async fn login(State(web): State<Web>, Form(f): Form<LoginForm>) -> PageResult {
    let next = safe_next(f.next.as_deref());
    let name = f.name.trim().to_lowercase();
    let fail = |msg: &str| {
        let mut r = render(&LoginPage {
            next: next.clone(),
            error: Some(msg.to_string()),
            name: name.clone(),
        });
        *r.status_mut() = StatusCode::UNAUTHORIZED;
        r
    };
    if web.throttle.locked(&name) {
        return Ok(fail(
            "Too many failed attempts. Wait a minute and try again.",
        ));
    }
    let Some(user_id) = account::verify_login(&web.store.pool, &name, &f.password).await? else {
        web.throttle.fail(&name);
        return Ok(fail("That user name and password do not match."));
    };
    web.throttle.clear(&name);
    let token = account::create_session(&web.store.pool, user_id).await?;
    let cookie = format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={}",
        SESSION_DAYS * 86400
    );
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to(&next)).into_response())
}

async fn logout(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    headers: HeaderMap,
    Form(f): Form<CsrfForm>,
) -> PageResult {
    check_csrf(&s, &f.csrf)?;
    if let Some(token) = cookie(&headers, SESSION_COOKIE) {
        account::delete_session(&web.store.pool, &token).await?;
    }
    let clear = format!("{SESSION_COOKIE}=; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=0");
    Ok(([(header::SET_COOKIE, clear)], Redirect::to("/login")).into_response())
}

// ---------------------------------------------------------------- projects

#[derive(Template)]
#[template(path = "home.html")]
struct HomePage {
    c: Chrome,
}

async fn home(State(web): State<Web>, SignedIn(s): SignedIn) -> PageResult {
    let c = web.chrome(&s, "", "").await?;
    if c.projects.len() == 1 {
        return Ok(Redirect::to(&format!("/p/{}", c.projects[0].slug)).into_response());
    }
    Ok(render(&HomePage { c }))
}

#[derive(Template)]
#[template(path = "memories.html")]
struct MemoriesPage {
    c: Chrome,
    rows: Vec<MemorySummary>,
    kind: String,
    tag: String,
}

#[derive(Deserialize)]
struct MemoryFilter {
    kind: Option<String>,
    tag: Option<String>,
}

fn nonempty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

async fn memories(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(project): Path<String>,
    Query(q): Query<MemoryFilter>,
) -> PageResult {
    let rows = web
        .store
        .list_memories(
            &s.caller,
            Some(&project),
            nonempty(&q.kind),
            nonempty(&q.tag),
            200,
        )
        .await?;
    let c = web.chrome(&s, &project, "memories").await?;
    Ok(render(&MemoriesPage {
        c,
        rows,
        kind: q.kind.unwrap_or_default(),
        tag: q.tag.unwrap_or_default(),
    }))
}

#[derive(Template)]
#[template(path = "plans.html")]
struct PlansPage {
    c: Chrome,
    rows: Vec<PlanSummary>,
}

async fn plans(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(project): Path<String>,
) -> PageResult {
    let rows = web
        .store
        .list_plans(&s.caller, Some(&project), None, 200)
        .await?;
    let c = web.chrome(&s, &project, "plans").await?;
    Ok(render(&PlansPage { c, rows }))
}

#[derive(Template)]
#[template(path = "files.html")]
struct FilesPage {
    c: Chrome,
    rows: Vec<MediaInfo>,
}

async fn files(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(project): Path<String>,
) -> PageResult {
    let rows = web.store.list_media(&s.caller, Some(&project), 200).await?;
    let c = web.chrome(&s, &project, "files").await?;
    Ok(render(&FilesPage { c, rows }))
}

/// A message with what the page says about it.
struct Mail {
    m: Message,
    /// Sent by the signed-in user or one of their agents.
    mine: bool,
    readers: Vec<String>,
}

async fn mails(web: &Web, s: &Session, rows: Vec<Message>) -> Result<Vec<Mail>, PageError> {
    let mut readers = web.store.readers(&rows).await?;
    let me = format!("{}/", s.caller.user);
    Ok(rows
        .into_iter()
        .map(|m| Mail {
            mine: m.sender.starts_with(&me),
            readers: readers.remove(&m.id).unwrap_or_default(),
            m,
        })
        .collect())
}

/// Addresses to offer when writing to a project: its members' agents, then
/// the members themselves.
pub async fn addresses(web: &Web, s: &Session, project: &str) -> Result<Vec<String>, PageError> {
    let members = web.store.members(&s.caller, Some(project)).await?;
    let agents = web.store.agents(&s.caller, Some(project)).await?;
    let is_member = |a: &str| members.iter().any(|m| a.split('/').next() == Some(&m.user));
    Ok(agents
        .into_iter()
        .map(|a| a.address)
        .filter(|a| is_member(a))
        .chain(members.iter().map(|m| m.user.clone()))
        .collect())
}

/// What the message form holds.
#[derive(Default)]
struct Draft {
    to: String,
    subject: String,
    body: String,
    reply_to: String,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "messages.html")]
struct MessagesPage {
    c: Chrome,
    rows: Vec<Mail>,
    draft: Draft,
    addresses: Vec<String>,
    can_write: bool,
}

pub async fn can_write(web: &Web, s: &Session, project: &str) -> bool {
    web.store
        .project(&s.caller, Some(project), crate::auth::Role::Write)
        .await
        .is_ok()
}

async fn messages_view(web: &Web, s: &Session, project: &str, draft: Draft) -> PageResult {
    let rows = web
        .store
        .user_messages(&s.caller, Some(project), 200)
        .await?;
    Ok(render(&MessagesPage {
        rows: mails(web, s, rows).await?,
        draft,
        addresses: addresses(web, s, project).await?,
        can_write: can_write(web, s, project).await,
        c: web.chrome(s, project, "messages").await?,
    }))
}

#[derive(Deserialize)]
struct ComposeQuery {
    /// Opens the message form addressed to this agent.
    to: Option<String>,
}

async fn messages(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(project): Path<String>,
    Query(q): Query<ComposeQuery>,
) -> PageResult {
    let draft = Draft {
        to: q.to.unwrap_or_default(),
        ..Draft::default()
    };
    messages_view(&web, &s, &project, draft).await
}

#[derive(Template)]
#[template(path = "message.html")]
struct MessagePage {
    c: Chrome,
    title: String,
    rows: Vec<Mail>,
    draft: Draft,
    addresses: Vec<String>,
    can_write: bool,
}

/// A whole conversation, with a reply form.
async fn message_view(web: &Web, s: &Session, id: Uuid, draft: Option<Draft>) -> PageResult {
    let rows = web.store.thread(&s.caller, id).await?;
    let project = rows[0].project.clone();
    let title = rows
        .iter()
        .map(|m| m.subject.trim())
        .find(|t| !t.is_empty())
        .unwrap_or("Conversation")
        .to_string();
    let rows = mails(web, s, rows).await?;
    // Answer whoever wrote last; after one's own message, write to the same
    // recipient again.
    let last = rows.iter().rev().find(|r| !r.mine).or(rows.last());
    let draft = draft.unwrap_or_else(|| Draft {
        to: last
            .map(|r| if r.mine { &r.m.recipient } else { &r.m.sender })
            .cloned()
            .unwrap_or_default(),
        reply_to: rows.last().map(|r| r.m.id.to_string()).unwrap_or_default(),
        ..Draft::default()
    });
    Ok(render(&MessagePage {
        title,
        rows,
        draft,
        addresses: addresses(web, s, &project).await?,
        can_write: can_write(web, s, &project).await,
        c: web.chrome(s, &project, "messages").await?,
    }))
}

async fn message(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(id): Path<Uuid>,
) -> PageResult {
    message_view(&web, &s, id, None).await
}

#[derive(Deserialize)]
struct MessageForm {
    csrf: String,
    to: String,
    #[serde(default)]
    subject: String,
    body: String,
    #[serde(default)]
    reply_to: String,
}

/// Sends mail as `user/dashboard`.
async fn send_message(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(project): Path<String>,
    Form(f): Form<MessageForm>,
) -> PageResult {
    check_csrf(&s, &f.csrf)?;
    let to = match f.to.trim().to_lowercase().as_str() {
        "everyone" => "*".to_string(),
        t => t.to_string(),
    };
    let parent = match f.reply_to.as_str() {
        "" => None,
        id => Some(
            Uuid::parse_str(id)
                .map_err(|_| PageError(Error::BadRequest("bad message id".into())))?,
        ),
    };
    // Browsers send line breaks in text areas as CRLF.
    let body = f.body.replace("\r\n", "\n");
    let sent = web
        .store
        .send(
            &s.caller,
            Some(&project),
            &to,
            f.subject.trim(),
            body.trim_end(),
            parent,
        )
        .await;
    match sent {
        Ok(id) => Ok(Redirect::to(&format!("/message/{id}")).into_response()),
        Err(e @ (Error::BadRequest(_) | Error::NotFound(_))) => {
            let draft = Draft {
                to,
                subject: f.subject,
                body,
                reply_to: f.reply_to,
                error: Some(e.to_string()),
            };
            match parent {
                Some(id) => message_view(&web, &s, id, Some(draft)).await,
                None => messages_view(&web, &s, &project, draft).await,
            }
        }
        Err(e) => Err(e.into()),
    }
}

pub const KINDS: [(&str, &str); 5] = [
    ("", "Everything"),
    ("memory", "Memories"),
    ("plan", "Plans"),
    ("media", "Files"),
    ("message", "Messages"),
];

#[derive(Template)]
#[template(path = "search.html")]
struct SearchPage {
    c: Chrome,
    q: String,
    kind: String,
    hits: Vec<Hit>,
}

#[derive(Deserialize)]
struct SearchQuery {
    q: Option<String>,
    kind: Option<String>,
}

/// Searches every project the user can open.
async fn search(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Query(q): Query<SearchQuery>,
) -> PageResult {
    let query = q.q.unwrap_or_default().trim().to_string();
    let kind = q
        .kind
        .filter(|k| KINDS.iter().any(|(id, _)| id == k))
        .unwrap_or_default();
    let kinds: Vec<String> = Some(kind.clone())
        .filter(|k| !k.is_empty())
        .into_iter()
        .collect();
    let hits = if query.is_empty() {
        Vec::new()
    } else {
        web.store.search_all(&s.caller, &query, &kinds, 40).await?
    };
    let mut c = web.chrome(&s, "", "search").await?;
    c.query = query.clone();
    Ok(render(&SearchPage {
        c,
        q: query,
        kind,
        hits,
    }))
}

// ---------------------------------------------------------------- details

async fn project_of(web: &Web, table: &str, id: Uuid) -> Result<String, PageError> {
    let slug: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT p.slug FROM {table} x JOIN projects p ON p.id = x.project_id WHERE x.id = $1"
    )))
    .bind(id)
    .fetch_optional(&web.store.pool)
    .await?;
    slug.ok_or_else(|| PageError(Error::NotFound("not found".into())))
}

#[derive(Template)]
#[template(path = "memory.html")]
struct MemoryPage {
    c: Chrome,
    m: Memory,
    html: String,
}

async fn memory(State(web): State<Web>, SignedIn(s): SignedIn, Path(id): Path<Uuid>) -> PageResult {
    let m = web.store.memory(&s.caller, id).await?;
    let project = project_of(&web, "memories", id).await?;
    let html = markdown(&m.body);
    let c = web.chrome(&s, &project, "memories").await?;
    Ok(render(&MemoryPage { c, m, html }))
}

#[derive(Template)]
#[template(path = "plan.html")]
struct PlanPage {
    c: Chrome,
    p: Plan,
    html: String,
}

async fn plan(State(web): State<Web>, SignedIn(s): SignedIn, Path(id): Path<Uuid>) -> PageResult {
    let p = web.store.plan(&s.caller, id).await?;
    let project = project_of(&web, "plans", id).await?;
    let html = markdown(&p.body);
    let c = web.chrome(&s, &project, "plans").await?;
    Ok(render(&PlanPage { c, p, html }))
}

#[derive(Template)]
#[template(path = "file.html")]
struct FilePage {
    c: Chrome,
    f: MediaInfo,
    text: Option<String>,
    shares: Vec<ShareInfo>,
    new_link: Option<String>,
    can_write: bool,
}

#[derive(Deserialize)]
struct FileQuery {
    /// A share link created on the previous request, shown once.
    created: Option<String>,
}

async fn file(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(id): Path<Uuid>,
    Query(q): Query<FileQuery>,
) -> PageResult {
    let f = web.store.media_info(&s.caller, id).await?;
    let can_write = can_write(&web, &s, &f.project).await;
    let text =
        if (f.mime.starts_with("text/") || f.mime == "application/json") && f.size <= 512 * 1024 {
            let (_, bytes) = web.store.read_media(&s.caller, id).await?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        } else {
            None
        };
    let shares = web.store.list_shares(&s.caller, None, Some(id)).await?;
    let c = web.chrome(&s, &f.project.clone(), "files").await?;
    Ok(render(&FilePage {
        c,
        f,
        text,
        shares,
        new_link: q.created,
        can_write,
    }))
}

/// Headers for serving stored files. The sandbox policy stops an uploaded
/// HTML or SVG file from running script with the dashboard's origin.
pub fn file_headers(info: &MediaInfo, attachment: bool) -> [(header::HeaderName, String); 4] {
    let disposition = format!(
        "{}; filename=\"{}\"",
        if attachment { "attachment" } else { "inline" },
        info.filename.replace(['"', '\r', '\n', '\\'], "_")
    );
    [
        (header::CONTENT_TYPE, info.mime.clone()),
        (header::CONTENT_DISPOSITION, disposition),
        (header::CONTENT_SECURITY_POLICY, "sandbox; default-src 'none'; img-src 'self' data:; media-src 'self'; style-src 'unsafe-inline'".into()),
        (header::CACHE_CONTROL, "private, max-age=300".into()),
    ]
}

#[derive(Deserialize)]
struct RawQuery {
    download: Option<String>,
}

async fn file_raw(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(id): Path<Uuid>,
    Query(q): Query<RawQuery>,
) -> PageResult {
    let (info, bytes) = web.store.read_media(&s.caller, id).await?;
    Ok((file_headers(&info, q.download.is_some()), bytes).into_response())
}

#[derive(Deserialize)]
struct ShareForm {
    csrf: String,
    /// Hours until the link stops working; empty or 0 means never.
    expires: Option<String>,
}

async fn share(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(f): Form<ShareForm>,
) -> PageResult {
    check_csrf(&s, &f.csrf)?;
    let hours = match f.expires.as_deref().map(str::trim) {
        None | Some("") | Some("0") => None,
        Some(h) => Some(h.parse::<i64>().map_err(|_| {
            PageError(Error::BadRequest("expiry must be a number of hours".into()))
        })?),
    };
    let new = web.store.share_media(&s.caller, id, hours).await?;
    let link = format!("{}{}", web.base_url(&headers), new.path);
    Ok(Redirect::to(&format!("/file/{id}?created={}", urlencode(&link))).into_response())
}

async fn revoke_share(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(slug): Path<String>,
    Form(f): Form<CsrfForm>,
) -> PageResult {
    check_csrf(&s, &f.csrf)?;
    let media_id = web.store.revoke_share(&s.caller, &slug).await?;
    Ok(Redirect::to(&format!("/file/{media_id}")).into_response())
}

#[derive(Deserialize)]
struct ShareQuery {
    token: Option<String>,
    download: Option<String>,
}

/// Public share link. No account needed; the token in the URL is the key.
async fn open_share(
    State(web): State<Web>,
    Path(slug): Path<String>,
    Query(q): Query<ShareQuery>,
) -> Response {
    let Some(token) = q.token else {
        return share_missing();
    };
    match web.store.open_share(&slug, &token).await {
        Ok((info, bytes)) => {
            let mut resp = (file_headers(&info, q.download.is_some()), bytes).into_response();
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            resp
        }
        Err(Error::Internal(e)) => {
            tracing::error!("share {slug}: {e:#}");
            PageError(Error::Internal(e)).into_response()
        }
        Err(_) => share_missing(),
    }
}

fn share_missing() -> Response {
    let page = ErrorPage {
        status: 404,
        message: "This link does not exist, has expired, or was revoked. Ask whoever sent it for a new one.".into(),
    };
    (StatusCode::NOT_FOUND, render(&page)).into_response()
}

// ---------------------------------------------------------------- account

#[derive(Template)]
#[template(path = "account.html")]
struct AccountPage {
    c: Chrome,
    tokens: Vec<TokenInfo>,
    new_token: Option<String>,
    notice: Option<String>,
    error: Option<String>,
}

async fn account_view(
    web: &Web,
    s: &Session,
    new_token: Option<String>,
    notice: Option<String>,
    error: Option<String>,
) -> PageResult {
    let tokens = account::list_tokens(&web.store.pool, s.caller.user_id).await?;
    let c = web.chrome(s, "", "account").await?;
    Ok(render(&AccountPage {
        c,
        tokens,
        new_token,
        notice,
        error,
    }))
}

async fn account_page(State(web): State<Web>, SignedIn(s): SignedIn) -> PageResult {
    account_view(&web, &s, None, None, None).await
}

#[derive(Deserialize)]
struct PasswordForm {
    csrf: String,
    current: String,
    new: String,
    confirm: String,
}

async fn change_password(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Form(f): Form<PasswordForm>,
) -> PageResult {
    check_csrf(&s, &f.csrf)?;
    let ok = account::verify_login(&web.store.pool, &s.caller.user, &f.current).await?;
    if ok.is_none() {
        return account_view(
            &web,
            &s,
            None,
            None,
            Some("Your current password is not right.".into()),
        )
        .await;
    }
    if f.new != f.confirm {
        return account_view(
            &web,
            &s,
            None,
            None,
            Some("The new passwords do not match.".into()),
        )
        .await;
    }
    if let Err(e) = account::set_password(&web.store.pool, s.caller.user_id, &f.new).await {
        return account_view(&web, &s, None, None, Some(e.to_string())).await;
    }
    // Changing the password ends every session, including this one.
    Ok(Redirect::to("/login").into_response())
}

#[derive(Deserialize)]
struct TokenForm {
    csrf: String,
    label: String,
}

async fn new_token(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Form(f): Form<TokenForm>,
) -> PageResult {
    check_csrf(&s, &f.csrf)?;
    let token = create_token(&web.store.pool, s.caller.user_id, f.label.trim()).await?;
    account_view(&web, &s, Some(token), None, None).await
}

async fn revoke_token(
    State(web): State<Web>,
    SignedIn(s): SignedIn,
    Path(id): Path<Uuid>,
    Form(f): Form<CsrfForm>,
) -> PageResult {
    check_csrf(&s, &f.csrf)?;
    account::revoke_token(&web.store.pool, s.caller.user_id, id).await?;
    account_view(&web, &s, None, Some("Token revoked.".into()), None).await
}

// ---------------------------------------------------------------- static

const CSS: &str = include_str!("../static/app.css");
const JS: &str = include_str!("../static/app.js");

/// Hash of the stylesheet and script, put in their URLs. A new release gets
/// new URLs, so browsers and proxies never pair new pages with old styles.
pub fn assets() -> &'static str {
    use sha2::{Digest, Sha256};
    static HASH: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let mut h = Sha256::new();
        h.update(CSS);
        h.update(JS);
        hex::encode(&h.finalize()[..6])
    });
    &HASH
}

fn asset(mime: &'static str, cache: &'static str, body: &'static [u8]) -> Response {
    (
        [(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, cache)],
        body,
    )
        .into_response()
}

const VERSIONED: &str = "public, max-age=31536000, immutable";
const ICON: &str = "public, max-age=86400";

async fn css() -> Response {
    asset("text/css; charset=utf-8", VERSIONED, CSS.as_bytes())
}

async fn js() -> Response {
    asset("text/javascript; charset=utf-8", VERSIONED, JS.as_bytes())
}

async fn favicon_svg() -> Response {
    asset(
        "image/svg+xml",
        ICON,
        include_bytes!("../static/favicon.svg"),
    )
}

async fn favicon_ico() -> Response {
    asset(
        "image/x-icon",
        ICON,
        include_bytes!("../static/favicon.ico"),
    )
}

async fn touch_icon() -> Response {
    asset(
        "image/png",
        ICON,
        include_bytes!("../static/apple-touch-icon.png"),
    )
}
