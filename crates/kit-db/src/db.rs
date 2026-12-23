use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, Executor, PgConnection, PgPool};

use crate::{Error, Result};

/// Dev-only default; the local `scripts/dev-db` creates this role and database.
pub const DEFAULT_DATABASE_URL: &str = "postgres://app:app_dev@127.0.0.1:5432/app_dev";

/// Thin wrapper around a Postgres connection pool.
///
/// ```no_run
/// use kit_db::{Db, SessionTimeouts, database_url};
///
/// # async fn run() -> kit_db::Result<()> {
/// let db = Db::connect_with(&database_url(false)?, 10, SessionTimeouts::RECOMMENDED).await?;
/// kit_db::sqlx::query("SELECT 1").execute(db.pool()).await?;
/// db.close().await;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Db {
    pool: PgPool,
}

/// Server-side limits set on every pooled connection, so a stuck statement or transaction cannot
/// hold row locks forever. `None` leaves the server default (normally off); `Some(ZERO)` turns the
/// limit off explicitly.
///
/// The server enforces them, so they do not help when the server or the way to it dies without a word
/// during a query: that query waits until the operating system gives up. Work that needs a bound then
/// too goes into a `tokio::time::timeout`.
///
/// Work that needs more time (migrations, long jobs) raises its own limits inside its transaction
/// with [`SessionTimeouts::set_local`]; [`crate::migrate`] does so by itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionTimeouts {
    /// `statement_timeout`: longest single statement.
    pub statement: Option<Duration>,
    /// `lock_timeout`: longest wait for one lock.
    pub lock: Option<Duration>,
    /// `idle_in_transaction_session_timeout`: longest idle time inside an open transaction.
    pub idle_in_transaction: Option<Duration>,
}

impl SessionTimeouts {
    /// No limits: what [`Db::connect`] uses.
    pub const NONE: Self = Self {
        statement: None,
        lock: None,
        idle_in_transaction: None,
    };

    /// Statement 30 s, lock 10 s, idle in transaction 60 s: a start for request-serving pools.
    pub const RECOMMENDED: Self = Self {
        statement: Some(Duration::from_secs(30)),
        lock: Some(Duration::from_secs(10)),
        idle_in_transaction: Some(Duration::from_secs(60)),
    };

    fn settings(&self) -> impl Iterator<Item = (&'static str, u128)> {
        [
            ("statement_timeout", self.statement),
            ("lock_timeout", self.lock),
            (
                "idle_in_transaction_session_timeout",
                self.idle_in_transaction,
            ),
        ]
        .into_iter()
        .filter_map(|(name, d)| d.map(|d| (name, millis(d))))
    }

    fn sql(&self, local: bool) -> String {
        let scope = if local { "SET LOCAL" } else { "SET" };
        // Names are constants and values integers (milliseconds): safe to format.
        self.settings()
            .map(|(name, ms)| format!("{scope} {name} = {ms};"))
            .collect()
    }

    /// Applies the limits for the rest of the current transaction only (`SET LOCAL`); outside a
    /// transaction Postgres ignores it with a warning. Typical use: a long job or report
    /// raising `statement` on a pool that has [`SessionTimeouts::RECOMMENDED`].
    pub async fn set_local(&self, conn: &mut PgConnection) -> Result<()> {
        let sql = self.sql(true);
        if !sql.is_empty() {
            conn.execute(sqlx::AssertSqlSafe(sql)).await?;
        }
        Ok(())
    }
}

/// Whole milliseconds, rounded up: Postgres reads 0 as "no limit", so only zero may become 0.
pub(crate) fn millis(d: Duration) -> u128 {
    d.as_nanos().div_ceil(1_000_000)
}

/// A connection used within this time is taken from the pool without asking the server first.
const FRESH: Duration = Duration::from_secs(1);

/// Pool options that check a connection only when it has been idle for a while. By default sqlx sends
/// a ping before every use, which doubles the round trips of a single statement.
pub(crate) fn pool_options(max_conns: u32) -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(max_conns)
        .test_before_acquire(false)
        .before_acquire(|conn, meta| {
            Box::pin(async move {
                if meta.idle_for > FRESH {
                    // An error makes the pool drop the connection and take another.
                    conn.ping().await?;
                }
                Ok(true)
            })
        })
}

impl Db {
    /// Connects a pool of at most `max_conns` connections (0 counts as 1), without session limits.
    ///
    /// Getting a connection, here and later from the pool, takes at most 10 s; then it fails with
    /// `sqlx::Error::PoolTimedOut`. So a request that finds every connection busy waits that long.
    ///
    /// A connection that was idle for over a second is checked before use. One that broke within its last second
    /// (a restart of the server under load) fails the statement it is taken for.
    ///
    /// TLS follows `sslmode` in `url`. The default, `prefer`, encrypts when the server offers it but
    /// does not check whose server it is, and falls back to plain text: for a database on another
    /// machine use `verify-full`, with `sslrootcert` when its certificate comes from a CA of your own.
    pub async fn connect(url: &str, max_conns: u32) -> Result<Self> {
        Self::connect_with(url, max_conns, SessionTimeouts::NONE).await
    }

    /// [`Db::connect`] with `timeouts` set on every connection right after connecting.
    pub async fn connect_with(
        url: &str,
        max_conns: u32,
        timeouts: SessionTimeouts,
    ) -> Result<Self> {
        let options = url.parse::<PgConnectOptions>()?;
        Self::connect_options_with(options, max_conns, timeouts).await
    }

    /// [`Db::connect_with`] from parsed connect options.
    pub async fn connect_options_with(
        options: PgConnectOptions,
        max_conns: u32,
        timeouts: SessionTimeouts,
    ) -> Result<Self> {
        let sql = timeouts.sql(false);
        let mut opts = pool_options(max_conns.max(1)).acquire_timeout(Duration::from_secs(10));
        if !sql.is_empty() {
            opts = opts.after_connect(move |conn, _| {
                let sql = sql.clone();
                Box::pin(async move {
                    conn.execute(sqlx::AssertSqlSafe(sql)).await?;
                    Ok(())
                })
            });
        }
        let pool = opts.connect_with(options).await?;
        Ok(Self { pool })
    }

    /// Connects using the `DATABASE_URL` environment variable.
    /// Falls back to [`DEFAULT_DATABASE_URL`] only when it is unset or empty and `allow_default` is
    /// true (tests / local dev); production callers pass `false`.
    pub async fn from_env(max_conns: u32, allow_default: bool) -> Result<Self> {
        Self::connect(&database_url(allow_default)?, max_conns).await
    }

    /// Wraps an existing pool.
    #[must_use]
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The underlying sqlx pool.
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
