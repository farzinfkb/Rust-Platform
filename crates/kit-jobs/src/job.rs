use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{FromRow, PgExecutor};
use uuid::Uuid;

use crate::ctx::JobCtx;
use crate::retention::archive_where;

/// Default attempts before a job becomes `dead`.
pub(crate) const DEFAULT_MAX_ATTEMPTS: i32 = 5;
/// Default priority.
pub(crate) const DEFAULT_PRIORITY: i16 = 100;
/// Default queue name.
pub(crate) const DEFAULT_QUEUE: &str = "default";

/// A job to enqueue. Build with [`Job::new`] and the chainable setters.
///
/// ```no_run
/// # async fn demo(pool: sqlx::PgPool) -> Result<(), sqlx::Error> {
/// use kit_jobs::{Job, enqueue};
///
/// let mut tx = pool.begin().await?;
/// // ... write the order in `tx`, then queue the mail in the same commit.
/// let job = Job::new("order.receipt", serde_json::json!({ "order_id": 42 }))
///     .max_attempts(8)
///     .dedupe_key("receipt:42");
/// enqueue(&mut *tx, job).await?;
/// tx.commit().await?;
/// # Ok(()) }
/// ```
#[derive(Debug, Clone)]
pub struct Job {
    pub(crate) queue: String,
    pub(crate) kind: String,
    pub(crate) payload: Value,
    pub(crate) run_at: Option<DateTime<Utc>>,
    pub(crate) delay: Option<Duration>,
    pub(crate) max_attempts: i32,
    pub(crate) dedupe_key: Option<String>,
    pub(crate) priority: i16,
    pub(crate) active_key: Option<String>,
    pub(crate) coalesce: bool,
}

impl Job {
    /// A job of `kind` (the name a [`Worker`](crate::Worker) handler is registered under) on the
    /// `default` queue, due at once, with 5 attempts, priority 100 and no dedupe key.
    pub fn new(kind: impl Into<String>, payload: Value) -> Self {
        Self {
            queue: DEFAULT_QUEUE.to_owned(),
            kind: kind.into(),
            payload,
            run_at: None,
            delay: None,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            dedupe_key: None,
            priority: DEFAULT_PRIORITY,
            active_key: None,
            coalesce: false,
        }
    }

    /// [`Job::new`] with a typed payload: serializes `payload` with serde.
    ///
    /// # Errors
    ///
    /// If `payload` cannot be represented as JSON.
    pub fn with_payload<T: serde::Serialize>(
        kind: impl Into<String>,
        payload: &T,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::new(kind, serde_json::to_value(payload)?))
    }

    /// Puts the job on another queue; only workers listening to it (see
    /// [`Worker::queues`](crate::Worker::queues)) claim it.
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

    /// Total attempts, the first included, before the job becomes `dead`; values below 1 count as
    /// 1.
    pub fn max_attempts(mut self, n: i32) -> Self {
        self.max_attempts = n.max(1);
        self
    }

    /// Among the jobs that are due, the ones with the lowest priority run first; within one, the ones due first.
    /// Default 100.
    ///
    /// Jobs of a higher number wait as long as lower ones keep every place of the worker busy: give work that
    /// must not wait a [`Worker`](crate::Worker) of its own. Use a few fixed numbers, because a claim looks at
    /// each one that waiting jobs have.
    pub fn priority(mut self, priority: i16) -> Self {
        self.priority = priority;
        self
    }

    /// At most one job with this key exists at a time; a duplicate enqueue is a no-op, whatever
    /// the state of the existing job. The key is held until the job leaves the table:
    ///
    /// * a finished job holds it until [`archive_done`](crate::archive_done) moves it;
    /// * a **dead** job holds it until someone acts: [`requeue_dead`] runs the same job again,
    ///   [`discard_dead`] archives it and frees the key.
    pub fn dedupe_key(mut self, key: impl Into<String>) -> Self {
        self.dedupe_key = Some(key.into());
        self.active_key = None;
        self.coalesce = false;
        self
    }

    /// No other job with this key waits or runs: until this one is done or dead, a duplicate enqueue is a no-op.
    /// After that the key is free at once.
    ///
    /// A job has one key: this setter, [`dedupe_key`](Self::dedupe_key) and [`coalesce`](Self::coalesce) replace
    /// each other. This one and `coalesce` share their keys; use the same one for a key everywhere.
    pub fn dedupe_while_active(mut self, key: impl Into<String>) -> Self {
        self.active_key = Some(key.into());
        self.coalesce = false;
        self.dedupe_key = None;
        self
    }

    /// For a job that brings something up to date, such as an index after an edit: many enqueues become few
    /// runs, and none of the changes is missed.
    ///
    /// * While a job with this key waits, also for a retry, the enqueue joins it: it starts when it would have.
    /// * While one runs, it runs once more after that: at the earliest time and with the most attempts that the jobs
    ///   that joined ask for. If the running attempt fails and is retried, or is put off, that next attempt is the run.
    /// * Either way the change has at least as many attempts as this job asks for before the job dies.
    /// * A job that waits gets the better [priority](Self::priority) of the two. One that runs again does so with the best
    ///   of those that joined, whatever it had before.
    ///
    /// It is for changes that the handler sees once they are committed. The time of an enqueue that joins is no promise: a
    /// run before it counts too. For something that is to happen later, such as a publication, use a job of its own.
    ///
    /// The job that is there keeps its payload and other settings, so put into the payload what the key says and have
    /// the handler read the rest. What it has [saved](crate::JobCtx::save_state) is dropped, because it no longer
    /// holds after a change. It runs again under the same id, and [`JobCtx::attempt`](crate::JobCtx) goes on counting:
    /// a handler must not take the id for a sign that the work is done already.
    ///
    /// Enqueue in the transaction that makes the change: the job then starts or ends only after the commit. Keep that
    /// transaction short, and shorter than the lease of the [`Worker`](crate::Worker): it holds up the job and other
    /// enqueues of the same key. A key that some open transaction holds at every moment never gets its turn. In
    /// `REPEATABLE READ` the enqueue can fail with a serialization error.
    ///
    /// All workers must be of a version that has this method: an earlier one does not run the job again.
    pub fn coalesce(mut self, key: impl Into<String>) -> Self {
        self.active_key = Some(key.into());
        self.coalesce = true;
        self.dedupe_key = None;
        self
    }
}

/// What an enqueue with a coalesced key does to the job that is there: a running one runs again, a waiting one
/// forgets its state and gets the attempts it lacks. Both take the priority. A waiting one with nothing to change is
/// locked all the same.
macro_rules! on_active_key_join {
    () => {
        "ON CONFLICT (active_key) WHERE active_key IS NOT NULL AND status IN ('queued', 'running', 'failed')
         DO UPDATE SET
             rerun_at = CASE WHEN jobs.status = 'running' THEN LEAST(jobs.rerun_at, EXCLUDED.run_at) END,
             rerun_max_attempts = CASE WHEN jobs.status = 'running' THEN GREATEST(jobs.rerun_max_attempts, EXCLUDED.max_attempts) END,
             max_attempts = CASE WHEN jobs.status = 'running' THEN jobs.max_attempts
                                 ELSE GREATEST(jobs.max_attempts,
                                               LEAST(jobs.attempts::bigint + EXCLUDED.max_attempts, 2147483647)::int) END,
             state = CASE WHEN jobs.status = 'running' THEN jobs.state END,
             priority = CASE WHEN jobs.status = 'running' AND jobs.rerun_at IS NULL THEN EXCLUDED.priority
                             ELSE LEAST(jobs.priority, EXCLUDED.priority) END
         WHERE jobs.status = 'running' OR jobs.state IS NOT NULL OR jobs.priority > EXCLUDED.priority
            OR jobs.max_attempts < jobs.attempts::bigint + EXCLUDED.max_attempts"
    };
}

/// Inserts a job. Pass `&mut *tx` (or `&mut PgConnection`) to make it part of a transaction;
/// rolling back the transaction then also drops the job (outbox).
///
/// Returns `Some(id)` for a new job, `None` when its key belongs to an existing job, which it may have joined
/// (see [`Job::coalesce`]).
pub async fn enqueue<'e, E: PgExecutor<'e>>(
    executor: E,
    job: Job,
) -> Result<Option<Uuid>, sqlx::Error> {
    let id = Uuid::now_v7();
    let insert = if job.coalesce {
        // While the job waits, this drops its state and locks its row, even with nothing to change: it does not start
        // before the caller commits, and so reads what the caller has written.
        concat!(
        "INSERT INTO kit_jobs.jobs
             (id, queue, kind, payload, run_at, max_attempts, dedupe_key, priority, active_key)
         VALUES ($1, $2, $3, $4, COALESCE($5, now() + $6::float8 * interval '1 second', now()), $7, $8, $9, $10)
         ",
            on_active_key_join!(),
            "
         RETURNING id"
        )
    } else {
        "INSERT INTO kit_jobs.jobs
             (id, queue, kind, payload, run_at, max_attempts, dedupe_key, priority, active_key)
         VALUES ($1, $2, $3, $4, COALESCE($5, now() + $6::float8 * interval '1 second', now()), $7, $8, $9, $10)
         ON CONFLICT DO NOTHING
         RETURNING id"
    };
    let row: Option<(Uuid,)> = sqlx::query_as(insert)
        .bind(id)
        .bind(&job.queue)
        .bind(&job.kind)
        .bind(&job.payload)
        .bind(job.run_at)
        .bind(job.delay.map(|d| d.as_secs_f64()))
        .bind(job.max_attempts)
        .bind(&job.dedupe_key)
        .bind(job.priority)
        .bind(&job.active_key)
        .fetch_optional(executor)
        .await?;
    // Another id is that of the running job this one has joined.
    Ok(row.map(|(stored,)| stored).filter(|stored| *stored == id))
}

/// Inserts many jobs with one statement; otherwise like [`enqueue`]. Returns how many were new: a
/// job whose key is taken, also by an earlier one of `jobs`, is left out. Of those with one
/// [coalesced](Job::coalesce) key the first is inserted, due at the earliest time, with the most attempts and the best
/// priority of them all.
///
/// The keys are inserted in sorted order, so two calls with the same keys wait for each other instead
/// of deadlocking. Several calls in one transaction need an order of their own.
pub async fn enqueue_many<'e, E: PgExecutor<'e>>(
    executor: E,
    jobs: &[Job],
) -> Result<u64, sqlx::Error> {
    if jobs.is_empty() {
        return Ok(0);
    }
    fn column<'a, T>(jobs: &'a [Job], f: impl Fn(&'a Job) -> T) -> Vec<T> {
        jobs.iter().map(f).collect()
    }
    let new: i64 = sqlx::query_scalar(
        // A statement may touch a row once: of the jobs with a coalesced key only the first is inserted.
        concat!(
        "WITH job AS (
             SELECT j.*, min(j.run_at) FILTER (WHERE j.joining) OVER same AS earliest,
                    max(j.max_attempts) FILTER (WHERE j.joining) OVER same AS most,
                    min(j.priority) FILTER (WHERE j.joining) OVER same AS best,
                    bool_or(j.joining) OVER same AS joins,
                    row_number() OVER (same ORDER BY NOT j.joining, j.nth) AS turn
             FROM (SELECT given.*, COALESCE(at, now() + delay * interval '1 second', now()) AS run_at
                     FROM unnest($1::uuid[], $2::text[], $3::text[], $4::jsonb[], $5::timestamptz[],
                         $6::float8[], $7::int4[], $8::text[], $9::int2[], $10::text[], $11::bool[])
                          WITH ORDINALITY
                          AS given (id, queue, kind, payload, at, delay, max_attempts, dedupe_key, priority,
                                    active_key, joining, nth)) j
             WINDOW same AS (PARTITION BY j.active_key)
         ), plain AS (
             INSERT INTO kit_jobs.jobs
                 (id, queue, kind, payload, run_at, max_attempts, dedupe_key, priority, active_key)
             SELECT id, queue, kind, payload, run_at, max_attempts, dedupe_key, priority, active_key
             FROM job WHERE active_key IS NULL OR NOT joins
             ORDER BY dedupe_key, active_key, nth
             ON CONFLICT DO NOTHING
             RETURNING id
         ), joined AS (
             INSERT INTO kit_jobs.jobs
                 (id, queue, kind, payload, run_at, max_attempts, dedupe_key, priority, active_key)
             SELECT id, queue, kind, payload, earliest, most, dedupe_key, best, active_key
             FROM job WHERE active_key IS NOT NULL AND joins AND turn = 1
             ORDER BY active_key
         ",
            on_active_key_join!(),
            "
             RETURNING id
         )
         SELECT (SELECT count(*) FROM plain) + (SELECT count(*) FROM joined WHERE id = ANY ($1))"
        ),
    )
    .bind(column(jobs, |_| Uuid::now_v7()))
    .bind(column(jobs, |j| j.queue.as_str()))
    .bind(column(jobs, |j| j.kind.as_str()))
    .bind(column(jobs, |j| &j.payload))
    .bind(column(jobs, |j| j.run_at))
    .bind(column(jobs, |j| j.delay.map(|d| d.as_secs_f64())))
    .bind(column(jobs, |j| j.max_attempts))
    .bind(column(jobs, |j| j.dedupe_key.as_deref()))
    .bind(column(jobs, |j| j.priority))
    .bind(column(jobs, |j| j.active_key.as_deref()))
    .bind(column(jobs, |j| j.coalesce))
    .fetch_one(executor)
    .await?;
    Ok(new.unsigned_abs())
}

/// Takes back the job that waits under `key`, which it was given with [`Job::dedupe_while_active`] or
/// [`Job::coalesce`]: moves it to `kit_jobs.jobs_archive`, with the status it had. Returns `false` and changes nothing
/// if there is none or it is running.
pub async fn cancel_waiting<'e, E: PgExecutor<'e>>(
    executor: E,
    key: &str,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(archive_where!(
        "active_key = $1 AND status IN ('queued', 'failed')"
    ))
    .bind(key)
    .execute(executor)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Gives a dead job `extra_attempts` more attempts (below 1 counts as 1), the first due now.
/// Returns `false` and changes nothing if there is no such job or it is not dead.
///
/// The job keeps its id, payload and dedupe key. Its attempt count goes on instead of starting
/// over, because a worker that lost the job's lease is told apart by it; `max_attempts` grows to
/// match, and the backoff continues where it was.
///
/// Also `false` if another job has taken its key in the meantime (see [`Job::dedupe_while_active`]). If one takes it
/// at this very moment, the database refuses with a unique violation.
pub async fn requeue_dead<'e, E: PgExecutor<'e>>(
    executor: E,
    id: Uuid,
    extra_attempts: i32,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE kit_jobs.jobs
         SET status = 'queued', run_at = now(), locked_until = NULL, updated_at = now(),
             max_attempts = LEAST(attempts::bigint + $2, 2147483647)::int
         WHERE id = $1 AND status = 'dead'
           AND NOT EXISTS (SELECT 1 FROM kit_jobs.jobs other
                            WHERE other.active_key = jobs.active_key
                              AND other.status IN ('queued', 'running', 'failed'))",
    )
    .bind(id)
    .bind(extra_attempts.max(1))
    .execute(executor)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// The first `$limit` jobs of a kind that wait for a later time, in the order of `run_at`, if `$when` holds. The index gives
/// the first of each priority. The time is that of the clock: `now()` would find a job again that was woken since the
/// transaction began.
macro_rules! first_waiting {
    ($limit:literal, $when:literal) => {
        concat!(
            "SELECT first.id, first.run_at FROM level CROSS JOIN LATERAL (
                      SELECT id, run_at FROM kit_jobs.jobs
                       WHERE status IN ('queued', 'failed') AND status = 'queued'
                         AND priority = level.priority AND kind = $1 AND run_at > (SELECT clock_timestamp())
                       ORDER BY run_at, id LIMIT ",
            $limit,
            ") first
              WHERE level.priority IS NOT NULL AND ",
            $when,
            " ORDER BY first.run_at, first.id LIMIT ",
            $limit
        )
    };
}

/// The first job of `$waiting` that no other call has locked. Only this one is locked, so that calls at the same time wake a
/// job each. One whose time has changed since it was read was woken by another call.
macro_rules! first_unlocked {
    ($waiting:expr) => {
        concat!(
            "(SELECT j.id FROM (",
            $waiting,
            ") next JOIN kit_jobs.jobs j ON j.id = next.id
              WHERE j.status = 'queued' AND j.run_at = next.run_at
              ORDER BY next.run_at, next.id LIMIT 1 FOR UPDATE OF j SKIP LOCKED)"
        )
    };
}

/// Makes the waiting job of `kind` that is due first due now. Returns `false` if none waits for a later
/// time. Jobs that failed keep their backoff.
///
/// For handlers of which only one can work at a time: the ones that find it busy enqueue themselves for
/// later, and the one that ends calls this.
pub async fn run_next<'e, E: PgExecutor<'e>>(executor: E, kind: &str) -> Result<bool, sqlx::Error> {
    // The first of all is nearly always free. Only if another call has locked it are more looked at: with few jobs of the
    // kind, that reads through all that wait for a later time.
    let res = sqlx::query(concat!(
        "WITH RECURSIVE level (priority) AS (
             SELECT min(priority) FROM kit_jobs.jobs WHERE status IN ('queued', 'failed')
             UNION ALL
             SELECT (SELECT min(j.priority) FROM kit_jobs.jobs j
                      WHERE j.status IN ('queued', 'failed') AND j.priority > level.priority)
             FROM level WHERE level.priority IS NOT NULL
         ), head AS MATERIALIZED (",
        first_waiting!("1", "true"),
        ")
         UPDATE kit_jobs.jobs SET run_at = clock_timestamp(), updated_at = now()
         WHERE id = COALESCE(",
        first_unlocked!("SELECT id, run_at FROM head"),
        ", ",
        first_unlocked!(first_waiting!("32", "EXISTS (SELECT 1 FROM head)")),
        ")"
    ))
    .bind(kind)
    .execute(executor)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Puts `job` in the place of the running job `ctx`, whose `dedupe_key` it has: for a handler that got
/// somewhere, cannot finish now, and wants the rest done by a job with all its attempts. The handler then
/// returns `Ok`.
///
/// The running job loses its key and its remaining attempts in the same commit: if its process dies before
/// it is marked done, it ends `dead` instead of running beside its successor. Returns `false` and changes
/// nothing if this attempt has lost the job to another worker, or the keys differ.
pub async fn hand_over(ctx: &JobCtx, job: Job) -> Result<bool, sqlx::Error> {
    let mut tx = ctx.pool.begin().await?;
    let given_up = sqlx::query(
        "UPDATE kit_jobs.jobs SET dedupe_key = NULL, max_attempts = attempts, put_off_until = '-infinity',
                updated_at = now()
          WHERE id = $1 AND attempts = $2 AND status = 'running' AND dedupe_key = $3",
    )
    .bind(ctx.id)
    .bind(ctx.attempt)
    .bind(&job.dedupe_key)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if given_up == 0 || enqueue(&mut *tx, job).await?.is_none() {
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

/// [`requeue_dead`] for the job that holds `dedupe_key`: a dead job keeps its key, so enqueuing another
/// one with it does nothing.
pub async fn requeue_dead_key<'e, E: PgExecutor<'e>>(
    executor: E,
    dedupe_key: &str,
    extra_attempts: i32,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE kit_jobs.jobs
         SET status = 'queued', run_at = now(), locked_until = NULL, updated_at = now(),
             max_attempts = LEAST(attempts::bigint + $2, 2147483647)::int
         WHERE dedupe_key = $1 AND status = 'dead'",
    )
    .bind(dedupe_key)
    .bind(extra_attempts.max(1))
    .execute(executor)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Gives up on a dead job: moves it to `kit_jobs.jobs_archive`, still marked `dead`, which frees
/// its dedupe key for a new job. Returns `false` and changes nothing if there is no such job or it
/// is not dead.
pub async fn discard_dead<'e, E: PgExecutor<'e>>(
    executor: E,
    id: Uuid,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(archive_where!("id = $1 AND status = 'dead'"))
        .bind(id)
        .execute(executor)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Lifecycle state of a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    /// Waiting for its first attempt, or put off by one. Also what an unrecognised stored status reads as.
    Queued,
    /// Claimed by a worker and leased to it.
    Running,
    /// The handler succeeded.
    Done,
    /// The last attempt failed or lost its lease; it is retried at `run_at`.
    Failed,
    /// Attempts are exhausted or the handler returned a fatal error; never retried automatically.
    /// See [`requeue_dead`] and [`discard_dead`].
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
    /// UUIDv7 assigned by [`enqueue`].
    pub id: Uuid,
    /// Queue the job is claimed from.
    pub queue: String,
    /// Selects the handler.
    pub kind: String,
    /// Passed to the handler unchanged.
    pub payload: Value,
    /// Earliest time of the next attempt; after a failure, the end of the backoff.
    pub run_at: DateTime<Utc>,
    /// Attempts started so far, also those of earlier runs (see [`Job::coalesce`]), counted when a worker claims the job.
    pub attempts: i32,
    /// Limit on `attempts`, at least 1.
    pub max_attempts: i32,
    /// Message of the latest failure, cut to 4,000 characters with NUL replaced by U+FFFD, or
    /// `lease expired`; `None` if there was none or a later attempt succeeded.
    pub last_error: Option<String>,
    /// Current state.
    pub status: JobStatus,
    /// Lease expiry, set only while the job is running.
    pub locked_until: Option<DateTime<Utc>>,
    /// Uniqueness key given at enqueue, if any.
    pub dedupe_key: Option<String>,
    /// Enqueue time, by the database clock.
    pub created_at: DateTime<Utc>,
    /// Last state change or lease renewal, by the database clock.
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
