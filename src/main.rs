mod account;
mod auth;
mod db;
mod embed;
mod error;
mod http;
mod mcp;
mod oauth;
mod store;
mod web;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand};
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::{create_token, valid_name};
use crate::embed::Embedder;
use crate::store::Store;

#[derive(Parser)]
#[command(
    version,
    about = "Shared memory, plans, files and messages for AI agents"
)]
struct Cli {
    #[arg(long, env = "DATABASE_URL")]
    database_url: String,

    /// Embedding vector size. Fixed when the database is first created.
    #[arg(long, env = "EMBED_DIM", default_value_t = 384)]
    embed_dim: usize,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server.
    Serve(ServeArgs),
    /// Manage users.
    #[command(subcommand)]
    User(UserCmd),
    /// Manage API tokens.
    #[command(subcommand)]
    Token(TokenCmd),
    /// Manage projects.
    #[command(subcommand)]
    Project(ProjectCmd),
}

#[derive(Args)]
struct ServeArgs {
    #[arg(long, env = "LISTEN", default_value = "0.0.0.0:8080")]
    listen: String,
    /// Base URL of an OpenAI-compatible embeddings API.
    #[arg(long, env = "EMBED_URL")]
    embed_url: String,
    #[arg(long, env = "EMBED_MODEL", default_value = "BAAI/bge-small-en-v1.5")]
    embed_model: String,
    #[arg(long, env = "EMBED_API_KEY")]
    embed_api_key: Option<String>,
    /// Longest text sent to the embedding model, in characters.
    #[arg(long, env = "EMBED_MAX_CHARS", default_value_t = 2000)]
    embed_max_chars: usize,
    #[arg(long, env = "MEDIA_DIR", default_value = "./media")]
    media_dir: PathBuf,
    #[arg(long, env = "MAX_MEDIA_BYTES", default_value_t = 100 * 1024 * 1024)]
    max_media_bytes: usize,
    /// Public base URL, such as https://commons.example.com. Used for share
    /// links and OAuth metadata. When unset, it is taken from each request.
    #[arg(long, env = "PUBLIC_URL")]
    public_url: Option<String>,
    /// Host names the MCP endpoint answers to, comma separated. Leave empty
    /// to accept any Host header (only behind a proxy that checks it).
    #[arg(
        long,
        env = "ALLOWED_HOSTS",
        value_delimiter = ',',
        default_value = "localhost,127.0.0.1"
    )]
    allowed_hosts: Vec<String>,
}

#[derive(Subcommand)]
enum UserCmd {
    /// Create a user.
    Add {
        name: String,
        /// Server admins can see and manage every project.
        #[arg(long)]
        admin: bool,
    },
    /// List users.
    List,
    /// Delete a user and their tokens.
    Remove { name: String },
    /// Set the password a user signs in to the dashboard with. Reads it from
    /// a prompt, or from standard input when that is not a terminal.
    Passwd { name: String },
}

#[derive(Subcommand)]
enum TokenCmd {
    /// Create a token for a user and print it.
    Create {
        user: String,
        #[arg(long, default_value = "")]
        label: String,
    },
    /// List a user's tokens.
    List { user: String },
    /// Revoke a token by id.
    Revoke { id: Uuid },
}

#[derive(Subcommand)]
enum ProjectCmd {
    /// Create a project.
    Add {
        slug: String,
        #[arg(long, default_value = "")]
        name: String,
        /// User who becomes the project admin.
        #[arg(long)]
        owner: Option<String>,
    },
    /// List projects.
    List,
    /// Set a user's role on a project: read, write, admin, or none.
    Grant {
        project: String,
        user: String,
        role: String,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,tower_http=warn,sqlx::postgres::notice=warn".into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();
    let cli = Cli::parse();
    let pool = db::connect(&cli.database_url, cli.embed_dim).await?;
    match cli.command {
        Command::Serve(args) => serve(pool, cli.embed_dim, args).await,
        Command::User(cmd) => user_cmd(&pool, cmd).await,
        Command::Token(cmd) => token_cmd(&pool, cmd).await,
        Command::Project(cmd) => project_cmd(&pool, cmd).await,
    }
}

async fn serve(pool: PgPool, dim: usize, args: ServeArgs) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(&args.media_dir)
        .await
        .with_context(|| format!("creating {}", args.media_dir.display()))?;
    let store = Store {
        pool,
        embedder: Embedder::new(
            &args.embed_url,
            args.embed_model,
            args.embed_api_key,
            dim,
            args.embed_max_chars,
        ),
        media_dir: args.media_dir,
        max_media_bytes: args.max_media_bytes,
    };

    let bg = store.clone();
    tokio::spawn(async move {
        loop {
            match bg.backfill().await {
                Ok(0) => {}
                Ok(n) => tracing::info!("embedded {n} rows that were missing vectors"),
                Err(e) => tracing::warn!("backfill: {e:#}"),
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });

    let hosts: Vec<String> = args
        .allowed_hosts
        .into_iter()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .collect();
    let public_url = args.public_url.filter(|u| !u.trim().is_empty());
    let app = http::router(store, hosts, public_url);
    let listener = tokio::net::TcpListener::bind(&args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    tracing::info!("listening on {}", args.listen);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

async fn user_id(pool: &PgPool, name: &str) -> anyhow::Result<Uuid> {
    sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
        .bind(name)
        .fetch_optional(pool)
        .await?
        .with_context(|| format!("user '{name}' not found"))
}

async fn user_cmd(pool: &PgPool, cmd: UserCmd) -> anyhow::Result<()> {
    match cmd {
        UserCmd::Add { name, admin } => {
            if !valid_name(&name) {
                bail!("invalid user name '{name}': use lowercase letters, digits, '-', '_' or '.'");
            }
            sqlx::query("INSERT INTO users (id, name, is_admin) VALUES ($1, $2, $3)")
                .bind(Uuid::new_v4())
                .bind(&name)
                .bind(admin)
                .execute(pool)
                .await?;
            println!("created user {name}");
        }
        UserCmd::List => {
            let rows: Vec<(String, bool)> =
                sqlx::query_as("SELECT name, is_admin FROM users ORDER BY name")
                    .fetch_all(pool)
                    .await?;
            for (name, admin) in rows {
                println!("{name}{}", if admin { " (admin)" } else { "" });
            }
        }
        UserCmd::Passwd { name } => {
            let id = user_id(pool, &name).await?;
            let password = read_password()?;
            account::set_password(pool, id, &password)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("password set for {name}; their dashboard sessions were signed out");
        }
        UserCmd::Remove { name } => {
            let n = sqlx::query("DELETE FROM users WHERE name = $1")
                .bind(&name)
                .execute(pool)
                .await?
                .rows_affected();
            if n == 0 {
                bail!("user '{name}' not found");
            }
            println!("removed user {name}");
        }
    }
    Ok(())
}

async fn token_cmd(pool: &PgPool, cmd: TokenCmd) -> anyhow::Result<()> {
    match cmd {
        TokenCmd::Create { user, label } => {
            let id = user_id(pool, &user).await?;
            let token = create_token(pool, id, &label).await?;
            println!("{token}");
        }
        TokenCmd::List { user } => {
            let id = user_id(pool, &user).await?;
            type Time = chrono::DateTime<chrono::Utc>;
            let rows: Vec<(Uuid, String, Time, Option<Time>, bool)> = sqlx::query_as(
                "SELECT id, label, created_at, last_used_at, revoked_at IS NOT NULL
                     FROM tokens WHERE user_id = $1 ORDER BY created_at",
            )
            .bind(id)
            .fetch_all(pool)
            .await?;
            for (id, label, created, used, revoked) in rows {
                let used = used.map_or("never".into(), |t| t.to_rfc3339());
                let state = if revoked { "revoked" } else { "active" };
                println!(
                    "{id}  {state}  created {}  last used {used}  {label}",
                    created.to_rfc3339()
                );
            }
        }
        TokenCmd::Revoke { id } => {
            let n = sqlx::query(
                "UPDATE tokens SET revoked_at = now() WHERE id = $1 AND revoked_at IS NULL",
            )
            .bind(id)
            .execute(pool)
            .await?
            .rows_affected();
            if n == 0 {
                bail!("no active token with id {id}");
            }
            println!("revoked {id}");
        }
    }
    Ok(())
}

async fn project_cmd(pool: &PgPool, cmd: ProjectCmd) -> anyhow::Result<()> {
    match cmd {
        ProjectCmd::Add { slug, name, owner } => {
            if !valid_name(&slug) {
                bail!(
                    "invalid project slug '{slug}': use lowercase letters, digits, '-', '_' or '.'"
                );
            }
            let id = Uuid::new_v4();
            let mut tx = pool.begin().await?;
            sqlx::query("INSERT INTO projects (id, slug, name) VALUES ($1, $2, $3)")
                .bind(id)
                .bind(&slug)
                .bind(if name.is_empty() { &slug } else { &name })
                .execute(&mut *tx)
                .await?;
            if let Some(owner) = owner {
                let uid = user_id(pool, &owner).await?;
                sqlx::query(
                    "INSERT INTO members (project_id, user_id, role) VALUES ($1, $2, 'admin')",
                )
                .bind(id)
                .bind(uid)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            println!("created project {slug}");
        }
        ProjectCmd::List => {
            let rows: Vec<(String, String, i64)> = sqlx::query_as(
                "SELECT p.slug, p.name, count(m.user_id) FROM projects p
                 LEFT JOIN members m ON m.project_id = p.id GROUP BY p.id ORDER BY p.slug",
            )
            .fetch_all(pool)
            .await?;
            for (slug, name, members) in rows {
                println!("{slug}  {name}  ({members} members)");
            }
        }
        ProjectCmd::Grant {
            project,
            user,
            role,
        } => {
            let pid: Uuid = sqlx::query_scalar("SELECT id FROM projects WHERE slug = $1")
                .bind(&project)
                .fetch_optional(pool)
                .await?
                .with_context(|| format!("project '{project}' not found"))?;
            let uid = user_id(pool, &user).await?;
            if role == "none" {
                sqlx::query("DELETE FROM members WHERE project_id = $1 AND user_id = $2")
                    .bind(pid)
                    .bind(uid)
                    .execute(pool)
                    .await?;
            } else {
                let role = auth::Role::parse(&role).map_err(|e| anyhow::anyhow!("{e}"))?;
                sqlx::query(
                    "INSERT INTO members (project_id, user_id, role) VALUES ($1, $2, $3)
                     ON CONFLICT (project_id, user_id) DO UPDATE SET role = EXCLUDED.role",
                )
                .bind(pid)
                .bind(uid)
                .bind(role.as_str())
                .execute(pool)
                .await?;
            }
            println!("{user} on {project}: {role}");
        }
    }
    Ok(())
}

fn read_password() -> anyhow::Result<String> {
    use std::io::{BufRead, IsTerminal};
    if std::io::stdin().is_terminal() {
        let first = rpassword::prompt_password("New password: ")?;
        let second = rpassword::prompt_password("Again: ")?;
        if first != second {
            bail!("the passwords do not match");
        }
        Ok(first)
    } else {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }
}
