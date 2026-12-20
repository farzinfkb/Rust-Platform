//! Durable background jobs on Postgres.
//!
//! * [`enqueue`] works on any sqlx executor, so calling it with a transaction makes the job part of
//!   the caller's commit (transactional outbox).
//! * [`Worker`] claims jobs with `FOR UPDATE SKIP LOCKED`, leases them, retries with exponential
//!   backoff + jitter and marks exhausted jobs `dead`.
//! * [`Scheduler`] replaces cron: each tick enqueues a job whose `dedupe_key` is derived from the
//!   scheduled time, so any number of server instances can run it without double execution.
//! * [`archive_done`] is the retention hook (data is never deleted, only moved).
//!
//! The SQL lives in `migrations/0001_init.sql` ([`MIGRATION_SQL`]); it is idempotent and creates
//! schema `kit_jobs`.

mod job;
mod retention;
mod scheduler;
mod worker;

pub use job::{Job, JobRecord, JobStatus, enqueue, get_job};
pub use retention::archive_done;
pub use scheduler::{ScheduleError, Scheduler};
pub use worker::{Backoff, JobCtx, JobError, Worker, queue_stats, reap_expired};

pub use tokio_util::sync::CancellationToken;

/// Migration for schema `kit_jobs` (idempotent).
pub const MIGRATION_SQL: &str = include_str!("../migrations/0001_init.sql");

/// Applies [`MIGRATION_SQL`]. Convenience for tests and standalone use; a host app will normally
/// register the SQL with its own migration runner instead.
pub async fn migrate(pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(MIGRATION_SQL).execute(pool).await?;
    Ok(())
}
