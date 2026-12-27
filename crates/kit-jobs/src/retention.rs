use std::time::Duration;

use sqlx::PgPool;

/// Moves the jobs that match the condition to the archive, with all that is known of them.
macro_rules! archive_where {
    ($condition:literal) => {
        concat!(
            "WITH moved AS (
                 DELETE FROM kit_jobs.jobs WHERE ",
            $condition,
            "    RETURNING id, queue, kind, payload, run_at, attempts, max_attempts, last_error, status,
                           locked_until, dedupe_key, created_at, updated_at, priority, state, put_offs, active_key
             )
             INSERT INTO kit_jobs.jobs_archive
                 (id, queue, kind, payload, run_at, attempts, max_attempts, last_error, status,
                  locked_until, dedupe_key, created_at, updated_at, priority, state, put_offs, active_key)
             SELECT id, queue, kind, payload, run_at, attempts, max_attempts, last_error, status,
                    locked_until, dedupe_key, created_at, updated_at, priority, state, put_offs, active_key
             FROM moved"
        )
    };
}
pub(crate) use archive_where;

/// Rows moved per statement: short locks and a bounded amount of WAL each.
const BATCH: i64 = 1_000;

/// Retention hook: moves `done` jobs not updated for `older_than` into `kit_jobs.jobs_archive`
/// (nothing is deleted; data is kept forever). Returns the number of moved rows. Call it from a
/// scheduled job. Moving a job releases its `dedupe_key`. Works in batches of 1,000, each its own
/// transaction: after an error the batches already moved stay moved and the next run continues.
pub async fn archive_done(pool: &PgPool, older_than: Duration) -> Result<u64, sqlx::Error> {
    let mut total = 0;
    loop {
        let moved = archive_batch(pool, older_than).await?;
        total += moved;
        if moved < BATCH.unsigned_abs() {
            return Ok(total);
        }
    }
}

async fn archive_batch(pool: &PgPool, older_than: Duration) -> Result<u64, sqlx::Error> {
    // An array instead of a join, as in the worker's claim: a plan made without knowing the limit
    // could read the whole table for every batch.
    let res = sqlx::query(archive_where!(
        "id = ANY (ARRAY(
                 SELECT id FROM kit_jobs.jobs
                 WHERE status = 'done' AND updated_at < now() - $1::float8 * interval '1 second'
                 ORDER BY updated_at LIMIT $2 FOR UPDATE SKIP LOCKED
             ))"
    ))
    .bind(older_than.as_secs_f64())
    .bind(BATCH)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}
