use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kit_db::Redacted;
use serde_json::Value;
use sqlx::{FromRow, PgPool};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::ctx::JobCtx;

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
    /// A [`JobError::Retry`]; `msg` is stored as the job's `last_error`.
    pub fn retry(msg: impl Into<String>) -> Self {
        Self::Retry(msg.into())
    }

    /// A [`JobError::Fatal`]; `msg` is stored as the job's `last_error`.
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

/// Any ordinary error (sqlx, serde, ...) is retryable, so `?` works inside handlers. The text is kept as the
/// job's `last_error`, as [`kit_db::describe`] gives it: the server and the decoder both quote stored values.
impl<E: std::error::Error + Send + Sync + 'static> From<E> for JobError {
    fn from(e: E) -> Self {
        Self::Retry(kit_db::describe(&e))
    }
}

/// Exponential backoff with jitter: `min(base * 2^(attempt-1), max)` scaled by a random 0.5..1.0.
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    /// Ceiling after the first failed attempt; it doubles with each further one. Default 5 s.
    pub base: Duration,
    /// Upper limit of the ceiling. Default 1 h.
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

    /// A random wait between half of and the whole [`Backoff::ceiling`] for `attempt`, so that jobs
    /// which failed together do not retry together.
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
    put_offs: i32,
}

/// Background job worker. Build, register handlers, then [`Worker::run`].
///
/// Delivery is at least once (a job whose lease is lost runs again), so handlers must be
/// idempotent.
///
/// A process may run several workers. Each has places of its own, so slow jobs of one do not hold up the others: give
/// a queue a worker for a limit of its own, and a kind for a limit such as one at a time. The limits are per process.
///
/// ```no_run
/// # async fn demo(pool: sqlx::PgPool, shutdown: kit_jobs::CancellationToken) {
/// use kit_jobs::Worker;
///
/// let mail = Worker::new(pool.clone())
///     .queues(["mail"])
///     .register("mail.send", |_ctx, _payload| async { Ok(()) })
///     .concurrency(2);
/// let imports = Worker::new(pool)
///     .register("import", |_ctx, _payload| async { Ok(()) })
///     .concurrency(1);
/// tokio::join!(mail.run(shutdown.clone()), imports.run(shutdown));
/// # }
/// ```
///
/// ```no_run
/// # async fn demo(pool: sqlx::PgPool) {
/// use kit_jobs::{CancellationToken, JobError, Worker};
///
/// let shutdown = CancellationToken::new();
/// Worker::new(pool)
///     .register("order.receipt", |_ctx, payload| async move {
///         let Some(order) = payload["order_id"].as_i64() else {
///             return Err(JobError::fatal("payload has no order_id"));
///         };
///         // ... send the receipt for `order`.
///         Ok(())
///     })
///     .concurrency(8)
///     .run(shutdown)
///     .await;
/// # }
/// ```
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
    /// A worker on the default queue with no handlers: concurrency 4, polling every 1 s, 60 s
    /// lease, reaping every 10 s, 30 s shutdown grace and [`Backoff::default`].
    ///
    /// The worker claims jobs, renews leases and stores outcomes through the same `pool` the handlers
    /// use. It needs more connections than all running handlers can hold at once: otherwise no lease can
    /// be renewed, and healthy jobs are stopped and run again.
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

    /// Replaces the queues to claim from (by default only `default`).
    pub fn queues<I, S>(mut self, queues: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.queues = queues.into_iter().map(Into::into).collect();
        self
    }

    /// Most jobs run at once by this worker; 0 counts as 1.
    pub fn concurrency(mut self, n: usize) -> Self {
        self.concurrency = n.max(1);
        self
    }

    /// How long to wait before looking for due jobs again when nothing else wakes the worker (a
    /// finished job does). Default 1 s. Zero never pauses: a worker with free capacity then queries the
    /// database in a loop.
    pub fn poll_interval(mut self, d: Duration) -> Self {
        self.poll_interval = d;
        self
    }

    /// Lease length; running jobs renew it every `lease / 3`. A job whose lease expires (crashed
    /// worker) is reclaimed. A worker that cannot renew it, because the database does not answer or the pool has no
    /// free connection, stops
    /// the handler before the lease ends, so that two copies do not run at once.
    /// Values under 30 ms count as 30 ms.
    pub fn lease(mut self, d: Duration) -> Self {
        self.lease = d.max(MIN_LEASE);
        self
    }

    /// How often this worker runs [`reap_expired`]. Default 10 s; zero loops like a zero
    /// [`Worker::poll_interval`].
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

    /// Sets the retry delays for jobs that fail on this worker.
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
        // Ends `shutdown_grace` after the shutdown began.
        let grace_over = async {
            cancel.cancelled().await;
            tokio::time::sleep(this.shutdown_grace).await;
        };
        tokio::pin!(grace_over);

        while !cancel.is_cancelled() {
            while set.try_join_next().is_some() {}

            if last_reap.is_none_or(|t| t.elapsed() >= this.reap_interval) {
                last_reap = Some(Instant::now());
                tokio::select! {
                    () = cancel.cancelled() => break,
                    reaped = reap_expired(&this.pool) => if let Err(e) = reaped {
                        tracing::error!(error = %Redacted(&e), "kit-jobs reap failed");
                    }
                }
            }

            let free = this.concurrency.saturating_sub(set.len());
            if free > 0 {
                // The lease runs from the claim in the database, which is no earlier than this.
                let asked = tokio::time::Instant::now();
                let claimed = tokio::select! {
                    biased;
                    claimed = this.claim(&kinds, free) => claimed,
                    // Jobs it may still have claimed are reclaimed when their lease ends.
                    () = &mut grace_over => {
                        tracing::warn!("kit-jobs shutdown grace exceeded; the claim got no answer");
                        return;
                    }
                };
                match claimed {
                    Ok(claimed) => {
                        for c in claimed {
                            let w = Arc::clone(&this);
                            let token = cancel.clone();
                            set.spawn(async move { w.execute(c, asked, token).await });
                        }
                    }
                    Err(e) => tracing::error!(error = %Redacted(&e), "kit-jobs claim failed"),
                }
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

        let drained = tokio::select! {
            biased;
            () = async { while set.join_next().await.is_some() {} } => true,
            () = &mut grace_over => false,
        };
        if !drained {
            tracing::warn!(
                left = set.len(),
                "kit-jobs shutdown grace exceeded; abandoning jobs"
            );
            set.abort_all();
        }
    }

    async fn claim(&self, kinds: &[String], limit: usize) -> Result<Vec<Claimed>, sqlx::Error> {
        // An array instead of a join: a plan made without knowing the limit expects many rows and would
        // join by reading the whole table.
        // One step per priority, so that jobs of an early one that wait for a later time are not read. The next step is
        // only taken while places are left: LIMIT stops the loop, and no row is locked that is not claimed.
        sqlx::query_as(
            "WITH RECURSIVE level (priority) AS (
                 SELECT min(priority) FROM kit_jobs.jobs WHERE status IN ('queued', 'failed')
                 UNION ALL
                 SELECT (SELECT min(j.priority) FROM kit_jobs.jobs j
                          WHERE j.status IN ('queued', 'failed') AND j.priority > level.priority)
                 FROM level WHERE level.priority IS NOT NULL
             )
             UPDATE kit_jobs.jobs j
             SET status = 'running', attempts = j.attempts + 1,
                 locked_until = now() + $4::float8 * interval '1 second', put_off_until = NULL,
                 updated_at = now()
             WHERE j.id = ANY (ARRAY(
                 SELECT due.id FROM level CROSS JOIN LATERAL (
                     SELECT id FROM kit_jobs.jobs
                     WHERE status IN ('queued', 'failed') AND priority = level.priority
                       AND run_at <= now() AND queue = ANY($1) AND kind = ANY($2)
                     ORDER BY run_at, id
                     LIMIT $3
                     FOR UPDATE SKIP LOCKED
                 ) due
                 WHERE level.priority IS NOT NULL
                 LIMIT $3
             ))
             RETURNING j.id, j.queue, j.kind, j.payload, j.attempts, j.max_attempts,
                       j.put_offs",
        )
        .bind(&self.queues)
        .bind(kinds)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(self.lease.as_secs_f64())
        .fetch_all(&self.pool)
        .await
    }

    /// Runs one claimed job. `asked` is when the claim was sent: the lease is counted from there.
    async fn execute(
        &self,
        job: Claimed,
        asked: tokio::time::Instant,
        shutdown: CancellationToken,
    ) {
        let mut lease_end = asked + self.lease;
        if lease_end <= tokio::time::Instant::now() {
            tracing::warn!(job = %job.id, "kit-jobs claim answered after its lease; not started");
            return;
        }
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
        let given = ctx.clone();
        // Handler runs in its own task so a panic is contained and reported as a failure.
        // It is called inside the task too: a closure can panic before it returns its future.
        let payload = job.payload;
        let mut handle = AbortOnDrop(tokio::spawn(async move { handler(given, payload).await }));
        // Counted from the claim like the lease: after a slow one the first renewal is due at once.
        let mut beat = tokio::time::interval_at(asked + self.lease / 3, self.lease / 3);
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let outcome = loop {
            tokio::select! {
                res = &mut handle.0 => break res,
                () = tokio::time::sleep_until(lease_end) => {
                    tracing::warn!(job = %job.id, "kit-jobs lease ran out; handler stopped");
                    return;
                }
                _ = beat.tick() => {
                    let asked = tokio::time::Instant::now();
                    let renewal = self.renew(job.id, job.attempts);
                    let Ok(renewed) = tokio::time::timeout_at(lease_end, renewal).await else {
                        // Without an answer another worker must be assumed to run it by now.
                        tracing::warn!(job = %job.id, "kit-jobs lease ran out; handler stopped");
                        return;
                    };
                    match renewed {
                        Ok(true) => lease_end = asked + self.lease,
                        Ok(false) => {
                            // Reclaimed: another worker may already run it. Stop this copy
                            // (dropping `handle` aborts it) and leave the row alone.
                            tracing::warn!(job = %job.id, "kit-jobs lease lost; handler stopped");
                            return;
                        }
                        Err(e) => {
                            tracing::warn!(job = %job.id, error = %Redacted(&e), "kit-jobs lease renewal failed");
                        }
                    }
                }
            }
        };
        let tries = job.attempts - job.put_offs;
        let result = match outcome {
            Ok(r) => r,
            Err(e) if e.is_panic() => Err(JobError::Retry("handler panicked".to_owned())),
            Err(_) => Err(JobError::Retry("handler task cancelled".to_owned())),
        };
        let stored = match &result {
            Ok(()) => self.complete(job.id, job.attempts).await,
            Err(err) => self.fail(&ctx, tries, err).await,
        };
        if let Err(e) = stored {
            // Lease will expire and the job will be reclaimed.
            tracing::error!(job = %job.id, error = %Redacted(&e), "kit-jobs could not record job outcome");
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

    /// Marks the job done, or has it wait again if its handler put it off or an enqueue joined it.
    async fn complete(&self, id: Uuid, attempt: i32) -> Result<(), sqlx::Error> {
        let res = sqlx::query(
            // Put off: one more attempt. Joined: as many as the one that joined asked for. Both: whichever is more. Whoever
            // joined changed something, so no later attempt may go on from the state of this one.
            "UPDATE kit_jobs.jobs
             SET status = CASE WHEN put_off_until > '-infinity' OR rerun_at IS NOT NULL
                               THEN 'queued' ELSE 'done' END,
                 run_at = CASE WHEN put_off_until > '-infinity' THEN put_off_until
                               ELSE COALESCE(rerun_at, run_at) END,
                 put_offs = CASE WHEN put_off_until > '-infinity' THEN put_offs + 1
                                 WHEN rerun_at IS NOT NULL THEN attempts ELSE put_offs END,
                 max_attempts = CASE WHEN put_off_until > '-infinity'
                                     THEN LEAST(GREATEST(max_attempts::bigint + 1, attempts::bigint + rerun_max_attempts),
                                                2147483647)::int
                                     WHEN rerun_at IS NOT NULL
                                     THEN LEAST(attempts::bigint + rerun_max_attempts, 2147483647)::int
                                     ELSE max_attempts END,
                 state = CASE WHEN rerun_at IS NULL THEN state END,
                 put_off_until = NULL, rerun_at = NULL, rerun_max_attempts = NULL, locked_until = NULL, last_error = NULL,
                 updated_at = now()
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

    /// Records a failure. A job that an enqueue joined does not die: it runs again for that. `tries` are the attempts so far without those that put the job off.
    async fn fail(&self, job: &JobCtx, tries: i32, err: &JobError) -> Result<(), sqlx::Error> {
        let fatal = matches!(err, JobError::Fatal(_));
        let delay = self.backoff.delay(tries);
        let status: Option<String> = sqlx::query_scalar(
            "UPDATE kit_jobs.jobs
             SET status = CASE WHEN NOT $3 AND attempts < max_attempts THEN 'failed'
                               WHEN rerun_at IS NULL THEN 'dead' ELSE 'queued' END,
                 last_error = $4, locked_until = NULL,
                 run_at = CASE WHEN $3 OR attempts >= max_attempts THEN COALESCE(rerun_at, now())
                               ELSE now() + $5::float8 * interval '1 second' END,
                 put_offs = CASE WHEN rerun_at IS NOT NULL AND ($3 OR attempts >= max_attempts)
                                 THEN attempts ELSE put_offs END,
                 max_attempts = CASE WHEN rerun_at IS NOT NULL AND ($3 OR attempts >= max_attempts)
                                     THEN LEAST(attempts::bigint + rerun_max_attempts, 2147483647)::int
                                     ELSE LEAST(GREATEST(max_attempts, attempts::bigint + rerun_max_attempts), 2147483647)::int
                                     END,
                 state = CASE WHEN rerun_at IS NULL THEN state END,
                 rerun_at = NULL, rerun_max_attempts = NULL, updated_at = now()
             WHERE id = $1 AND status = 'running' AND attempts = $2
             RETURNING status",
        )
        .bind(job.id)
        .bind(job.attempt)
        .bind(fatal)
        .bind(storable_error(err))
        .bind(delay.as_secs_f64())
        .fetch_optional(&self.pool)
        .await?;
        if let Some(status) = status {
            let dead = status == "dead";
            tracing::warn!(job = %job.id, kind = job.kind, attempt = job.attempt, dead, "kit-jobs job failed");
        }
        Ok(())
    }
}

/// The error text, cut, without NUL: Postgres refuses NUL in text, and a refused update would lose
/// the backoff and the fatal mark.
fn storable_error(err: &JobError) -> String {
    err.to_string()
        .chars()
        .take(MAX_ERROR_CHARS)
        .map(|c| {
            if c == '\0' {
                char::REPLACEMENT_CHARACTER
            } else {
                c
            }
        })
        .collect()
}

struct AbortOnDrop(tokio::task::JoinHandle<Result<(), JobError>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Reclaims jobs whose lease expired (worker crashed or stalled): back to `failed` (retry now), or
/// `dead` when attempts are exhausted (a job that others [joined](crate::Job::coalesce) runs again instead). Workers call this periodically; exposed for tests/admin.
///
/// Works in batches of 1,000, each its own transaction, and leaves a row another worker is reclaiming at that
/// moment to it: after an outage every worker finds the same expired jobs.
pub async fn reap_expired(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let mut total = 0;
    loop {
        let reclaimed = reap_batch(pool).await?;
        total += reclaimed;
        if reclaimed < REAP_BATCH.unsigned_abs() {
            return Ok(total);
        }
    }
}

const REAP_BATCH: i64 = 1_000;

async fn reap_batch(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let reclaimed: Vec<(Uuid, String, String)> = sqlx::query_as(
        "UPDATE kit_jobs.jobs
         SET status = CASE WHEN attempts < max_attempts THEN 'failed'
                           WHEN rerun_at IS NULL THEN 'dead' ELSE 'queued' END,
             run_at = CASE WHEN attempts < max_attempts THEN now() ELSE COALESCE(rerun_at, now()) END,
             put_offs = CASE WHEN rerun_at IS NOT NULL AND attempts >= max_attempts
                             THEN attempts ELSE put_offs END,
             max_attempts = LEAST(GREATEST(max_attempts, attempts::bigint + rerun_max_attempts), 2147483647)::int,
             state = CASE WHEN rerun_at IS NULL THEN state END,
             rerun_at = NULL, rerun_max_attempts = NULL, last_error = 'lease expired', locked_until = NULL, updated_at = now()
         WHERE id = ANY (ARRAY(
             SELECT id FROM kit_jobs.jobs WHERE status = 'running' AND locked_until < now()
              LIMIT $1 FOR UPDATE SKIP LOCKED))
         RETURNING id, kind, status",
    )
    .bind(REAP_BATCH)
    .fetch_all(pool)
    .await?;
    for (job, kind, status) in &reclaimed {
        tracing::warn!(%job, kind, status, "kit-jobs lease expired; job reclaimed");
    }
    Ok(reclaimed.len() as u64)
}

/// Job counts per kind and status (`queued`, `running`, `failed`, `dead`; finished jobs are not
/// counted), for monitoring. Kinds come from code, so the result is small; capped at 500 rows.
pub async fn queue_stats(pool: &PgPool) -> Result<Vec<(String, String, i64)>, sqlx::Error> {
    sqlx::query_as(
        // One branch per partial index, so finished jobs are never read.
        "SELECT kind, status, count(*) FROM (
             SELECT kind, status FROM kit_jobs.jobs WHERE status IN ('queued', 'failed')
             UNION ALL
             SELECT kind, status FROM kit_jobs.jobs WHERE status = 'running'
             UNION ALL
             SELECT kind, status FROM kit_jobs.jobs WHERE status = 'dead'
         ) j GROUP BY kind, status ORDER BY kind, status LIMIT 500",
    )
    .fetch_all(pool)
    .await
}
