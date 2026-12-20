use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

use crate::{Error, Result};

/// Dev-only default; the local `scripts/dev-db` creates this role and database.
pub const DEFAULT_DATABASE_URL: &str = "postgres://app:app_dev@127.0.0.1:5432/app_dev";

/// Thin wrapper around a Postgres connection pool.
#[derive(Debug, Clone)]
pub struct Db {
    pool: PgPool,
}

impl Db {
    /// Connects a pool of at most `max_conns` connections.
    pub async fn connect(url: &str, max_conns: u32) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(max_conns.max(1))
            .acquire_timeout(Duration::from_secs(10))
            .connect(url)
            .await?;
        Ok(Self { pool })
    }

    /// Connects using the `DATABASE_URL` environment variable.
    /// Falls back to [`DEFAULT_DATABASE_URL`] only when it is unset and `allow_default` is true
    /// (tests / local dev); production callers pass `false`.
    pub async fn from_env(max_conns: u32, allow_default: bool) -> Result<Self> {
        Self::connect(&database_url(allow_default)?, max_conns).await
    }

    /// Wraps an existing pool.
    #[must_use]
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Closes all connections gracefully.
    pub async fn close(&self) {
        self.pool.close().await;
    }
}

/// Reads `DATABASE_URL`; see [`Db::from_env`] for the fallback rule.
pub fn database_url(allow_default: bool) -> Result<String> {
    match std::env::var("DATABASE_URL") {
        Ok(v) if !v.is_empty() => Ok(v),
        Ok(_) | Err(std::env::VarError::NotPresent) if allow_default => {
            Ok(DEFAULT_DATABASE_URL.to_owned())
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => Err(Error::Sqlx(
            sqlx::Error::Configuration("DATABASE_URL is not set".into()),
        )),
        Err(std::env::VarError::NotUnicode(_)) => Err(Error::BadEnv),
    }
}
