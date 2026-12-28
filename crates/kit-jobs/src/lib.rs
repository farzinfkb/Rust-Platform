//! Durable background jobs on Postgres.
//!
//! * [`enqueue`] works on any sqlx executor, so calling it with a transaction makes the job part of
//!   the caller's commit (transactional outbox). [`enqueue_many`] does the same for a list.
//! * [`Worker`] claims jobs with `FOR UPDATE SKIP LOCKED`, leases them, retries with exponential
//!   backoff + jitter and marks exhausted jobs `dead`.
//! * [`Scheduler`] replaces cron: each tick enqueues a job whose `dedupe_key` is derived from the
//!   scheduled time, so any number of server instances can run it without double execution.
//! * [`Job::priority`] orders the jobs that are due. Several workers in one process keep slow work apart.
//! * [`JobCtx::put_off`] has a job wait without spending an attempt; [`JobCtx::save_state`] keeps what the next
//!   attempt must know.
//! * [`Job::dedupe_while_active`] and [`Job::coalesce`] keep a key only while the job waits or runs; [`cancel_waiting`]
//!   takes it back.
//! * [`DueSweep`] looks for rows of the application that are due and has their jobs enqueued.
//! * [`requeue_dead`] and [`discard_dead`] settle a dead job, which otherwise holds its dedupe key.
//! * [`archive_done`] is the retention hook (data is never deleted, only moved).
//!
//! The SQL lives in `migrations/` ([`MIGRATION_SQL`], [`MIGRATION_2_SQL`], [`MIGRATION_3_SQL`],
//! [`MIGRATION_4_SQL`], [`MIGRATION_5_SQL`], in this order), creates schema `kit_jobs` and is idempotent. A runner of your own still applies
//! each file once: later ones drop indexes of earlier ones, which a repeat of all would build again.

mod ctx;
mod job;
mod retention;
mod scheduler;
mod sweep;
mod worker;

pub use ctx::JobCtx;
pub use job::{
    Job, JobRecord, JobStatus, cancel_waiting, discard_dead, enqueue, enqueue_many, get_job,
    hand_over, requeue_dead, requeue_dead_key, run_next,
};
pub use retention::archive_done;
pub use scheduler::{ScheduleError, Scheduler};
pub use sweep::{DueSweep, Swept};
pub use worker::{Backoff, JobError, Worker, queue_stats, reap_expired};

pub use tokio_util::sync::CancellationToken;

/// Migration for schema `kit_jobs` (idempotent).
pub const MIGRATION_SQL: &str = include_str!("../migrations/0001_init.sql");

/// Second migration (idempotent): the indexes behind [`queue_stats`] and the worker's claim. A host
/// that registers [`MIGRATION_SQL`] with its own runner registers this one after it.
///
/// It holds two statements, so it runs in a transaction, and each index build blocks writes to
/// `kit_jobs.jobs` (enqueueing and claiming, not reading) while it reads the table once. If the table
/// is too large for that, first create both indexes by hand with the same names and
/// `CREATE INDEX CONCURRENTLY`; the migration then finds them and does nothing.
pub const MIGRATION_2_SQL: &str = include_str!("../migrations/0002_indexes.sql");

/// Third migration (idempotent): has the job table vacuumed early enough to keep claims fast, and drops an
/// index that nothing reads any more. It locks the table for a moment, without reading it.
pub const MIGRATION_3_SQL: &str = include_str!("../migrations/0003_claim_upkeep.sql");

/// Fourth migration (idempotent): priorities, jobs that are put off and saved states. The worker and [`enqueue`] of this
/// version need it. A worker of an earlier version goes on working beside it, but without the order of priorities,
/// each of its claims reads all jobs that are due, and what it archives has no priority and no state there. If it calls its
/// own `migrate` at start, that builds the old indexes again, which can slow the claims of this version too; its next start
/// drops them.
///
/// It locks `kit_jobs.jobs`, also for reading, while it builds one index, which reads the table once. If the table is
/// too large for that, first run its `ALTER TABLE` statements by hand and create the index with the same name and
/// `CREATE INDEX CONCURRENTLY`. An index that such a build left invalid is built again.
pub const MIGRATION_4_SQL: &str = include_str!("../migrations/0004_priorities.sql");

/// Fifth migration (idempotent): the keys of [`Job::dedupe_while_active`] and [`Job::coalesce`]. The worker and [`enqueue`]
/// of this version need it. It locks `kit_jobs.jobs`, also for reading, while it builds one index, as the fourth does; what
/// is said there about a large table holds here too.
pub const MIGRATION_5_SQL: &str = include_str!("../migrations/0005_active_keys.sql");

/// Applies the migrations that are missing, in order; with none missing it locks nothing, so an app can
/// call it at every start.
pub async fn migrate(pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    // The catalog tells: these migrations have no record of their own.
    let (second, third, fourth, fifth): (bool, bool, bool, bool) = sqlx::query_as(
        "SELECT to_regclass('kit_jobs.jobs_dead_idx') IS NOT NULL,
                to_regclass('kit_jobs.jobs_claim_idx') IS NULL
                AND EXISTS (SELECT 1 FROM pg_class
                             WHERE oid = to_regclass('kit_jobs.jobs')
                               AND 'autovacuum_vacuum_threshold=1000' = ANY (reloptions)),
                to_regclass('kit_jobs.jobs_due_idx') IS NULL
                AND EXISTS (SELECT 1 FROM pg_index
                             WHERE indexrelid = to_regclass('kit_jobs.jobs_next_idx') AND indisvalid)
                AND EXISTS (SELECT 1 FROM pg_attribute
                             WHERE attrelid = to_regclass('kit_jobs.jobs_archive')
                               AND attname = 'put_offs'),
                EXISTS (SELECT 1 FROM pg_index
                         WHERE indexrelid = to_regclass('kit_jobs.jobs_active_key_uq') AND indisvalid)
                AND EXISTS (SELECT 1 FROM pg_attribute
                             WHERE attrelid = to_regclass('kit_jobs.jobs_archive')
                               AND attname = 'active_key')
                AND EXISTS (SELECT 1 FROM pg_attribute
                             WHERE attrelid = to_regclass('kit_jobs.jobs')
                               AND attname = 'rerun_max_attempts')",
    )
    .fetch_one(pool)
    .await?;
    if !second {
        sqlx::raw_sql(MIGRATION_SQL).execute(pool).await?;
        sqlx::raw_sql(MIGRATION_2_SQL).execute(pool).await?;
    }
    if !third {
        sqlx::raw_sql(MIGRATION_3_SQL).execute(pool).await?;
    }
    if !fourth {
        sqlx::raw_sql(MIGRATION_4_SQL).execute(pool).await?;
    }
    if !fifth {
        sqlx::raw_sql(MIGRATION_5_SQL).execute(pool).await?;
    }
    Ok(())
}
