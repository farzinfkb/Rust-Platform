use std::time::Duration;

use sqlx::PgPool;

/// Retention hook: moves `done` jobs not updated for `older_than` into `kit_jobs.jobs_archive`
/// (nothing is deleted; data is kept forever). Returns the number of moved rows. Call it from a
/// scheduled job. Moving a job releases its `dedupe_key`.
pub async fn archive_done(pool: &PgPool, older_than: Duration) -> Result<u64, sqlx::Error> {
    let res = sqlx::query(
        "WITH moved AS (
             DELETE FROM kit_jobs.jobs
             WHERE status = 'done' AND updated_at < now() - $1::float8 * interval '1 second'
             RETURNING id, queue, kind, payload, run_at, attempts, max_attempts, last_error,
                       status, locked_until, dedupe_key, created_at, updated_at
         )
         INSERT INTO kit_jobs.jobs_archive
             (id, queue, kind, payload, run_at, attempts, max_attempts, last_error,
              status, locked_until, dedupe_key, created_at, updated_at)
         SELECT id, queue, kind, payload, run_at, attempts, max_attempts, last_error,
                status, locked_until, dedupe_key, created_at, updated_at
         FROM moved",
    )
    .bind(older_than.as_secs_f64())
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}
