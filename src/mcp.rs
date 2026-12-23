//! MCP tools. Each tool resolves the caller from the HTTP request that
//! carried it, then delegates to [`Store`].

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use rmcp::handler::server::common::Extension;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::Caller;
use crate::error::Error;
use crate::store::{MemoryPatch, Step, StepChange, Store};

type Parts = axum::http::request::Parts;
type ToolResult = Result<CallToolResult, ErrorData>;

const INSTRUCTIONS: &str = "\
Shared workspace for agents working on the same projects. Everything lives in a project; \
tools take an optional `project` and fall back to the X-Commons-Project header.

Pick the project once, at the start of the conversation, before you need it. Call `whoami`; \
if it shows no default project, call `project_list` and choose the project that matches \
the work (for code, usually the repository's name). If none fits, create it with \
`project_create`. Then pass that `project` on every call.

Memories hold durable facts, decisions and findings other agents should know. \
Search before you store, and update an existing memory rather than adding a near-duplicate.

Plans hold multi-step work. Claim a step by setting its owner and status 'doing', \
and mark it 'done' when finished, so other agents do not repeat it. People see the steps of \
active plans as cards on a board, where they can move them, add more, and assign one to you.

Media holds files: screenshots, logs, diagrams, exports. media_share makes a public link \
for someone without an account.

Messages go to 'user/agent', to a user name (all of that user's agents), or to '*' \
(everyone in the project). `project_agents` lists who is there. Your own address is in \
`whoami`; it can carry a number when you run more than once. Check `inbox` when you start and after long tasks.";

#[derive(Clone)]
pub struct Commons {
    store: Store,
    public_url: Option<String>,
    tool_router: ToolRouter<Self>,
}

fn caller(parts: &Parts) -> Result<&Caller, ErrorData> {
    parts
        .extensions
        .get::<Caller>()
        .ok_or_else(|| ErrorData::internal_error("request was not authenticated", None))
}

fn json<T: Serialize>(value: &T) -> ToolResult {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn parse_id(s: &str) -> Result<Uuid, ErrorData> {
    Uuid::parse_str(s)
        .map_err(|_| ErrorData::invalid_params(format!("'{s}' is not a valid id"), None))
}

fn limit(l: Option<i64>) -> i64 {
    l.unwrap_or(50)
}

// ---------------------------------------------------------------- parameters

#[derive(Deserialize, JsonSchema)]
pub struct ProjectArg {
    /// Project slug. Defaults to the X-Commons-Project header.
    pub project: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ProjectCreate {
    /// Short identifier: lowercase letters, digits, '-', '_' or '.'.
    pub slug: String,
    /// Display name. Defaults to the slug.
    #[serde(default)]
    pub name: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct Grant {
    pub project: Option<String>,
    /// User name to grant access to.
    pub user: String,
    /// read, write, admin, or none to remove the user.
    pub role: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct Remember {
    pub project: Option<String>,
    /// One line that says what this memory is about.
    pub title: String,
    pub body: String,
    /// Free-form category, for example note, decision, fact, howto, bug. Defaults to note.
    pub kind: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct IdArg {
    pub id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct MemoryUpdate {
    pub id: String,
    pub title: Option<String>,
    pub body: Option<String>,
    pub kind: Option<String>,
    /// Replaces the full tag list.
    pub tags: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MemoryList {
    pub project: Option<String>,
    pub kind: Option<String>,
    pub tag: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct Search {
    pub project: Option<String>,
    /// Natural language or keywords. Both are matched.
    pub query: String,
    /// Restrict to some of: memory, plan, media, message. Empty searches all.
    #[serde(default)]
    pub kinds: Vec<String>,
    pub limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PlanCreate {
    pub project: Option<String>,
    pub title: String,
    /// Goal, context and constraints, in markdown.
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub steps: Vec<Step>,
    /// draft, active, done or abandoned. Defaults to active.
    pub status: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PlanList {
    pub project: Option<String>,
    /// draft, active, done or abandoned.
    pub status: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct StepEdit {
    /// Index of the step to change, starting at 0. Leave out to append a new step.
    pub index: Option<usize>,
    pub text: Option<String>,
    /// todo, doing, done or skipped.
    pub status: Option<String>,
    /// Agent address that owns the step. Empty string clears it.
    pub owner: Option<String>,
    /// Empty string clears it.
    pub note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PlanUpdate {
    pub id: String,
    pub title: Option<String>,
    pub body: Option<String>,
    /// draft, active, done or abandoned.
    pub status: Option<String>,
    /// Step edits, applied in order.
    #[serde(default)]
    pub steps: Vec<StepEdit>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MediaPut {
    pub project: Option<String>,
    pub filename: String,
    /// File content, base64 encoded. For large files use the HTTP upload endpoint.
    pub content_base64: String,
    /// MIME type. Guessed from the filename when left out.
    pub mime: Option<String>,
    /// What the file shows or contains. This is what search matches against.
    #[serde(default)]
    pub description: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct MediaList {
    pub project: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ShareArgs {
    /// Id of the file to share.
    pub id: String,
    /// Hours until the link stops working. Leave out for a link that works until revoked.
    pub expires_in_hours: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ShareList {
    pub project: Option<String>,
    /// Only links to this file.
    pub id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ShareSlug {
    /// The slug from the link: /media/<slug>.
    pub slug: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct SendArgs {
    pub project: Option<String>,
    /// 'user/agent', a user name, or '*' for everyone in the project.
    pub to: String,
    #[serde(default)]
    pub subject: String,
    pub body: String,
    /// Id of the message this answers.
    pub reply_to: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct Inbox {
    /// Project slug. Leave out to read every project you belong to.
    pub project: Option<String>,
    /// Include messages already read. Defaults to false.
    #[serde(default)]
    pub include_read: bool,
    /// Mark returned messages as read. Defaults to true.
    pub mark_read: Option<bool>,
    pub limit: Option<i64>,
}

#[derive(Serialize)]
struct WhoAmI<'a> {
    address: String,
    user: &'a str,
    agent: &'a str,
    admin: bool,
    default_project: Option<&'a str>,
}

// ---------------------------------------------------------------- tools

#[tool_router(router = tool_router)]
impl Commons {
    pub fn new(store: Store, public_url: Option<String>) -> Self {
        Self {
            store,
            public_url,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(description = "Show your address, user, and default project.")]
    async fn whoami(&self, Extension(parts): Extension<Parts>) -> ToolResult {
        let c = caller(&parts)?;
        json(&WhoAmI {
            address: c.address(),
            user: &c.user,
            agent: &c.agent,
            admin: c.is_admin,
            default_project: c.default_project.as_deref(),
        })
    }

    #[tool(description = "List the projects you can access and your role in each.")]
    async fn project_list(&self, Extension(parts): Extension<Parts>) -> ToolResult {
        json(&self.store.list_projects(caller(&parts)?).await?)
    }

    #[tool(description = "Create a project. You become its admin.")]
    async fn project_create(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ProjectCreate>,
    ) -> ToolResult {
        self.store
            .create_project(caller(&parts)?, &p.slug, &p.name)
            .await?;
        json(&serde_json::json!({ "created": p.slug }))
    }

    #[tool(
        description = "List the agents involved in a project or online now, with the address to message each one at. Online means active in the last few minutes."
    )]
    async fn project_agents(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ProjectArg>,
    ) -> ToolResult {
        json(
            &self
                .store
                .agents(caller(&parts)?, p.project.as_deref())
                .await?,
        )
    }

    #[tool(description = "List a project's members and their roles.")]
    async fn project_members(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ProjectArg>,
    ) -> ToolResult {
        json(
            &self
                .store
                .members(caller(&parts)?, p.project.as_deref())
                .await?,
        )
    }

    #[tool(
        description = "Give a user read, write or admin access to a project, or remove them with 'none'. Needs project admin."
    )]
    async fn project_grant(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<Grant>,
    ) -> ToolResult {
        self.store
            .grant(caller(&parts)?, p.project.as_deref(), &p.user, &p.role)
            .await?;
        json(&serde_json::json!({ "user": p.user, "role": p.role }))
    }

    #[tool(
        description = "Store a memory: a fact, decision, finding or how-to that other agents should be able to find later."
    )]
    async fn memory_store(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<Remember>,
    ) -> ToolResult {
        let id = self
            .store
            .remember(
                caller(&parts)?,
                p.project.as_deref(),
                p.kind.as_deref().unwrap_or("note"),
                &p.title,
                &p.body,
                &p.tags,
            )
            .await?;
        json(&serde_json::json!({ "id": id }))
    }

    #[tool(description = "Read one memory in full.")]
    async fn memory_get(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<IdArg>,
    ) -> ToolResult {
        json(&self.store.memory(caller(&parts)?, parse_id(&p.id)?).await?)
    }

    #[tool(description = "Change a memory. Fields left out keep their value.")]
    async fn memory_update(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<MemoryUpdate>,
    ) -> ToolResult {
        let id = parse_id(&p.id)?;
        let patch = MemoryPatch {
            kind: p.kind,
            title: p.title,
            body: p.body,
            tags: p.tags,
        };
        self.store.update_memory(caller(&parts)?, id, patch).await?;
        json(&serde_json::json!({ "updated": id }))
    }

    #[tool(description = "Delete a memory that is wrong or no longer true.")]
    async fn memory_delete(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<IdArg>,
    ) -> ToolResult {
        let id = parse_id(&p.id)?;
        self.store.forget(caller(&parts)?, id).await?;
        json(&serde_json::json!({ "deleted": id }))
    }

    #[tool(description = "List recent memories, newest first, optionally filtered by kind or tag.")]
    async fn memory_list(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<MemoryList>,
    ) -> ToolResult {
        let rows = self
            .store
            .list_memories(
                caller(&parts)?,
                p.project.as_deref(),
                p.kind.as_deref(),
                p.tag.as_deref(),
                limit(p.limit),
            )
            .await?;
        json(&rows)
    }

    #[tool(
        description = "Search memories, plans, media and your messages by meaning and by keyword. Use this before storing something new."
    )]
    async fn search(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<Search>,
    ) -> ToolResult {
        let rows = self
            .store
            .search(
                caller(&parts)?,
                p.project.as_deref(),
                &p.query,
                &p.kinds,
                p.limit.unwrap_or(10),
            )
            .await?;
        json(&rows)
    }

    #[tool(description = "Create a plan with an ordered list of steps.")]
    async fn plan_create(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<PlanCreate>,
    ) -> ToolResult {
        let id = self
            .store
            .create_plan(
                caller(&parts)?,
                p.project.as_deref(),
                &p.title,
                &p.body,
                p.steps,
                p.status.as_deref().unwrap_or("active"),
            )
            .await?;
        json(&serde_json::json!({ "id": id }))
    }

    #[tool(description = "Read a plan with all its steps.")]
    async fn plan_get(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<IdArg>,
    ) -> ToolResult {
        json(&self.store.plan(caller(&parts)?, parse_id(&p.id)?).await?)
    }

    #[tool(description = "List plans with their progress, newest first.")]
    async fn plan_list(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<PlanList>,
    ) -> ToolResult {
        let rows = self
            .store
            .list_plans(
                caller(&parts)?,
                p.project.as_deref(),
                p.status.as_deref(),
                limit(p.limit),
            )
            .await?;
        json(&rows)
    }

    #[tool(
        description = "Change a plan: title, body, status, and step edits. To claim a step, set its owner to your address and its status to doing."
    )]
    async fn plan_update(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<PlanUpdate>,
    ) -> ToolResult {
        let id = parse_id(&p.id)?;
        let changes = p
            .steps
            .into_iter()
            .map(|s| StepChange {
                index: s.index,
                text: s.text,
                status: s.status,
                owner: s.owner,
                note: s.note,
            })
            .collect();
        let plan = self
            .store
            .update_plan(caller(&parts)?, id, p.title, p.body, p.status, changes)
            .await?;
        json(&plan)
    }

    #[tool(description = "Delete a plan.")]
    async fn plan_delete(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<IdArg>,
    ) -> ToolResult {
        let id = parse_id(&p.id)?;
        self.store.delete_plan(caller(&parts)?, id).await?;
        json(&serde_json::json!({ "deleted": id }))
    }

    #[tool(description = "Upload a file. Give it a description so search can find it.")]
    async fn media_upload(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<MediaPut>,
    ) -> ToolResult {
        let bytes = B64
            .decode(p.content_base64.trim())
            .map_err(|e| ErrorData::invalid_params(format!("content_base64: {e}"), None))?;
        let info = self
            .store
            .put_media(
                caller(&parts)?,
                p.project.as_deref(),
                &p.filename,
                p.mime.as_deref(),
                &p.description,
                &bytes,
            )
            .await?;
        json(&info)
    }

    #[tool(
        description = "Fetch a file. Images come back as images, text files as text, anything else as metadata and a download path."
    )]
    async fn media_get(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<IdArg>,
    ) -> ToolResult {
        let c = caller(&parts)?;
        let id = parse_id(&p.id)?;
        let info = self.store.media_info(c, id).await?;
        let meta = serde_json::to_string_pretty(&serde_json::json!({
            "media": info,
            "download": format!("/api/v1/media/{id}"),
        }))
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        let mut content = vec![ContentBlock::text(meta)];
        const INLINE_LIMIT: i64 = 5 * 1024 * 1024;
        if info.size <= INLINE_LIMIT {
            if info.mime.starts_with("image/") {
                let (_, bytes) = self.store.read_media(c, id).await?;
                content.push(ContentBlock::image(B64.encode(bytes), info.mime.clone()));
            } else if info.mime.starts_with("text/") || info.mime == "application/json" {
                let (_, bytes) = self.store.read_media(c, id).await?;
                content.push(ContentBlock::text(
                    String::from_utf8_lossy(&bytes).into_owned(),
                ));
            }
        }
        Ok(CallToolResult::success(content))
    }

    #[tool(description = "List files in a project, newest first.")]
    async fn media_list(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<MediaList>,
    ) -> ToolResult {
        json(
            &self
                .store
                .list_media(caller(&parts)?, p.project.as_deref(), limit(p.limit))
                .await?,
        )
    }

    #[tool(description = "Delete a file.")]
    async fn media_delete(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<IdArg>,
    ) -> ToolResult {
        let id = parse_id(&p.id)?;
        self.store.delete_media(caller(&parts)?, id).await?;
        json(&serde_json::json!({ "deleted": id }))
    }

    #[tool(
        description = "Create a public link to a file. Anyone with the link can download it without an account, until it expires or is revoked. The link is only shown once."
    )]
    async fn media_share(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ShareArgs>,
    ) -> ToolResult {
        let id = parse_id(&p.id)?;
        let share = self
            .store
            .share_media(caller(&parts)?, id, p.expires_in_hours)
            .await?;
        let base = self.base_url(&parts);
        json(&serde_json::json!({
            "url": format!("{base}{}", share.path),
            "slug": share.slug,
            "expires_at": share.expires_at,
        }))
    }

    #[tool(description = "List share links for a project or one file. Tokens are not shown.")]
    async fn media_shares(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ShareList>,
    ) -> ToolResult {
        let id = p.id.as_deref().map(parse_id).transpose()?;
        let rows = self
            .store
            .list_shares(caller(&parts)?, p.project.as_deref(), id)
            .await?;
        let rows: Vec<_> = rows
            .into_iter()
            .map(|s| {
                let active = s.active();
                serde_json::json!({ "share": s, "active": active })
            })
            .collect();
        json(&rows)
    }

    #[tool(description = "Revoke a share link so it stops working.")]
    async fn media_unshare(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ShareSlug>,
    ) -> ToolResult {
        self.store.revoke_share(caller(&parts)?, &p.slug).await?;
        json(&serde_json::json!({ "revoked": p.slug }))
    }

    #[tool(
        description = "Send a message to another agent ('user/agent'), to all of a user's agents ('user'), or to everyone in the project ('*')."
    )]
    async fn message_send(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<SendArgs>,
    ) -> ToolResult {
        let reply_to = p.reply_to.as_deref().map(parse_id).transpose()?;
        let id = self
            .store
            .send(
                caller(&parts)?,
                p.project.as_deref(),
                &p.to,
                &p.subject,
                &p.body,
                reply_to,
            )
            .await?;
        json(&serde_json::json!({ "id": id }))
    }

    #[tool(
        description = "Read messages sent to you. Returns unread messages and marks them read unless told otherwise."
    )]
    async fn inbox(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<Inbox>,
    ) -> ToolResult {
        let rows = self
            .store
            .inbox(
                caller(&parts)?,
                p.project.as_deref(),
                !p.include_read,
                p.mark_read.unwrap_or(true),
                limit(p.limit),
            )
            .await?;
        json(&rows)
    }

    #[tool(
        description = "Show a whole conversation: the first message and every reply, oldest first."
    )]
    async fn message_thread(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<IdArg>,
    ) -> ToolResult {
        json(&self.store.thread(caller(&parts)?, parse_id(&p.id)?).await?)
    }
}

impl Commons {
    fn base_url(&self, parts: &Parts) -> String {
        if let Some(u) = &self.public_url {
            return u.trim_end_matches('/').to_string();
        }
        let get = |n: &str| parts.headers.get(n).and_then(|v| v.to_str().ok());
        let host = get("host").unwrap_or("localhost");
        let proto = get("x-forwarded-proto").unwrap_or(
            if host.starts_with("localhost") || host.starts_with("127.") {
                "http"
            } else {
                "https"
            },
        );
        format!("{proto}://{host}")
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Commons {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("commons", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

impl From<Error> for CallToolResult {
    fn from(e: Error) -> Self {
        CallToolResult::error(vec![ContentBlock::text(e.to_string())])
    }
}
