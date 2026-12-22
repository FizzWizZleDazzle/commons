//! Agent names and presence.
//!
//! A client that sends only a name is that agent, however many copies run.
//! A client that also sends an instance id asks for a name of its own: it
//! gets the one it asked for, or the lowest free number after it. A name is
//! free once its holder says goodbye or has been silent for a while.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::auth::{Caller, Role};
use crate::error::Result;
use crate::store::Store;

/// The agent name the dashboard writes under. It is a person, so it is left
/// out of agent lists.
pub const DASHBOARD: &str = "dashboard";

/// Silence after which a name can go to another session, in minutes.
const HOLD_MINUTES: i32 = 30;
/// Activity within this many minutes counts as online.
const ONLINE_MINUTES: i32 = 5;

/// Notes that an agent is active and returns the name it goes by.
pub async fn check_in(
    pool: &PgPool,
    user_id: Uuid,
    asked: &str,
    instance: Option<&str>,
) -> Result<String> {
    let Some(instance) = instance else {
        sqlx::query(
            "INSERT INTO agents (user_id, name, base) VALUES ($1, $2, $2)
             ON CONFLICT (user_id, name) DO UPDATE SET last_seen = now(), released = false",
        )
        .bind(user_id)
        .bind(asked)
        .execute(pool)
        .await?;
        return Ok(asked.to_string());
    };
    let held: Option<String> = sqlx::query_scalar(
        "UPDATE agents SET last_seen = now(), released = false
         WHERE user_id = $1 AND instance = $2 AND base = $3 RETURNING name",
    )
    .bind(user_id)
    .bind(instance)
    .bind(asked)
    .fetch_optional(pool)
    .await?;
    match held {
        Some(name) => Ok(name),
        None => claim(pool, user_id, asked, Some(instance)).await,
    }
}

/// Takes `asked`, or the lowest free number after it.
pub async fn claim(
    pool: &PgPool,
    user_id: Uuid,
    asked: &str,
    instance: Option<&str>,
) -> Result<String> {
    let mut tx = pool.begin().await?;
    // One claim at a time per user, so two sessions cannot take one name.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    // Another request of the same session may have claimed while we waited.
    let held: Option<String> = sqlx::query_scalar(
        "SELECT name FROM agents WHERE user_id = $1 AND instance = $2 AND base = $3",
    )
    .bind(user_id)
    .bind(instance)
    .bind(asked)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(name) = held {
        return Ok(name);
    }
    let taken: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM agents
         WHERE user_id = $1 AND NOT released
           AND last_seen > now() - make_interval(mins => $2)
         UNION
         SELECT agent FROM tokens
         WHERE user_id = $1 AND agent IS NOT NULL AND revoked_at IS NULL",
    )
    .bind(user_id)
    .bind(HOLD_MINUTES)
    .fetch_all(&mut *tx)
    .await?;
    let name = first_free(asked, &taken.into_iter().collect());
    sqlx::query(
        "INSERT INTO agents (user_id, name, base, instance) VALUES ($1, $2, $3, $4)
         ON CONFLICT (user_id, name) DO UPDATE
         SET base = $3, instance = $4, last_seen = now(), released = false",
    )
    .bind(user_id)
    .bind(&name)
    .bind(asked)
    .bind(instance)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(name)
}

fn first_free(asked: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(asked) {
        return asked.to_string();
    }
    // Names are ASCII and at most 64 characters; leave room for the number.
    let stem = &asked[..asked.len().min(58)];
    (2..)
        .map(|n| format!("{stem}-{n}"))
        .find(|name| !taken.contains(name))
        .expect("the numbers do not run out")
}

/// The session is over: the agent goes offline and its name is free.
pub async fn sign_off(pool: &PgPool, caller: &Caller) -> Result<()> {
    sqlx::query(
        "UPDATE agents SET released = true, instance = NULL WHERE user_id = $1 AND name = $2",
    )
    .bind(caller.user_id)
    .bind(&caller.agent)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Serialize, FromRow)]
pub struct AgentInfo {
    pub address: String,
    pub online: bool,
    pub last_seen: DateTime<Utc>,
}

impl Store {
    /// Agents that have opened or written to the project, and any other
    /// agent of its members that is online now. Online ones come first.
    pub async fn agents(&self, caller: &Caller, slug: Option<&str>) -> Result<Vec<AgentInfo>> {
        let p = self.project(caller, slug, Role::Read).await?;
        let rows = sqlx::query_as(
            "WITH live AS (
                 SELECT u.name || '/' || a.name AS address, a.last_seen, a.user_id,
                        NOT a.released AND a.last_seen > now() - make_interval(mins => $2) AS online
                 FROM agents a JOIN users u ON u.id = a.user_id
             ), involved AS (
                 SELECT author AS address, max(updated_at) AS at FROM memories WHERE project_id = $1 GROUP BY 1
                 UNION ALL SELECT author, max(updated_at) FROM plans WHERE project_id = $1 GROUP BY 1
                 UNION ALL SELECT author, max(created_at) FROM media WHERE project_id = $1 GROUP BY 1
                 UNION ALL SELECT sender, max(created_at) FROM messages WHERE project_id = $1 GROUP BY 1
                 UNION ALL SELECT address, last_seen FROM agent_projects WHERE project_id = $1
                 UNION ALL SELECT l.address, l.last_seen FROM live l
                           JOIN members m ON m.user_id = l.user_id AND m.project_id = $1
                           WHERE l.online
             )
             SELECT i.address, COALESCE(bool_or(l.online), false) AS online,
                    GREATEST(max(i.at), max(l.last_seen)) AS last_seen
             FROM involved i LEFT JOIN live l ON l.address = i.address
             WHERE split_part(i.address, '/', 2) <> $3
             GROUP BY i.address
             ORDER BY online DESC, last_seen DESC",
        )
        .bind(p.id)
        .bind(ONLINE_MINUTES)
        .bind(DASHBOARD)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::first_free;

    #[test]
    fn numbers_fill_the_lowest_gap() {
        let taken = |names: &[&str]| names.iter().map(|s| s.to_string()).collect();
        assert_eq!(first_free("a", &taken(&[])), "a");
        assert_eq!(first_free("a", &taken(&["a", "a-3"])), "a-2");
        assert_eq!(first_free("a", &taken(&["a-2"])), "a");
        let long = "x".repeat(64);
        assert!(first_free(&long, &taken(&[&long])).len() <= 64);
    }
}
