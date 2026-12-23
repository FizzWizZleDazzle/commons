//! Data access. Every function takes the [`Caller`] and checks project
//! membership before touching data, so the MCP and HTTP layers can stay thin.

use std::collections::HashMap;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use pgvector::Vector;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::types::Json;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::auth::{Caller, Role, valid_name};
use crate::embed::Embedder;
use crate::error::{Error, Result};

#[derive(Clone)]
pub struct Store {
    pub pool: PgPool,
    pub embedder: Embedder,
    pub media_dir: PathBuf,
    pub max_media_bytes: usize,
}

#[derive(Clone, Debug)]
pub struct Project {
    pub id: Uuid,
    pub slug: String,
}

// ---------------------------------------------------------------- projects

#[derive(Serialize, FromRow)]
pub struct ProjectInfo {
    pub slug: String,
    pub name: String,
    pub role: String,
}

#[derive(Serialize, FromRow)]
pub struct MemberInfo {
    pub user: String,
    pub role: String,
}

impl Store {
    /// Finds the project named by `slug`, or the caller's default project,
    /// and checks the caller holds at least `min` on it.
    pub async fn project(&self, caller: &Caller, slug: Option<&str>, min: Role) -> Result<Project> {
        let slug = slug
            .map(str::to_string)
            .or_else(|| caller.default_project.clone())
            .ok_or_else(|| {
                Error::BadRequest(
                    "no project given; pass `project` or set the X-Commons-Project header".into(),
                )
            })?;
        let row: Option<(Uuid, Option<String>)> = sqlx::query_as(
            "SELECT p.id, m.role FROM projects p
             LEFT JOIN members m ON m.project_id = p.id AND m.user_id = $2
             WHERE p.slug = $1",
        )
        .bind(&slug)
        .bind(caller.user_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some((id, role)) = row else {
            return Err(Error::NotFound(format!("project '{slug}' not found")));
        };
        if !caller.is_admin {
            let role = match role {
                Some(r) => Role::parse(&r)?,
                None => return Err(Error::NotFound(format!("project '{slug}' not found"))),
            };
            if role < min {
                return Err(Error::Forbidden(format!(
                    "'{}' access to project '{slug}' is required",
                    min.as_str()
                )));
            }
        }
        if caller.agent != crate::agents::DASHBOARD {
            sqlx::query(
                "INSERT INTO agent_projects AS a (project_id, address) VALUES ($1, $2)
                 ON CONFLICT (project_id, address) DO UPDATE SET last_seen = now()
                 WHERE a.last_seen < now() - interval '1 minute'",
            )
            .bind(id)
            .bind(caller.address())
            .execute(&self.pool)
            .await?;
        }
        Ok(Project { id, slug })
    }

    pub async fn create_project(&self, caller: &Caller, slug: &str, name: &str) -> Result<()> {
        insert_project(&self.pool, slug, name, Some(caller.user_id)).await?;
        Ok(())
    }

    pub async fn list_projects(&self, caller: &Caller) -> Result<Vec<ProjectInfo>> {
        let rows = sqlx::query_as(
            "SELECT p.slug, p.name, COALESCE(m.role, 'admin') AS role FROM projects p
             LEFT JOIN members m ON m.project_id = p.id AND m.user_id = $1
             WHERE m.user_id IS NOT NULL OR $2
             ORDER BY p.slug",
        )
        .bind(caller.user_id)
        .bind(caller.is_admin)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn members(&self, caller: &Caller, slug: Option<&str>) -> Result<Vec<MemberInfo>> {
        let p = self.project(caller, slug, Role::Read).await?;
        let rows = sqlx::query_as(
            "SELECT u.name AS user, m.role FROM members m JOIN users u ON u.id = m.user_id
             WHERE m.project_id = $1 ORDER BY u.name",
        )
        .bind(p.id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Sets `user`'s role on a project, or removes them when `role` is "none".
    pub async fn grant(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        user: &str,
        role: &str,
    ) -> Result<()> {
        let p = self.project(caller, slug, Role::Admin).await?;
        set_member(&self.pool, p.id, user, role).await
    }

    /// Embeds text, or returns `None` if the embedding server fails. Rows
    /// stored without a vector are filled in later by [`Store::backfill`].
    async fn try_embed(&self, text: &str) -> Option<Vector> {
        match self.embedder.embed(text).await {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("embedding failed, will retry in the background: {e:#}");
                None
            }
        }
    }
}

/// Creates a project. `owner`, when given, becomes its admin. Shared by the
/// MCP tool, the command line and the dashboard.
pub async fn insert_project(
    pool: &PgPool,
    slug: &str,
    name: &str,
    owner: Option<Uuid>,
) -> Result<Uuid> {
    if !valid_name(slug) {
        return Err(Error::BadRequest(format!(
            "invalid project slug '{slug}': use lowercase letters, digits, '-', '_' or '.'"
        )));
    }
    let id = Uuid::new_v4();
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO projects (id, slug, name) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(slug)
        .bind(if name.trim().is_empty() {
            slug
        } else {
            name.trim()
        })
        .execute(&mut *tx)
        .await?;
    if let Some(owner) = owner {
        sqlx::query("INSERT INTO members (project_id, user_id, role) VALUES ($1, $2, 'admin')")
            .bind(id)
            .bind(owner)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(id)
}

/// Sets a user's role on a project, or removes them when `role` is "none".
pub async fn set_member(pool: &PgPool, project_id: Uuid, user: &str, role: &str) -> Result<()> {
    let user_id = crate::account::user_id(pool, user).await?;
    if role == "none" {
        sqlx::query("DELETE FROM members WHERE project_id = $1 AND user_id = $2")
            .bind(project_id)
            .bind(user_id)
            .execute(pool)
            .await?;
    } else {
        let role = Role::parse(role)?;
        sqlx::query(
            "INSERT INTO members (project_id, user_id, role) VALUES ($1, $2, $3)
             ON CONFLICT (project_id, user_id) DO UPDATE SET role = EXCLUDED.role",
        )
        .bind(project_id)
        .bind(user_id)
        .bind(role.as_str())
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Every project with its member count, for server admins.
#[derive(Serialize, FromRow)]
pub struct ProjectRow {
    pub slug: String,
    pub name: String,
    pub members: i64,
    pub memories: i64,
    pub created_at: DateTime<Utc>,
}

pub async fn all_projects(pool: &PgPool) -> Result<Vec<ProjectRow>> {
    let rows = sqlx::query_as(
        "SELECT p.slug, p.name,
                (SELECT count(*) FROM members m WHERE m.project_id = p.id) AS members,
                (SELECT count(*) FROM memories x WHERE x.project_id = p.id) AS memories,
                p.created_at
         FROM projects p ORDER BY p.slug",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn project_id(pool: &PgPool, slug: &str) -> Result<Uuid> {
    sqlx::query_scalar("SELECT id FROM projects WHERE slug = $1")
        .bind(slug)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("project '{slug}' not found")))
}

// ---------------------------------------------------------------- memories

#[derive(Serialize, FromRow)]
pub struct Memory {
    pub id: Uuid,
    pub author: String,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Serialize, FromRow)]
pub struct MemorySummary {
    pub id: Uuid,
    pub author: String,
    pub kind: String,
    pub title: String,
    pub tags: Vec<String>,
    pub updated_at: DateTime<Utc>,
}

pub struct MemoryPatch {
    pub kind: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub tags: Option<Vec<String>>,
}

fn memory_text(title: &str, body: &str) -> String {
    format!("{title}\n\n{body}")
}

impl Store {
    pub async fn remember(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        kind: &str,
        title: &str,
        body: &str,
        tags: &[String],
    ) -> Result<Uuid> {
        let p = self.project(caller, slug, Role::Write).await?;
        let id = Uuid::new_v4();
        let embedding = self.try_embed(&memory_text(title, body)).await;
        sqlx::query(
            "INSERT INTO memories (id, project_id, author, kind, title, body, tags, embedding)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(id)
        .bind(p.id)
        .bind(caller.address())
        .bind(kind)
        .bind(title)
        .bind(body)
        .bind(tags)
        .bind(embedding)
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    async fn memory_project(&self, caller: &Caller, id: Uuid, min: Role) -> Result<Project> {
        let slug: String = sqlx::query_scalar(
            "SELECT p.slug FROM memories m JOIN projects p ON p.id = m.project_id WHERE m.id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("memory {id} not found")))?;
        self.project(caller, Some(&slug), min).await
    }

    pub async fn memory(&self, caller: &Caller, id: Uuid) -> Result<Memory> {
        self.memory_project(caller, id, Role::Read).await?;
        let m = sqlx::query_as(
            "SELECT id, author, kind, title, body, tags, created_at, updated_at
             FROM memories WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?;
        Ok(m)
    }

    pub async fn update_memory(&self, caller: &Caller, id: Uuid, patch: MemoryPatch) -> Result<()> {
        self.memory_project(caller, id, Role::Write).await?;
        let mut tx = self.pool.begin().await?;
        let (title, body): (String, String) = sqlx::query_as(
            "UPDATE memories SET
                kind = COALESCE($2, kind), title = COALESCE($3, title),
                body = COALESCE($4, body), tags = COALESCE($5, tags), updated_at = now()
             WHERE id = $1 RETURNING title, body",
        )
        .bind(id)
        .bind(patch.kind)
        .bind(patch.title)
        .bind(patch.body)
        .bind(patch.tags)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        let embedding = self.try_embed(&memory_text(&title, &body)).await;
        sqlx::query("UPDATE memories SET embedding = $2 WHERE id = $1")
            .bind(id)
            .bind(embedding)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn forget(&self, caller: &Caller, id: Uuid) -> Result<()> {
        self.memory_project(caller, id, Role::Write).await?;
        sqlx::query("DELETE FROM memories WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn list_memories(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        kind: Option<&str>,
        tag: Option<&str>,
        limit: i64,
    ) -> Result<Vec<MemorySummary>> {
        let p = self.project(caller, slug, Role::Read).await?;
        let rows = sqlx::query_as(
            "SELECT id, author, kind, title, tags, updated_at FROM memories
             WHERE project_id = $1 AND ($2::text IS NULL OR kind = $2)
               AND ($3::text IS NULL OR $3 = ANY(tags))
             ORDER BY updated_at DESC LIMIT $4",
        )
        .bind(p.id)
        .bind(kind)
        .bind(tag)
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }
}

// ---------------------------------------------------------------- plans

#[derive(Serialize, Deserialize, Clone, Debug, schemars::JsonSchema)]
pub struct Step {
    pub text: String,
    /// todo, doing, done or skipped.
    #[serde(default = "todo")]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

fn todo() -> String {
    "todo".into()
}

const STEP_STATUSES: [&str; 4] = ["todo", "doing", "done", "skipped"];
const PLAN_STATUSES: [&str; 4] = ["draft", "active", "done", "abandoned"];

#[derive(Serialize, FromRow)]
pub struct Plan {
    pub id: Uuid,
    pub author: String,
    pub title: String,
    pub body: String,
    pub status: String,
    pub steps: Json<Vec<Step>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Serialize, FromRow)]
pub struct PlanSummary {
    pub id: Uuid,
    pub author: String,
    pub title: String,
    pub status: String,
    pub steps_done: i64,
    pub steps_total: i64,
    pub updated_at: DateTime<Utc>,
}

pub struct StepChange {
    /// Index of the step to change; `None` appends a new step.
    pub index: Option<usize>,
    pub text: Option<String>,
    pub status: Option<String>,
    pub owner: Option<String>,
    pub note: Option<String>,
}

fn check_status(value: &str, allowed: &[&str], what: &str) -> Result<()> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(Error::BadRequest(format!(
            "unknown {what} status '{value}', expected one of: {}",
            allowed.join(", ")
        )))
    }
}

fn plan_text(title: &str, body: &str, steps: &[Step]) -> String {
    let mut s = memory_text(title, body);
    for step in steps {
        s.push_str("\n- ");
        s.push_str(&step.text);
    }
    s
}

impl Store {
    pub async fn create_plan(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        title: &str,
        body: &str,
        steps: Vec<Step>,
        status: &str,
    ) -> Result<Uuid> {
        check_status(status, &PLAN_STATUSES, "plan")?;
        for s in &steps {
            check_status(&s.status, &STEP_STATUSES, "step")?;
        }
        let p = self.project(caller, slug, Role::Write).await?;
        let id = Uuid::new_v4();
        let embedding = self.try_embed(&plan_text(title, body, &steps)).await;
        sqlx::query(
            "INSERT INTO plans (id, project_id, author, title, body, status, steps, embedding)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(id)
        .bind(p.id)
        .bind(caller.address())
        .bind(title)
        .bind(body)
        .bind(status)
        .bind(Json(&steps))
        .bind(embedding)
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// The project a plan belongs to. Does not check access.
    pub async fn plan_slug(&self, id: Uuid) -> Result<String> {
        sqlx::query_scalar(
            "SELECT p.slug FROM plans x JOIN projects p ON p.id = x.project_id WHERE x.id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("plan {id} not found")))
    }

    async fn plan_project(&self, caller: &Caller, id: Uuid, min: Role) -> Result<Project> {
        let slug = self.plan_slug(id).await?;
        self.project(caller, Some(&slug), min).await
    }

    pub async fn plan(&self, caller: &Caller, id: Uuid) -> Result<Plan> {
        self.plan_project(caller, id, Role::Read).await?;
        let plan = sqlx::query_as(
            "SELECT id, author, title, body, status, steps, created_at, updated_at
             FROM plans WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?;
        Ok(plan)
    }

    pub async fn list_plans(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        status: Option<&str>,
        limit: i64,
    ) -> Result<Vec<PlanSummary>> {
        let p = self.project(caller, slug, Role::Read).await?;
        let rows = sqlx::query_as(
            "SELECT id, author, title, status,
                    (SELECT count(*) FROM jsonb_array_elements(steps) s
                      WHERE s->>'status' IN ('done', 'skipped')) AS steps_done,
                    jsonb_array_length(steps)::bigint AS steps_total,
                    updated_at
             FROM plans WHERE project_id = $1 AND ($2::text IS NULL OR status = $2)
             ORDER BY updated_at DESC LIMIT $3",
        )
        .bind(p.id)
        .bind(status)
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Active plans with their steps, oldest first so the board keeps its
    /// order while agents work.
    pub async fn active_plans(&self, caller: &Caller, slug: &str) -> Result<Vec<Plan>> {
        let p = self.project(caller, Some(slug), Role::Read).await?;
        let rows = sqlx::query_as(
            "SELECT id, author, title, body, status, steps, created_at, updated_at
             FROM plans WHERE project_id = $1 AND status = 'active'
             ORDER BY created_at, id",
        )
        .bind(p.id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Changes a plan's header fields and applies step changes, all under a
    /// row lock so concurrent agents editing different steps do not lose
    /// each other's work.
    pub async fn update_plan(
        &self,
        caller: &Caller,
        id: Uuid,
        title: Option<String>,
        body: Option<String>,
        status: Option<String>,
        changes: Vec<StepChange>,
    ) -> Result<Plan> {
        if let Some(s) = &status {
            check_status(s, &PLAN_STATUSES, "plan")?;
        }
        self.plan_project(caller, id, Role::Write).await?;
        let mut tx = self.pool.begin().await?;
        let (cur_title, cur_body, Json(mut steps)): (String, String, Json<Vec<Step>>) =
            sqlx::query_as("SELECT title, body, steps FROM plans WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        for c in changes {
            if let Some(s) = &c.status {
                check_status(s, &STEP_STATUSES, "step")?;
            }
            match c.index {
                None => {
                    let text = c
                        .text
                        .ok_or_else(|| Error::BadRequest("a new step needs `text`".into()))?;
                    steps.push(Step {
                        text,
                        status: c.status.unwrap_or_else(todo),
                        owner: c.owner,
                        note: c.note,
                    });
                }
                Some(i) => {
                    let n = steps.len();
                    let step = steps.get_mut(i).ok_or_else(|| {
                        Error::BadRequest(format!(
                            "step {i} does not exist; the plan has {n} steps"
                        ))
                    })?;
                    if let Some(t) = c.text {
                        step.text = t;
                    }
                    if let Some(s) = c.status {
                        step.status = s;
                    }
                    if let Some(o) = c.owner {
                        step.owner = (!o.is_empty()).then_some(o);
                    }
                    if let Some(n) = c.note {
                        step.note = (!n.is_empty()).then_some(n);
                    }
                }
            }
        }
        let title = title.unwrap_or(cur_title);
        let body = body.unwrap_or(cur_body);
        sqlx::query(
            "UPDATE plans SET title = $2, body = $3, status = COALESCE($4, status),
                    steps = $5, updated_at = now()
             WHERE id = $1",
        )
        .bind(id)
        .bind(&title)
        .bind(&body)
        .bind(status)
        .bind(Json(&steps))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let embedding = self.try_embed(&plan_text(&title, &body, &steps)).await;
        sqlx::query("UPDATE plans SET embedding = $2 WHERE id = $1")
            .bind(id)
            .bind(embedding)
            .execute(&self.pool)
            .await?;
        self.plan(caller, id).await
    }

    pub async fn delete_plan(&self, caller: &Caller, id: Uuid) -> Result<()> {
        self.plan_project(caller, id, Role::Write).await?;
        sqlx::query("DELETE FROM plans WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

// ---------------------------------------------------------------- media

#[derive(Serialize, FromRow, Clone)]
pub struct MediaInfo {
    pub id: Uuid,
    pub project: String,
    pub author: String,
    pub filename: String,
    pub mime: String,
    pub size: i64,
    pub sha256: String,
    pub description: String,
    pub created_at: DateTime<Utc>,
}

impl Store {
    fn media_path(&self, id: Uuid) -> PathBuf {
        let s = id.simple().to_string();
        self.media_dir.join(&s[..2]).join(s)
    }

    pub async fn put_media(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        filename: &str,
        mime: Option<&str>,
        description: &str,
        bytes: &[u8],
    ) -> Result<MediaInfo> {
        if bytes.len() > self.max_media_bytes {
            return Err(Error::BadRequest(format!(
                "file is {} bytes; the limit is {}",
                bytes.len(),
                self.max_media_bytes
            )));
        }
        if filename.is_empty() || filename.contains(['/', '\\', '\0']) {
            return Err(Error::BadRequest(
                "filename must be a plain file name".into(),
            ));
        }
        let p = self.project(caller, slug, Role::Write).await?;
        let id = Uuid::new_v4();
        let mime = mime.map(str::to_string).unwrap_or_else(|| {
            mime_guess::from_path(filename)
                .first_or_octet_stream()
                .to_string()
        });
        let sha = hex::encode(Sha256::digest(bytes));

        let path = self.media_path(id);
        tokio::fs::create_dir_all(path.parent().expect("media path has a parent")).await?;
        let tmp = path.with_extension("part");
        tokio::fs::write(&tmp, bytes).await?;
        tokio::fs::rename(&tmp, &path).await?;

        let embedding = self
            .try_embed(&format!("{filename}\n\n{description}"))
            .await;
        let res = sqlx::query(
            "INSERT INTO media (id, project_id, author, filename, mime, size, sha256, description, embedding)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(id)
        .bind(p.id)
        .bind(caller.address())
        .bind(filename)
        .bind(&mime)
        .bind(bytes.len() as i64)
        .bind(&sha)
        .bind(description)
        .bind(embedding)
        .execute(&self.pool)
        .await;
        if let Err(e) = res {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(e.into());
        }
        self.media_info(caller, id).await
    }

    pub async fn media_info(&self, caller: &Caller, id: Uuid) -> Result<MediaInfo> {
        let info: MediaInfo = sqlx::query_as(
            "SELECT m.id, p.slug AS project, m.author, m.filename, m.mime, m.size, m.sha256,
                    m.description, m.created_at
             FROM media m JOIN projects p ON p.id = m.project_id WHERE m.id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("media {id} not found")))?;
        self.project(caller, Some(&info.project), Role::Read)
            .await?;
        Ok(info)
    }

    pub async fn read_media(&self, caller: &Caller, id: Uuid) -> Result<(MediaInfo, Vec<u8>)> {
        let info = self.media_info(caller, id).await?;
        let bytes = tokio::fs::read(self.media_path(id)).await?;
        Ok((info, bytes))
    }

    pub async fn list_media(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        limit: i64,
    ) -> Result<Vec<MediaInfo>> {
        let p = self.project(caller, slug, Role::Read).await?;
        let rows = sqlx::query_as(
            "SELECT m.id, p.slug AS project, m.author, m.filename, m.mime, m.size, m.sha256,
                    m.description, m.created_at
             FROM media m JOIN projects p ON p.id = m.project_id
             WHERE m.project_id = $1 ORDER BY m.created_at DESC LIMIT $2",
        )
        .bind(p.id)
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn delete_media(&self, caller: &Caller, id: Uuid) -> Result<()> {
        let info = self.media_info(caller, id).await?;
        self.project(caller, Some(&info.project), Role::Write)
            .await?;
        sqlx::query("DELETE FROM media WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        let _ = tokio::fs::remove_file(self.media_path(id)).await;
        Ok(())
    }
}

// ---------------------------------------------------------------- messages

#[derive(Serialize, FromRow)]
pub struct Message {
    pub id: Uuid,
    pub project: String,
    pub sender: String,
    pub recipient: String,
    pub subject: String,
    pub body: String,
    pub reply_to: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

/// Checks a recipient: `*`, `user`, or `user/agent`.
fn valid_recipient(to: &str) -> bool {
    if to == "*" {
        return true;
    }
    match to.split_once('/') {
        Some((u, a)) => valid_name(u) && valid_name(a),
        None => valid_name(to),
    }
}

impl Store {
    /// Refuses addresses that are malformed or outside the project.
    pub async fn check_recipient(&self, p: &Project, to: &str) -> Result<()> {
        if !valid_recipient(to) {
            return Err(Error::BadRequest(format!(
                "invalid recipient '{to}': use '*', a user name, or 'user/agent'"
            )));
        }
        if to == "*" {
            return Ok(());
        }
        let user = to.split('/').next().unwrap_or(to);
        let member: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM members m JOIN users u ON u.id = m.user_id
                            WHERE m.project_id = $1 AND u.name = $2)",
        )
        .bind(p.id)
        .bind(user)
        .fetch_one(&self.pool)
        .await?;
        if !member {
            return Err(Error::NotFound(format!(
                "user '{user}' is not a member of project '{}'",
                p.slug
            )));
        }
        Ok(())
    }

    pub async fn send(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        to: &str,
        subject: &str,
        body: &str,
        reply_to: Option<Uuid>,
    ) -> Result<Uuid> {
        let p = self.project(caller, slug, Role::Write).await?;
        self.check_recipient(&p, to).await?;
        if body.trim().is_empty() {
            return Err(Error::BadRequest("the message is empty".into()));
        }
        if let Some(parent) = reply_to {
            // Also refuses parents the sender cannot see.
            let thread = self.thread(caller, parent).await?;
            if thread.first().is_some_and(|m| m.project != p.slug) {
                return Err(Error::BadRequest(
                    "a reply must be in the same project as the message it answers".into(),
                ));
            }
        }
        let id = Uuid::new_v4();
        let embedding = self.try_embed(&memory_text(subject, body)).await;
        sqlx::query(
            "INSERT INTO messages (id, project_id, sender, recipient, subject, body, reply_to, embedding)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(id)
        .bind(p.id)
        .bind(caller.address())
        .bind(to)
        .bind(subject)
        .bind(body)
        .bind(reply_to)
        .bind(embedding)
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// Messages addressed to the caller: to its agent address, to its user
    /// name, or to everyone. What the agent itself sent is left out. With no
    /// project given, covers every project the caller belongs to.
    pub async fn inbox(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        unread_only: bool,
        mark_read: bool,
        limit: i64,
    ) -> Result<Vec<Message>> {
        let project_id = match slug.or(caller.default_project.as_deref()) {
            Some(s) => Some(self.project(caller, Some(s), Role::Read).await?.id),
            None => None,
        };
        let me = caller.address();
        let rows: Vec<Message> = sqlx::query_as(
            "SELECT m.id, p.slug AS project, m.sender, m.recipient, m.subject, m.body,
                    m.reply_to, m.created_at
             FROM messages m
             JOIN projects p ON p.id = m.project_id
             JOIN members mb ON mb.project_id = m.project_id AND mb.user_id = $1
             WHERE ($2::uuid IS NULL OR m.project_id = $2)
               AND (m.recipient = $3 OR m.recipient = $4 OR m.recipient = '*')
               AND m.sender <> $3
               AND (NOT $5 OR NOT EXISTS (
                     SELECT 1 FROM message_reads r WHERE r.message_id = m.id AND r.reader = $3))
             ORDER BY m.created_at ASC LIMIT $6",
        )
        .bind(caller.user_id)
        .bind(project_id)
        .bind(&me)
        .bind(&caller.user)
        .bind(unread_only)
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.pool)
        .await?;
        if mark_read && !rows.is_empty() {
            let ids: Vec<Uuid> = rows.iter().map(|m| m.id).collect();
            self.mark_read(caller, &ids).await?;
        }
        Ok(rows)
    }

    pub async fn mark_read(&self, caller: &Caller, ids: &[Uuid]) -> Result<()> {
        sqlx::query(
            "INSERT INTO message_reads (message_id, reader)
             SELECT id, $2 FROM unnest($1::uuid[]) AS id
             ON CONFLICT DO NOTHING",
        )
        .bind(ids)
        .bind(caller.address())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The message `id` and every reply below it, oldest first.
    ///
    /// Only messages the caller's user may see are returned, and a message
    /// they may not see is reported as missing.
    pub async fn thread(&self, caller: &Caller, id: Uuid) -> Result<Vec<Message>> {
        let slug: String = sqlx::query_scalar(
            "SELECT p.slug FROM messages m JOIN projects p ON p.id = m.project_id WHERE m.id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("message {id} not found")))?;
        self.project(caller, Some(&slug), Role::Read).await?;
        let rows = sqlx::query_as(
            "WITH RECURSIVE root AS (
                 SELECT id, reply_to FROM messages WHERE id = $1
                 UNION ALL
                 SELECT m.id, m.reply_to FROM messages m JOIN root r ON m.id = r.reply_to
             ), top AS (
                 SELECT id FROM root WHERE reply_to IS NULL
             ), tree AS (
                 SELECT m.* FROM messages m WHERE m.id = (SELECT id FROM top)
                 UNION ALL
                 SELECT m.* FROM messages m JOIN tree t ON m.reply_to = t.id
             )
             SELECT t.id, p.slug AS project, t.sender, t.recipient, t.subject, t.body,
                    t.reply_to, t.created_at
             FROM tree t JOIN projects p ON p.id = t.project_id
             WHERE (t.recipient IN ('*', $2) OR starts_with(t.recipient, $2 || '/')
                    OR starts_with(t.sender, $2 || '/'))
             ORDER BY t.created_at",
        )
        .bind(id)
        .bind(&caller.user)
        .fetch_all(&self.pool)
        .await?;
        if !rows.iter().any(|m: &Message| m.id == id) {
            return Err(Error::NotFound(format!("message {id} not found")));
        }
        Ok(rows)
    }
}

// ---------------------------------------------------------------- search

#[derive(Serialize, FromRow)]
pub struct Hit {
    /// memory, plan, media or message.
    pub kind: String,
    pub id: Uuid,
    pub project: String,
    pub title: String,
    pub snippet: String,
    pub author: String,
    pub at: DateTime<Utc>,
    pub score: f64,
}

/// How one table takes part in search. All of it is fixed SQL.
struct Source {
    kind: &'static str,
    table: &'static str,
    title: &'static str,
    text: &'static str,
    author: &'static str,
    at: &'static str,
    /// Extra condition on rows; `$5` is the caller's user name.
    visible: &'static str,
}

const SOURCES: [Source; 4] = [
    Source {
        kind: "memory",
        table: "memories",
        title: "title",
        text: "body",
        author: "author",
        at: "updated_at",
        visible: "$5::text IS NOT NULL",
    },
    Source {
        kind: "plan",
        table: "plans",
        title: "title",
        text: "body",
        author: "author",
        at: "updated_at",
        visible: "$5::text IS NOT NULL",
    },
    Source {
        kind: "media",
        table: "media",
        title: "filename",
        text: "description",
        author: "author",
        at: "created_at",
        visible: "$5::text IS NOT NULL",
    },
    Source {
        kind: "message",
        table: "messages",
        title: "subject",
        text: "body",
        author: "sender",
        at: "created_at",
        visible: "(recipient IN ('*', $5::text) OR starts_with(recipient, $5 || '/')
                   OR starts_with(sender, $5 || '/'))",
    },
];

impl Store {
    /// Hybrid search over memories, plans, media descriptions and the
    /// caller's messages in one project. Vector similarity, full-text rank
    /// and plain substring matches are merged with reciprocal rank fusion,
    /// so paraphrases, exact identifiers and half-typed words all match.
    pub async fn search(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        query: &str,
        kinds: &[String],
        limit: i64,
    ) -> Result<Vec<Hit>> {
        let p = self.project(caller, slug, Role::Read).await?;
        self.search_in(caller, &[p.id], query, kinds, limit).await
    }

    /// The same search over every project the caller can open.
    pub async fn search_all(
        &self,
        caller: &Caller,
        query: &str,
        kinds: &[String],
        limit: i64,
    ) -> Result<Vec<Hit>> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT p.id FROM projects p
             WHERE $2 OR EXISTS (SELECT 1 FROM members m
                                 WHERE m.project_id = p.id AND m.user_id = $1)",
        )
        .bind(caller.user_id)
        .bind(caller.is_admin)
        .fetch_all(&self.pool)
        .await?;
        self.search_in(caller, &ids, query, kinds, limit).await
    }

    async fn search_in(
        &self,
        caller: &Caller,
        projects: &[Uuid],
        query: &str,
        kinds: &[String],
        limit: i64,
    ) -> Result<Vec<Hit>> {
        let embedding = self.try_embed(query).await;
        let limit = limit.clamp(1, 100);
        let escaped = query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");

        let mut tx = self.pool.begin().await?;
        // Keep scanning the HNSW graph until enough rows pass the filters.
        sqlx::query("SET LOCAL hnsw.iterative_scan = relaxed_order")
            .execute(&mut *tx)
            .await?;

        let mut hits: Vec<Hit> = Vec::new();
        for s in &SOURCES {
            if !kinds.is_empty() && !kinds.iter().any(|k| k == s.kind) {
                continue;
            }
            let Source {
                kind,
                table,
                title,
                text,
                author,
                at,
                visible,
            } = s;
            let sql = format!(
                "WITH v AS (
                     SELECT id, row_number() OVER (ORDER BY d) AS r
                     FROM (SELECT id, embedding <=> $2 AS d FROM {table}
                           WHERE project_id = ANY($1) AND {visible}
                             AND $2::vector IS NOT NULL AND embedding IS NOT NULL
                           ORDER BY embedding <=> $2 LIMIT 50) s
                 ), t AS (
                     SELECT id, row_number() OVER (ORDER BY rank DESC) AS r
                     FROM (SELECT id, ts_rank_cd(fts, q) AS rank
                           FROM {table}, websearch_to_tsquery('english', $3) q
                           WHERE project_id = ANY($1) AND {visible} AND fts @@ q
                           ORDER BY rank DESC LIMIT 50) s
                 ), l AS (
                     SELECT id, row_number() OVER (ORDER BY in_title DESC, at DESC) AS r
                     FROM (SELECT id, {title} ILIKE $6 AS in_title, {at} AS at FROM {table}
                           WHERE project_id = ANY($1) AND {visible}
                             AND ({title} ILIKE $6 OR {text} ILIKE $6)
                           ORDER BY in_title DESC, at DESC LIMIT 50) s
                 ), fused AS (
                     SELECT id AS hit, sum(1.0 / (60 + r))::float8 AS score
                     FROM (SELECT * FROM v UNION ALL SELECT * FROM t UNION ALL SELECT * FROM l) u
                     GROUP BY id
                 )
                 SELECT '{kind}' AS kind, x.id, p.slug AS project, x.{title} AS title,
                        left(x.{text}, 300) AS snippet, x.{author} AS author, x.{at} AS at, f.score
                 FROM fused f JOIN {table} x ON x.id = f.hit JOIN projects p ON p.id = x.project_id
                 ORDER BY f.score DESC LIMIT $4"
            );
            let rows: Vec<Hit> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(projects)
                .bind(embedding.clone())
                .bind(query)
                .bind(limit)
                .bind(&caller.user)
                .bind(&pattern)
                .fetch_all(&mut *tx)
                .await?;
            hits.extend(rows);
        }
        tx.commit().await?;
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        hits.truncate(limit as usize);
        Ok(hits)
    }

    /// Embeds rows stored while the embedding server was unavailable.
    /// Returns how many rows were filled in.
    pub async fn backfill(&self) -> anyhow::Result<usize> {
        let mut done = 0;
        for (table, text) in [
            ("memories", "title || E'\\n\\n' || body"),
            ("plans", "title || E'\\n\\n' || body"),
            ("media", "filename || E'\\n\\n' || description"),
            ("messages", "subject || E'\\n\\n' || body"),
        ] {
            let rows: Vec<(Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT id, {text} FROM {table} WHERE embedding IS NULL LIMIT 100"
            )))
            .fetch_all(&self.pool)
            .await?;
            for (id, text) in rows {
                let v = self.embedder.embed(&text).await?;
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE {table} SET embedding = $2 WHERE id = $1"
                )))
                .bind(id)
                .bind(v)
                .execute(&self.pool)
                .await?;
                done += 1;
            }
        }
        Ok(done)
    }
}

// ---------------------------------------------------------------- shares

#[derive(Serialize, FromRow)]
pub struct ShareInfo {
    pub slug: String,
    pub media_id: Uuid,
    pub filename: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

impl ShareInfo {
    pub fn active(&self) -> bool {
        self.revoked_at.is_none() && self.expires_at.is_none_or(|t| t > Utc::now())
    }
}

/// A new share link. The token is only available here; the database keeps
/// its hash.
#[derive(Serialize)]
pub struct NewShare {
    pub slug: String,
    pub token: String,
    pub path: String,
    pub expires_at: Option<DateTime<Utc>>,
}

const BASE62: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

fn base62(len: usize) -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    (0..len)
        .map(|_| BASE62[rng.random_range(0..BASE62.len())] as char)
        .collect()
}

const SHARE_COLUMNS: &str =
    "s.slug, s.media_id, m.filename, s.created_by, s.created_at, s.expires_at, s.revoked_at
     FROM shares s JOIN media m ON m.id = s.media_id";

impl Store {
    /// Creates a public link to one file. `expires_in_hours` of `None` means
    /// the link works until revoked.
    pub async fn share_media(
        &self,
        caller: &Caller,
        media_id: Uuid,
        expires_in_hours: Option<i64>,
    ) -> Result<NewShare> {
        if let Some(h) = expires_in_hours
            && !(1..=24 * 366).contains(&h)
        {
            return Err(Error::BadRequest(
                "expires_in_hours must be between 1 and 8784".into(),
            ));
        }
        let info = self.media_info(caller, media_id).await?;
        self.project(caller, Some(&info.project), Role::Write)
            .await?;
        let slug = base62(10);
        let token = base62(32);
        let expires_at: Option<DateTime<Utc>> = sqlx::query_scalar(
            "INSERT INTO shares (id, slug, token_hash, media_id, created_by, expires_at)
             VALUES ($1, $2, $3, $4, $5, now() + make_interval(hours => $6))
             RETURNING expires_at",
        )
        .bind(Uuid::new_v4())
        .bind(&slug)
        .bind(crate::auth::hash_token(&token))
        .bind(media_id)
        .bind(caller.address())
        .bind(expires_in_hours.map(|h| h as i32))
        .fetch_one(&self.pool)
        .await?;
        Ok(NewShare {
            path: format!("/media/{slug}?token={token}"),
            slug,
            token,
            expires_at,
        })
    }

    /// Share links for one file, or for a whole project when `media_id` is
    /// `None`.
    pub async fn list_shares(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        media_id: Option<Uuid>,
    ) -> Result<Vec<ShareInfo>> {
        let project_id = match media_id {
            Some(id) => {
                let info = self.media_info(caller, id).await?;
                self.project(caller, Some(&info.project), Role::Read)
                    .await?
                    .id
            }
            None => self.project(caller, slug, Role::Read).await?.id,
        };
        let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {SHARE_COLUMNS}
             WHERE m.project_id = $1 AND ($2::uuid IS NULL OR s.media_id = $2)
             ORDER BY s.created_at DESC"
        )))
        .bind(project_id)
        .bind(media_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn revoke_share(&self, caller: &Caller, share_slug: &str) -> Result<Uuid> {
        let media_id: Uuid = sqlx::query_scalar("SELECT media_id FROM shares WHERE slug = $1")
            .bind(share_slug)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| Error::NotFound(format!("share '{share_slug}' not found")))?;
        let info = self.media_info(caller, media_id).await?;
        self.project(caller, Some(&info.project), Role::Write)
            .await?;
        sqlx::query("UPDATE shares SET revoked_at = now() WHERE slug = $1 AND revoked_at IS NULL")
            .bind(share_slug)
            .execute(&self.pool)
            .await?;
        Ok(media_id)
    }

    /// Opens a share link. Every failure looks the same to the requester.
    pub async fn open_share(&self, share_slug: &str, token: &str) -> Result<(MediaInfo, Vec<u8>)> {
        use subtle::ConstantTimeEq;
        let not_found = || Error::NotFound("this link does not exist or has expired".into());
        let row: Option<(Vec<u8>, Uuid)> = sqlx::query_as(
            "SELECT token_hash, media_id FROM shares
             WHERE slug = $1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())",
        )
        .bind(share_slug)
        .fetch_optional(&self.pool)
        .await?;
        let Some((hash, media_id)) = row else {
            return Err(not_found());
        };
        if !bool::from(hash.ct_eq(&crate::auth::hash_token(token))) {
            return Err(not_found());
        }
        let info: MediaInfo = sqlx::query_as(
            "SELECT m.id, p.slug AS project, m.author, m.filename, m.mime, m.size, m.sha256,
                    m.description, m.created_at
             FROM media m JOIN projects p ON p.id = m.project_id WHERE m.id = $1",
        )
        .bind(media_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(not_found)?;
        let bytes = tokio::fs::read(self.media_path(media_id)).await?;
        Ok((info, bytes))
    }

    /// Messages a person can see in a project: those addressed to them, to
    /// any of their agents, or to everyone, and those their agents sent.
    /// Does not change read state, which belongs to the agents.
    pub async fn user_messages(
        &self,
        caller: &Caller,
        slug: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Message>> {
        let p = self.project(caller, slug, Role::Read).await?;
        let rows = sqlx::query_as(
            "SELECT m.id, p.slug AS project, m.sender, m.recipient, m.subject, m.body,
                    m.reply_to, m.created_at
             FROM messages m JOIN projects p ON p.id = m.project_id
             WHERE m.project_id = $1
               AND (m.recipient IN ('*', $2) OR starts_with(m.recipient, $2 || '/')
                    OR starts_with(m.sender, $2 || '/'))
             ORDER BY m.created_at DESC LIMIT $3",
        )
        .bind(p.id)
        .bind(&caller.user)
        .bind(limit.clamp(1, 500))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Which agents have read each message.
    pub async fn readers(&self, messages: &[Message]) -> Result<HashMap<Uuid, Vec<String>>> {
        let ids: Vec<Uuid> = messages.iter().map(|m| m.id).collect();
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT message_id, reader FROM message_reads
             WHERE message_id = ANY($1) ORDER BY read_at",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await?;
        let mut out: HashMap<Uuid, Vec<String>> = HashMap::new();
        for (id, reader) in rows {
            out.entry(id).or_default().push(reader);
        }
        Ok(out)
    }
}
