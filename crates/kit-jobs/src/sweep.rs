use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kit_db::Batches;
use tokio::task::JoinSet;

use crate::worker::{JobError, Worker};

type Claim =
    Arc<dyn Fn(i64) -> Pin<Box<dyn Future<Output = Result<u64, JobError>> + Send>> + Send + Sync>;

/// Looks for rows whose time has come and has their work done, for work whose truth is a row of the application and
/// not the job: a delivery to try again, a post to publish, an offer that ends.
///
/// Each source is a function that takes up to `limit` due rows and returns how many it took. In one transaction it
/// locks them, moves their time ahead and enqueues their jobs. If a job is lost, its row is due again after that time.
/// A job that is only late is due again as well: a key such as below keeps the sweep from adding a second one.
///
/// ```no_run
/// # async fn demo(pool: sqlx::PgPool, shutdown: kit_jobs::CancellationToken)
/// # -> Result<(), kit_jobs::ScheduleError> {
/// use std::time::Duration;
/// use kit_jobs::{DueSweep, Job, Scheduler, Worker, enqueue_many};
///
/// async fn deliveries(pool: &sqlx::PgPool, limit: i64) -> Result<u64, sqlx::Error> {
///     let mut tx = pool.begin().await?;
///     let due: Vec<i64> = sqlx::query_scalar(
///         "UPDATE shop.deliveries SET next_try_at = now() + interval '2 minutes'
///           WHERE id = ANY (ARRAY(
///               SELECT id FROM shop.deliveries WHERE next_try_at <= now()
///                ORDER BY next_try_at LIMIT $1 FOR UPDATE SKIP LOCKED))
///          RETURNING id",
///     )
///     .bind(limit)
///     .fetch_all(&mut *tx)
///     .await?;
///     let job = |id: &i64| Job::new("deliver", (*id).into()).dedupe_while_active(format!("deliver:{id}"));
///     let jobs: Vec<Job> = due.iter().map(job).collect();
///     enqueue_many(&mut *tx, &jobs).await?;
///     tx.commit().await?;
///     Ok(due.len() as u64)
/// }
///
/// let db = pool.clone();
/// let sweep = DueSweep::new().source("deliveries", move |limit| {
///     let db = db.clone();
///     async move { Ok(deliveries(&db, limit).await?) }
/// });
/// // A worker of its own: one sweep at a time in this process, and never behind other jobs.
/// let sweeper = sweep.register("sweep", Worker::new(pool.clone()).concurrency(1));
/// let ticks = Scheduler::new(pool).every("sweep", Duration::from_secs(30))?;
/// tokio::join!(sweeper.run(shutdown.clone()), ticks.run(shutdown));
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct DueSweep {
    sources: Vec<(String, Claim)>,
    limit: u32,
    rounds: u32,
    time_limit: Duration,
}

/// What a sweep did with one source.
#[derive(Debug)]
#[non_exhaustive]
pub struct Swept {
    /// The name the source was added with.
    pub source: String,
    /// Rows it took, also those before an error. A claim that was stopped by the time limit is not counted, although
    /// its commit may have arrived.
    pub claimed: u64,
    /// It took as many as it may in one sweep: the next one goes on.
    pub more: bool,
    /// Why it stopped early.
    pub error: Option<JobError>,
}

impl Default for DueSweep {
    fn default() -> Self {
        Self::new()
    }
}

impl DueSweep {
    /// No sources yet; 100 rows per claim, and at most 5 claims and 20 seconds per source and sweep.
    #[must_use]
    pub fn new() -> Self {
        Self {
            sources: Vec::new(),
            limit: 100,
            rounds: 5,
            time_limit: Duration::from_secs(20),
        }
    }

    /// Adds a source. The name is for the log and for [`Swept`].
    ///
    /// The sources run side by side, so none waits for another; each may hold a connection meanwhile. `claim` is called
    /// again while it takes `limit` rows.
    #[must_use]
    pub fn source<F, Fut>(mut self, name: impl Into<String>, claim: F) -> Self
    where
        F: Fn(i64) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<u64, JobError>> + Send + 'static,
    {
        let claim: Claim = Arc::new(move |limit| Box::pin(claim(limit)));
        self.sources.push((name.into(), claim));
        self
    }

    /// Most rows per claim; 0 counts as 1.
    #[must_use]
    pub fn limit(mut self, rows: u32) -> Self {
        self.limit = rows;
        self
    }

    /// Most claims per source and sweep; 0 counts as 1.
    #[must_use]
    pub fn rounds(mut self, claims: u32) -> Self {
        self.rounds = claims;
        self
    }

    /// Most time per source and sweep. A source that is not done by then is stopped and counts as failed; its open
    /// transaction is rolled back. The database does not learn of it while a statement runs: that one goes on, and keeps
    /// its connection, until it ends. So give the pool [timeouts](kit_db::SessionTimeouts) for statements and locks that
    /// are shorter than this, or a source that waits for a lock takes one more connection with every sweep.
    ///
    /// A sweep lasts as long as its slowest source: keep this below the time between two ticks,
    /// or one source that hangs makes all of them late.
    #[must_use]
    pub fn time_limit(mut self, limit: Duration) -> Self {
        self.time_limit = limit;
        self
    }

    /// One sweep over all sources; the result is in the order they were added. An error or a panic of a source ends that
    /// source only, and is logged. If the future is dropped, the sources stop too.
    pub async fn run_once(&self) -> Vec<Swept> {
        let mut running = JoinSet::new();
        for (at, (source, claim)) in self.sources.iter().enumerate() {
            let batches = Batches::new(self.limit, self.rounds);
            let (source, claim) = (source.clone(), Arc::clone(claim));
            running.spawn(one_source(at, source, claim, batches, self.time_limit));
        }
        let mut done = running.join_all().await;
        done.sort_by_key(|(at, _)| *at);
        done.into_iter().map(|(_, swept)| swept).collect()
    }

    /// Registers the sweep as the handler of `kind`. The job succeeds also when a source fails: the next tick is its
    /// retry.
    #[must_use]
    pub fn register(self, kind: impl Into<String>, worker: Worker) -> Worker {
        let sweep = Arc::new(self);
        worker.register(kind, move |_, _| {
            let sweep = Arc::clone(&sweep);
            async move {
                sweep.run_once().await;
                Ok(())
            }
        })
    }
}

async fn one_source(
    at: usize,
    source: String,
    claim: Claim,
    batches: Batches,
    time_limit: Duration,
) -> (usize, Swept) {
    let claimed = AtomicU64::new(0);
    let work = batches.run(|limit| {
        let (claim, claimed) = (Arc::clone(&claim), &claimed);
        async move {
            // In a task, which turns a panic into an error; the set stops it when the sweep is dropped.
            let mut round = JoinSet::new();
            round.spawn(async move { claim(limit).await });
            let n = match round.join_next().await {
                Some(Ok(result)) => result?,
                Some(Err(_)) | None => return Err(JobError::fatal("the source panicked")),
            };
            claimed.fetch_add(n, Ordering::Relaxed);
            Ok(n)
        }
    });
    let done = tokio::time::timeout(time_limit, work)
        .await
        .unwrap_or_else(|_| Err(JobError::retry("the source took too long")));
    let (more, error) = match done {
        Ok(done) => (done.more, None),
        Err(e) => {
            tracing::error!(source, error = %e, "a source of the due sweep failed; the next sweep tries it again");
            (false, Some(e))
        }
    };
    let swept = Swept {
        source,
        claimed: claimed.into_inner(),
        more,
        error,
    };
    (at, swept)
}
