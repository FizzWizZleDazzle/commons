use anyhow::{Context, bail};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

const SCHEMA: &str = include_str!("schema.sql");

/// Connects to Postgres and brings the schema up to date.
///
/// The embedding dimension is recorded the first time the schema is created.
/// Starting later with a different dimension is refused, because existing
/// vectors could not be compared with new ones.
pub async fn connect(url: &str, dim: usize) -> anyhow::Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(16)
        .connect(url)
        .await
        .context("connecting to Postgres")?;

    let sql = SCHEMA.replace("{dim}", &dim.to_string());
    let mut tx = pool.begin().await?;
    // Serialise schema setup when several replicas start at once.
    sqlx::query("SELECT pg_advisory_xact_lock(7262011)")
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut *tx)
        .await
        .context("applying schema")?;

    let stored: Option<String> =
        sqlx::query_scalar("SELECT value FROM meta WHERE key = 'embedding_dim'")
            .fetch_optional(&mut *tx)
            .await?;
    match stored {
        None => {
            sqlx::query("INSERT INTO meta (key, value) VALUES ('embedding_dim', $1)")
                .bind(dim.to_string())
                .execute(&mut *tx)
                .await?;
        }
        Some(s) if s == dim.to_string() => {}
        Some(s) => bail!(
            "database was created with embedding dimension {s}, but the server is configured for {dim}"
        ),
    }
    tx.commit().await?;
    Ok(pool)
}
