//! Fixed-window rate limits on a table the calling module owns.
//!
//! The table, in the module's own schema and migrations:
//!
//! ```sql
//! CREATE TABLE rate_limits (
//!     key          text PRIMARY KEY,
//!     window_start timestamptz NOT NULL,
//!     count        integer NOT NULL
//! );
//! ```
//!
//! A window opens at the first hit on a key and lasts `window`; later hits never extend it.
//! Time is the database's clock, and every duration is whole seconds.

use std::time::Duration;

use sqlx::{PgConnection, PgPool};

/// Rows deleted per statement: short locks and a bounded amount of WAL each.
const PRUNE_BATCH: i64 = 1_000;

/// The answer to one hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    /// `count <= limit`.
    pub allowed: bool,
    /// Hits in the current window, this one included.
    pub count: u32,
    /// Until the window ends, whole seconds rounded up, at least one second: what a
    /// `Retry-After` header says when the hit was refused.
    pub retry_after: Duration,
}

/// Counts one hit on `key` in `table` (`schema.table`, the shape in the module docs) and says
/// whether it is within `limit` per `window`. The statement commits with the connection's
/// transaction: pass a pool connection, not the request's transaction, when a hit must count
/// even if the request is rolled back.
pub async fn hit(
    conn: &mut PgConnection,
    table: &'static str,
    key: &str,
    window: Duration,
    limit: u32,
) -> Result<Decision, sqlx::Error> {
    check_table(table)?;
    let secs = window_secs(window)?;
    // `table` passed check_table: lower-case identifiers only.
    let (count, left): (i32, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table} AS t (key, window_start, count) VALUES ($1, now(), 1)
         ON CONFLICT (key) DO UPDATE SET
           window_start = CASE WHEN t.window_start <= now() - $2 * interval '1 second'
                               THEN now() ELSE t.window_start END,
           count = CASE WHEN t.window_start <= now() - $2 * interval '1 second'
                        THEN 1 ELSE least(t.count, 2147483646) + 1 END
         RETURNING count,
           greatest(1, ceil(extract(epoch FROM t.window_start + $2 * interval '1 second' - now())))::bigint"
    )))
    .bind(key)
    .bind(secs)
    .fetch_one(conn)
    .await?;
    let count = u32::try_from(count).unwrap_or(0);
    Ok(Decision {
        allowed: count <= limit,
        count,
        retry_after: Duration::from_secs(u64::try_from(left).unwrap_or(1)),
    })
}

/// Deletes counters whose window started more than `older_than` ago (pass at least the longest
/// window the module uses). Returns how many. For a daily housekeeping job.
///
/// Works in batches of 1,000, each its own transaction: after an error the batches already deleted
/// stay deleted. A counter that is being hit at that moment is left for the next run. An index on
/// `window_start` spares each batch a scan of the table.
pub async fn prune(
    pool: &PgPool,
    table: &'static str,
    older_than: Duration,
) -> Result<u64, sqlx::Error> {
    check_table(table)?;
    let secs = window_secs(older_than)?;
    // `table` passed check_table: lower-case identifiers only. An array, because a join could run the
    // subquery more than once and pass the limit.
    let sql = format!(
        "DELETE FROM {table} WHERE key = ANY (ARRAY(
             SELECT key FROM {table} WHERE window_start < now() - $1 * interval '1 second'
              LIMIT $2 FOR UPDATE SKIP LOCKED))"
    );
    let mut total = 0;
    loop {
        let deleted = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind(secs)
            .bind(PRUNE_BATCH)
            .execute(pool)
            .await?
            .rows_affected();
        total += deleted;
        if deleted < PRUNE_BATCH.unsigned_abs() {
            return Ok(total);
        }
    }
}

/// `schema.table`, lower-case identifiers only: the name is put into SQL text.
fn check_table(table: &str) -> Result<(), sqlx::Error> {
    let ident = |s: &str| {
        s.len() <= 63
            && s.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    match table.split_once('.') {
        Some((schema, name)) if ident(schema) && ident(name) => Ok(()),
        _ => Err(sqlx::Error::Protocol(format!(
            "rate limit table must be `schema.table` in lower case, got {table:?}"
        ))),
    }
}

fn window_secs(d: Duration) -> Result<i64, sqlx::Error> {
    match i64::try_from(d.as_secs()) {
        Ok(s) if s >= 1 && d.subsec_nanos() == 0 => Ok(s),
        _ => Err(sqlx::Error::Protocol(
            "rate limit durations must be whole seconds, at least one".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_names_are_checked() {
        for ok in ["orders.rate_limits", "kyc.rate_limits", "_a.b1"] {
            assert!(check_table(ok).is_ok(), "{ok}");
        }
        for bad in [
            "rate_limits",
            "Orders.x",
            "a.b; drop",
            "a.b.c",
            "a.\"b\"",
            ".x",
            "a.",
        ] {
            assert!(check_table(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn durations_are_whole_seconds() {
        assert_eq!(window_secs(Duration::from_secs(60)).ok(), Some(60));
        assert!(window_secs(Duration::from_millis(1500)).is_err());
        assert!(window_secs(Duration::ZERO).is_err());
    }
}
