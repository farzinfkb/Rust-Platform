//! The Postgres store. Every operation is one statement, so it is atomic without an explicit
//! transaction, and all times are those of the database's clock. TTLs are bound as `bigint`
//! milliseconds, which keeps millisecond precision exact.

use std::time::Duration;

use async_trait::async_trait;
use kit_db::sqlx::{self, PgPool};
use kit_db::{Db, Migration, ModuleMigrations};

use crate::{KeyValue, KvError, Result, limits};

/// Migrations of the store, in the `kit_kv` schema. Pass to `kit_db::migrate`.
pub const MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
    "kit_kv",
    &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../migrations/0001_init.sql"),
    }],
);

/// A [`KeyValue`] on the `kit_kv.entries` table, shared by every process using the database.
///
/// The table is `UNLOGGED`: see the [crate documentation](crate) on what is lost and when.
/// Each call takes a connection from the pool and commits on its own; it never joins a
/// caller's transaction. Set `kit_db::SessionTimeouts` on the pool to bound slow statements.
/// Anyone with access to the database can read the values, so seal secrets before storing
/// them. Not available on `wasm32`.
#[derive(Debug, Clone)]
pub struct PgKeyValue {
    db: Db,
}

impl PgKeyValue {
    /// A store on `db`, whose database must have [`MIGRATIONS`] applied.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    fn pool(&self) -> &PgPool {
        self.db.pool()
    }
}

fn backend(e: sqlx::Error) -> KvError {
    // 22003: numeric_value_out_of_range, only reachable through the counter arithmetic.
    let overflow = e
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|c| c == "22003");
    if overflow {
        KvError::Overflow
    } else {
        KvError::Backend(Box::new(e))
    }
}

#[async_trait]
impl KeyValue for PgKeyValue {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        limits::key(key)?;
        sqlx::query_scalar("SELECT value FROM kit_kv.entries WHERE key = $1 AND expires_at > now()")
            .bind(key)
            .fetch_optional(self.pool())
            .await
            .map_err(backend)
    }

    async fn set_for(&self, key: &str, value: &[u8], ttl: Duration) -> Result<()> {
        limits::key(key)?;
        limits::value(value)?;
        let ms = limits::ttl_millis(ttl)?;
        sqlx::query(
            "INSERT INTO kit_kv.entries (key, value, expires_at)
             VALUES ($1, $2, now() + $3::bigint * interval '1 millisecond')
             ON CONFLICT (key) DO UPDATE
             SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at",
        )
        .bind(key)
        .bind(value)
        .bind(ms)
        .execute(self.pool())
        .await
        .map_err(backend)?;
        Ok(())
    }

    async fn set_if_absent(&self, key: &str, value: &[u8], ttl: Duration) -> Result<bool> {
        limits::key(key)?;
        limits::value(value)?;
        let ms = limits::ttl_millis(ttl)?;
        // The upsert locks the conflicting row, so only one caller can take over an expired one.
        let done = sqlx::query(
            "INSERT INTO kit_kv.entries AS t (key, value, expires_at)
             VALUES ($1, $2, now() + $3::bigint * interval '1 millisecond')
             ON CONFLICT (key) DO UPDATE
             SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at
             WHERE t.expires_at <= now()",
        )
        .bind(key)
        .bind(value)
        .bind(ms)
        .execute(self.pool())
        .await
        .map_err(backend)?;
        Ok(done.rows_affected() == 1)
    }

    async fn delete(&self, key: &str) -> Result<bool> {
        limits::key(key)?;
        // An expired row is removed too, but does not count as an entry.
        let live: Option<bool> = sqlx::query_scalar(
            "DELETE FROM kit_kv.entries WHERE key = $1 RETURNING expires_at > now()",
        )
        .bind(key)
        .fetch_optional(self.pool())
        .await
        .map_err(backend)?;
        Ok(live == Some(true))
    }

    async fn delete_if(&self, key: &str, expected: &[u8]) -> Result<bool> {
        limits::key(key)?;
        limits::value(expected)?;
        let done = sqlx::query(
            "DELETE FROM kit_kv.entries WHERE key = $1 AND value = $2 AND expires_at > now()",
        )
        .bind(key)
        .bind(expected)
        .execute(self.pool())
        .await
        .map_err(backend)?;
        Ok(done.rows_affected() == 1)
    }

    async fn expire(&self, key: &str, ttl: Duration) -> Result<bool> {
        limits::key(key)?;
        let ms = limits::ttl_millis(ttl)?;
        let done = sqlx::query(
            "UPDATE kit_kv.entries SET expires_at = now() + $2::bigint * interval '1 millisecond'
             WHERE key = $1 AND expires_at > now()",
        )
        .bind(key)
        .bind(ms)
        .execute(self.pool())
        .await
        .map_err(backend)?;
        Ok(done.rows_affected() == 1)
    }

    async fn expire_if(&self, key: &str, expected: &[u8], ttl: Duration) -> Result<bool> {
        limits::key(key)?;
        limits::value(expected)?;
        let ms = limits::ttl_millis(ttl)?;
        // The time of the write, not of the statement's start: a renewal that was held up and
        // lands after a newer one must not shorten the lock.
        let done = sqlx::query(
            "UPDATE kit_kv.entries
             SET expires_at = clock_timestamp() + $3::bigint * interval '1 millisecond'
             WHERE key = $1 AND value = $2 AND expires_at > now()",
        )
        .bind(key)
        .bind(expected)
        .bind(ms)
        .execute(self.pool())
        .await
        .map_err(backend)?;
        Ok(done.rows_affected() == 1)
    }

    async fn ttl(&self, key: &str) -> Result<Option<Duration>> {
        limits::key(key)?;
        let ms: Option<i64> = sqlx::query_scalar(
            "SELECT ceil(extract(epoch FROM expires_at - now()) * 1000)::bigint
             FROM kit_kv.entries WHERE key = $1 AND expires_at > now()",
        )
        .bind(key)
        .fetch_optional(self.pool())
        .await
        .map_err(backend)?;
        Ok(ms.map(|ms| Duration::from_millis(u64::try_from(ms).unwrap_or(0))))
    }

    async fn incr(&self, key: &str, by: i64, ttl: Duration) -> Result<i64> {
        limits::key(key)?;
        let ms = limits::ttl_millis(ttl)?;
        // `encode(.., 'escape')` never fails on arbitrary bytes, and the WHERE clause lets the
        // cast run only on a value that looks like an integer: no row back means it does not.
        let total: Option<i64> = sqlx::query_scalar(
            "INSERT INTO kit_kv.entries AS t (key, value, expires_at)
             VALUES ($1, convert_to($2::bigint::text, 'UTF8'),
                     now() + $3::bigint * interval '1 millisecond')
             ON CONFLICT (key) DO UPDATE SET
               value = CASE WHEN t.expires_at <= now() THEN EXCLUDED.value
                       ELSE convert_to((encode(t.value, 'escape')::bigint + $2::bigint)::text, 'UTF8')
                       END,
               expires_at = CASE WHEN t.expires_at <= now() THEN EXCLUDED.expires_at
                            ELSE t.expires_at END
             WHERE CASE WHEN t.expires_at <= now() THEN true
                   ELSE encode(t.value, 'escape') ~ '^-?[0-9]{1,19}$' END
             RETURNING encode(t.value, 'escape')::bigint",
        )
        .bind(key)
        .bind(by)
        .bind(ms)
        .fetch_optional(self.pool())
        .await
        .map_err(backend)?;
        total.ok_or(KvError::NotAnInteger)
    }

    async fn sweep(&self, limit: u32) -> Result<u64> {
        // `= ANY(ARRAY(..))` evaluates the limited subquery once. SKIP LOCKED lets several
        // sweepers run together and leaves a row that is being rewritten alone.
        let done = sqlx::query(
            "DELETE FROM kit_kv.entries WHERE key = ANY(ARRAY(
               SELECT key FROM kit_kv.entries WHERE expires_at <= now()
               ORDER BY expires_at LIMIT $1 FOR UPDATE SKIP LOCKED))",
        )
        .bind(i64::from(limit))
        .execute(self.pool())
        .await
        .map_err(backend)?;
        Ok(done.rows_affected())
    }
}
