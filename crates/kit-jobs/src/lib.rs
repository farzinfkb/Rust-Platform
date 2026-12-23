//! Durable background jobs on Postgres.
//!
//! * [`enqueue`] works on any sqlx executor, so calling it with a transaction makes the job part of
//!   the caller's commit (transactional outbox). [`enqueue_many`] does the same for a list.
//! * [`Worker`] claims jobs with `FOR UPDATE SKIP LOCKED`, leases them, retries with exponential
//!   backoff + jitter and marks exhausted jobs `dead`.
//! * [`Scheduler`] replaces cron: each tick enqueues a job whose `dedupe_key` is derived from the
//!   scheduled time, so any number of server instances can run it without double execution.
//! * [`requeue_dead`] and [`discard_dead`] settle a dead job, which otherwise holds its dedupe key.
//! * [`archive_done`] is the retention hook (data is never deleted, only moved).
//!
//! The SQL lives in `migrations/` ([`MIGRATION_SQL`], [`MIGRATION_2_SQL`], [`MIGRATION_3_SQL`], in
//! this order); it is idempotent and creates schema `kit_jobs`.

mod job;
mod retention;
mod scheduler;
mod worker;

pub use job::{
    Job, JobRecord, JobStatus, discard_dead, enqueue, enqueue_many, get_job, requeue_dead, run_next,
};
pub use retention::archive_done;
pub use scheduler::{ScheduleError, Scheduler};
pub use worker::{Backoff, JobCtx, JobError, Worker, queue_stats, reap_expired};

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

/// Applies all migrations in order. Convenience for tests and standalone use; a
/// host app will normally register the SQL with its own migration runner instead.
pub async fn migrate(pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(MIGRATION_SQL).execute(pool).await?;
    sqlx::raw_sql(MIGRATION_2_SQL).execute(pool).await?;
    sqlx::raw_sql(MIGRATION_3_SQL).execute(pool).await?;
    Ok(())
}
