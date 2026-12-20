use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{FromRow, PgExecutor};
use uuid::Uuid;

/// Default attempts before a job becomes `dead`.
pub const DEFAULT_MAX_ATTEMPTS: i32 = 5;
/// Default queue name.
pub const DEFAULT_QUEUE: &str = "default";

/// A job to enqueue. Build with [`Job::new`] and the chainable setters.
#[derive(Debug, Clone)]
pub struct Job {
    pub(crate) queue: String,
    pub(crate) kind: String,
    pub(crate) payload: Value,
    pub(crate) run_at: Option<DateTime<Utc>>,
    pub(crate) delay: Option<Duration>,
    pub(crate) max_attempts: i32,
    pub(crate) dedupe_key: Option<String>,
}

impl Job {
    pub fn new(kind: impl Into<String>, payload: Value) -> Self {
        Self {
            queue: DEFAULT_QUEUE.to_owned(),
            kind: kind.into(),
            payload,
            run_at: None,
            delay: None,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            dedupe_key: None,
        }
    }

    /// Serializes `payload` with serde.
    pub fn with_payload<T: serde::Serialize>(
        kind: impl Into<String>,
        payload: &T,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::new(kind, serde_json::to_value(payload)?))
    }

    pub fn queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = queue.into();
        self
    }

    /// Absolute earliest start time.
    pub fn run_at(mut self, at: DateTime<Utc>) -> Self {
        self.run_at = Some(at);
        self
    }

    /// Delay relative to the database clock at insert time (ignored if `run_at` is set).
    pub fn delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    pub fn max_attempts(mut self, n: i32) -> Self {
        self.max_attempts = n.max(1);
        self
    }

    /// At most one job with this key exists at a time; a duplicate enqueue is a no-op.
    /// (Keys are released when a finished job is moved to the archive.)
    pub fn dedupe_key(mut self, key: impl Into<String>) -> Self {
        self.dedupe_key = Some(key.into());
        self
    }
}

/// Inserts a job. Pass `&mut *tx` (or `&mut PgConnection`) to make it part of a transaction;
/// rolling back the transaction then also drops the job (outbox).
///
/// Returns `Some(id)` for a new job, `None` when `dedupe_key` collided with an existing job.
pub async fn enqueue<'e, E: PgExecutor<'e>>(
    executor: E,
    job: Job,
) -> Result<Option<Uuid>, sqlx::Error> {
    let id = Uuid::now_v7();
    let row: Option<(Uuid,)> = sqlx::query_as(
        "INSERT INTO kit_jobs.jobs (id, queue, kind, payload, run_at, max_attempts, dedupe_key)
         VALUES ($1, $2, $3, $4, COALESCE($5, now() + $6::float8 * interval '1 second', now()), $7, $8)
         ON CONFLICT (dedupe_key) WHERE dedupe_key IS NOT NULL DO NOTHING
         RETURNING id",
    )
    .bind(id)
    .bind(&job.queue)
    .bind(&job.kind)
    .bind(&job.payload)
    .bind(job.run_at)
    .bind(job.delay.map(|d| d.as_secs_f64()))
    .bind(job.max_attempts)
    .bind(&job.dedupe_key)
    .fetch_optional(executor)
    .await?;
    Ok(row.map(|(id,)| id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Queued,
    Running,
    Done,
    Failed,
    Dead,
}

impl JobStatus {
    fn parse(s: &str) -> Self {
        match s {
            "running" => Self::Running,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "dead" => Self::Dead,
            _ => Self::Queued,
        }
    }
}

/// A row of `kit_jobs.jobs`.
#[derive(Debug, Clone)]
pub struct JobRecord {
    pub id: Uuid,
    pub queue: String,
    pub kind: String,
    pub payload: Value,
    pub run_at: DateTime<Utc>,
    pub attempts: i32,
    pub max_attempts: i32,
    pub last_error: Option<String>,
    pub status: JobStatus,
    pub locked_until: Option<DateTime<Utc>>,
    pub dedupe_key: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(FromRow)]
struct RawRecord {
    id: Uuid,
    queue: String,
    kind: String,
    payload: Value,
    run_at: DateTime<Utc>,
    attempts: i32,
    max_attempts: i32,
    last_error: Option<String>,
    status: String,
    locked_until: Option<DateTime<Utc>>,
    dedupe_key: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// Reads one job (admin/diagnostics/tests).
pub async fn get_job<'e, E: PgExecutor<'e>>(
    executor: E,
    id: Uuid,
) -> Result<Option<JobRecord>, sqlx::Error> {
    let raw: Option<RawRecord> = sqlx::query_as(
        "SELECT id, queue, kind, payload, run_at, attempts, max_attempts, last_error, status,
                locked_until, dedupe_key, created_at, updated_at
         FROM kit_jobs.jobs WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(executor)
    .await?;
    Ok(raw.map(|r| JobRecord {
        id: r.id,
        queue: r.queue,
        kind: r.kind,
        payload: r.payload,
        run_at: r.run_at,
        attempts: r.attempts,
        max_attempts: r.max_attempts,
        last_error: r.last_error,
        status: JobStatus::parse(&r.status),
        locked_until: r.locked_until,
        dedupe_key: r.dedupe_key,
        created_at: r.created_at,
        updated_at: r.updated_at,
    }))
}
