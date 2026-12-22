use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use sqlx::{FromRow, PgPool};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
type Handler = Arc<dyn Fn(JobCtx, Value) -> BoxFuture<Result<(), JobError>> + Send + Sync>;

/// Error returned by a handler.
#[derive(Debug)]
pub enum JobError {
    /// Retry with backoff (until `max_attempts`, then `dead`).
    Retry(String),
    /// Do not retry; the job becomes `dead` immediately.
    Fatal(String),
}

impl JobError {
    pub fn retry(msg: impl Into<String>) -> Self {
        Self::Retry(msg.into())
    }

    pub fn fatal(msg: impl Into<String>) -> Self {
        Self::Fatal(msg.into())
    }
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retry(m) | Self::Fatal(m) => f.write_str(m),
        }
    }
}

/// Any ordinary error (sqlx, serde, ...) is retryable, so `?` works inside handlers.
impl<E: std::error::Error + Send + Sync + 'static> From<E> for JobError {
    fn from(e: E) -> Self {
        Self::Retry(e.to_string())
    }
}

/// Context handed to a handler.
#[derive(Clone)]
pub struct JobCtx {
    pub id: Uuid,
    pub queue: String,
    pub kind: String,
    /// 1-based number of the current attempt.
    pub attempt: i32,
    pub max_attempts: i32,
    pub pool: PgPool,
    /// Cancelled when the worker is shutting down; long handlers should observe it.
    pub shutdown: CancellationToken,
}

/// Exponential backoff with jitter: `min(base * 2^(attempt-1), max)` scaled by a random 0.5..1.0.
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub base: Duration,
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            base: Duration::from_secs(5),
            max: Duration::from_secs(3600),
        }
    }
}

impl Backoff {
    /// Upper bound (before jitter) after `attempt` failed attempts (1-based).
    pub fn ceiling(&self, attempt: i32) -> Duration {
        let exp = u32::try_from((attempt - 1).clamp(0, 30)).unwrap_or(30);
        self.base
            .saturating_mul(2u32.saturating_pow(exp))
            .min(self.max)
    }

    pub fn delay(&self, attempt: i32) -> Duration {
        let jitter = 0.5 + 0.5 * (f64::from(rand::random::<u32>()) / f64::from(u32::MAX));
        self.ceiling(attempt).mul_f64(jitter)
    }
}

/// Shortest lease: a zero renewal interval would panic.
const MIN_LEASE: Duration = Duration::from_millis(30);
/// Longest stored `last_error`, in characters.
const MAX_ERROR_CHARS: usize = 4_000;

#[derive(FromRow)]
struct Claimed {
    id: Uuid,
    queue: String,
    kind: String,
    payload: Value,
    attempts: i32,
    max_attempts: i32,
}

/// Background job worker. Build, register handlers, then [`Worker::run`].
pub struct Worker {
    pool: PgPool,
    handlers: HashMap<String, Handler>,
    queues: Vec<String>,
    concurrency: usize,
    poll_interval: Duration,
    lease: Duration,
    reap_interval: Duration,
    shutdown_grace: Duration,
    backoff: Backoff,
}

impl Worker {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            handlers: HashMap::new(),
            queues: vec![crate::job::DEFAULT_QUEUE.to_owned()],
            concurrency: 4,
            poll_interval: Duration::from_secs(1),
            lease: Duration::from_secs(60),
            reap_interval: Duration::from_secs(10),
            shutdown_grace: Duration::from_secs(30),
            backoff: Backoff::default(),
        }
    }

    /// Registers the handler for `kind`. A worker only claims kinds it has handlers for.
    pub fn register<F, Fut>(mut self, kind: impl Into<String>, handler: F) -> Self
    where
        F: Fn(JobCtx, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), JobError>> + Send + 'static,
    {
        self.handlers
            .insert(kind.into(), Arc::new(move |c, p| Box::pin(handler(c, p))));
        self
    }

    pub fn queues<I, S>(mut self, queues: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.queues = queues.into_iter().map(Into::into).collect();
        self
    }

    pub fn concurrency(mut self, n: usize) -> Self {
        self.concurrency = n.max(1);
        self
    }

    pub fn poll_interval(mut self, d: Duration) -> Self {
        self.poll_interval = d;
        self
    }

    /// Lease length; running jobs renew it every `lease / 3`. A job whose lease expires (crashed
    /// worker) is reclaimed.
    /// Values under 30 ms count as 30 ms.
    pub fn lease(mut self, d: Duration) -> Self {
        self.lease = d.max(MIN_LEASE);
        self
    }

    pub fn reap_interval(mut self, d: Duration) -> Self {
        self.reap_interval = d;
        self
    }

    /// How long in-flight jobs get to finish after shutdown before being abandoned (their lease
    /// then expires and they are retried).
    pub fn shutdown_grace(mut self, d: Duration) -> Self {
        self.shutdown_grace = d;
        self
    }

    pub fn backoff(mut self, b: Backoff) -> Self {
        self.backoff = b;
        self
    }

    /// Runs until `cancel` is triggered, then drains in-flight jobs (up to `shutdown_grace`).
    pub async fn run(self, cancel: CancellationToken) {
        let kinds: Vec<String> = self.handlers.keys().cloned().collect();
        if kinds.is_empty() {
            tracing::warn!("kit-jobs worker started without handlers; nothing to do");
        }
        let this = Arc::new(self);
        let mut set: JoinSet<()> = JoinSet::new();
        let mut last_reap: Option<Instant> = None;

        while !cancel.is_cancelled() {
            while set.try_join_next().is_some() {}

            if last_reap.is_none_or(|t| t.elapsed() >= this.reap_interval) {
                last_reap = Some(Instant::now());
                if let Err(e) = reap_expired(&this.pool).await {
                    tracing::error!(error = %e, "kit-jobs reap failed");
                }
            }

            let free = this.concurrency.saturating_sub(set.len());
            let mut full_batch = false;
            if free > 0 {
                match this.claim(&kinds, free).await {
                    Ok(claimed) => {
                        full_batch = claimed.len() == free;
                        for c in claimed {
                            let w = Arc::clone(&this);
                            let token = cancel.clone();
                            set.spawn(async move { w.execute(c, token).await });
                        }
                    }
                    Err(e) => tracing::error!(error = %e, "kit-jobs claim failed"),
                }
            }
            if full_batch && set.len() < this.concurrency {
                continue;
            }

            let can_poll = set.len() < this.concurrency;
            let finished = async {
                if set.is_empty() {
                    std::future::pending::<()>().await;
                } else {
                    set.join_next().await;
                }
            };
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(this.poll_interval), if can_poll => {}
                // At full capacity too, expired leases of crashed workers are reclaimed on time.
                () = tokio::time::sleep(this.reap_interval) => {}
                () = finished => {}
            }
        }

        let drain = async { while set.join_next().await.is_some() {} };
        if tokio::time::timeout(this.shutdown_grace, drain)
            .await
            .is_err()
        {
            tracing::warn!(
                left = set.len(),
                "kit-jobs shutdown grace exceeded; abandoning jobs"
            );
            set.abort_all();
        }
    }

    async fn claim(&self, kinds: &[String], limit: usize) -> Result<Vec<Claimed>, sqlx::Error> {
        sqlx::query_as(
            "WITH picked AS (
                 SELECT id FROM kit_jobs.jobs
                 WHERE status IN ('queued', 'failed') AND run_at <= now()
                   AND queue = ANY($1) AND kind = ANY($2)
                 ORDER BY run_at, id
                 LIMIT $3
                 FOR UPDATE SKIP LOCKED
             )
             UPDATE kit_jobs.jobs j
             SET status = 'running', attempts = j.attempts + 1,
                 locked_until = now() + $4::float8 * interval '1 second', updated_at = now()
             FROM picked WHERE j.id = picked.id
             RETURNING j.id, j.queue, j.kind, j.payload, j.attempts, j.max_attempts",
        )
        .bind(&self.queues)
        .bind(kinds)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(self.lease.as_secs_f64())
        .fetch_all(&self.pool)
        .await
    }

    async fn execute(&self, job: Claimed, shutdown: CancellationToken) {
        let Some(handler) = self.handlers.get(&job.kind).cloned() else {
            return;
        };
        let ctx = JobCtx {
            id: job.id,
            queue: job.queue,
            kind: job.kind.clone(),
            attempt: job.attempts,
            max_attempts: job.max_attempts,
            pool: self.pool.clone(),
            shutdown,
        };
        // Handler runs in its own task so a panic is contained and reported as a failure.
        let mut handle = AbortOnDrop(tokio::spawn(handler(ctx, job.payload)));
        let mut beat = tokio::time::interval(self.lease / 3);
        beat.tick().await;
        let outcome = loop {
            tokio::select! {
                res = &mut handle.0 => break res,
                _ = beat.tick() => {
                    match self.renew(job.id, job.attempts).await {
                        Ok(true) => {}
                        Ok(false) => {
                            // Reclaimed: another worker may already run it. Stop this copy
                            // (dropping `handle` aborts it) and leave the row alone.
                            tracing::warn!(job = %job.id, "kit-jobs lease lost; handler stopped");
                            return;
                        }
                        Err(e) => {
                            tracing::warn!(job = %job.id, error = %e, "kit-jobs lease renewal failed");
                        }
                    }
                }
            }
        };
        let result = match outcome {
            Ok(r) => r,
            Err(e) if e.is_panic() => Err(JobError::Retry("handler panicked".to_owned())),
            Err(_) => Err(JobError::Retry("handler task cancelled".to_owned())),
        };
        let stored = match &result {
            Ok(()) => self.complete(job.id, job.attempts).await,
            Err(err) => {
                self.fail(&job.kind, job.id, job.attempts, job.max_attempts, err)
                    .await
            }
        };
        if let Err(e) = stored {
            // Lease will expire and the job will be reclaimed.
            tracing::error!(job = %job.id, error = %e, "kit-jobs could not record job outcome");
        }
    }

    /// Extends the lease; `false` when this attempt no longer holds it.
    async fn renew(&self, id: Uuid, attempt: i32) -> Result<bool, sqlx::Error> {
        let res = sqlx::query(
            "UPDATE kit_jobs.jobs
             SET locked_until = now() + $3::float8 * interval '1 second', updated_at = now()
             WHERE id = $1 AND status = 'running' AND attempts = $2",
        )
        .bind(id)
        .bind(attempt)
        .bind(self.lease.as_secs_f64())
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn complete(&self, id: Uuid, attempt: i32) -> Result<(), sqlx::Error> {
        let res = sqlx::query(
            "UPDATE kit_jobs.jobs
             SET status = 'done', locked_until = NULL, last_error = NULL, updated_at = now()
             WHERE id = $1 AND status = 'running' AND attempts = $2",
        )
        .bind(id)
        .bind(attempt)
        .execute(&self.pool)
        .await?;
        if res.rows_affected() == 0 {
            tracing::warn!(job = %id, "kit-jobs lease lost before completion");
        }
        Ok(())
    }

    async fn fail(
        &self,
        kind: &str,
        id: Uuid,
        attempt: i32,
        max_attempts: i32,
        err: &JobError,
    ) -> Result<(), sqlx::Error> {
        let fatal = matches!(err, JobError::Fatal(_));
        let delay = self.backoff.delay(attempt);
        let res = sqlx::query(
            "UPDATE kit_jobs.jobs
             SET status = CASE WHEN $3 OR attempts >= max_attempts THEN 'dead' ELSE 'failed' END,
                 last_error = $4, locked_until = NULL,
                 run_at = now() + $5::float8 * interval '1 second', updated_at = now()
             WHERE id = $1 AND status = 'running' AND attempts = $2",
        )
        .bind(id)
        .bind(attempt)
        .bind(fatal)
        .bind(
            err.to_string()
                .chars()
                .take(MAX_ERROR_CHARS)
                .collect::<String>(),
        )
        .bind(delay.as_secs_f64())
        .execute(&self.pool)
        .await?;
        if res.rows_affected() > 0 {
            let dead = fatal || attempt >= max_attempts;
            tracing::warn!(job = %id, kind, attempt, dead, "kit-jobs job failed");
        }
        Ok(())
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<Result<(), JobError>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Reclaims jobs whose lease expired (worker crashed or stalled): back to `failed` (retry now), or
/// `dead` when attempts are exhausted. Workers call this periodically; exposed for tests/admin.
pub async fn reap_expired(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE kit_jobs.jobs
         SET status = CASE WHEN attempts >= max_attempts THEN 'dead' ELSE 'failed' END,
             last_error = 'lease expired', locked_until = NULL, run_at = now(), updated_at = now()
         WHERE status = 'running' AND locked_until < now()",
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Job counts per kind and status (`queued`, `running`, `failed`, `dead`; finished jobs are not
/// counted), for monitoring. Kinds come from code, so the result is small; capped at 500 rows.
pub async fn queue_stats(pool: &PgPool) -> Result<Vec<(String, String, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT kind, status, count(*) FROM kit_jobs.jobs
          WHERE status IN ('queued', 'running', 'failed', 'dead')
          GROUP BY kind, status ORDER BY kind, status LIMIT 500",
    )
    .fetch_all(pool)
    .await
}
