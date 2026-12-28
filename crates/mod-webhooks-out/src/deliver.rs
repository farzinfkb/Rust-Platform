//! Sending: one job for each endpoint, which works off what is due there.

use std::time::{Duration, Instant};

use kit_db::Uuid;
use kit_jobs::{Job, JobCtx, JobError, Worker, enqueue, enqueue_many};
use sqlx::PgPool;
use tokio::time::timeout;

use crate::consumer::{FAN_OUT_JOB, fan_out};
use crate::core::{MAX_ATTEMPTS, RETRIES, Scheme, Secrets, excerpt, signed_headers};
use crate::{QUEUE, WebhooksOut};

/// The kind of the job that sends what is due for one endpoint.
pub const DELIVER_JOB: &str = "webhooks_out.deliver";

/// How long one attempt may take, whatever the transport allows.
pub const ATTEMPT_LIMIT: Duration = Duration::from_secs(20);

/// How long one job works for an endpoint before others get its place.
const RUN_LIMIT: Duration = Duration::from_secs(40);

/// Failures in a row after which a job leaves the rest for later.
const PATIENCE: u32 = 3;

/// Days without any success after which an endpoint is switched off, once a delivery has used all its attempts.
const FAILING_DAYS: i32 = 3;

/// Endpoints for which one sweep enqueues jobs.
const SWEEP: i64 = 1_000;

/// Deliveries that are given up with one statement.
const BATCH: i64 = 1_000;

/// The job that sends what is due for an endpoint. At most one runs, and one that comes meanwhile runs after it.
pub(crate) fn deliver_job(endpoint: Uuid) -> Job {
    Job::new(DELIVER_JOB, endpoint.to_string().into())
        .queue(QUEUE)
        .coalesce(format!("{DELIVER_JOB}:{endpoint}"))
}

/// How an attempt went.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Attempt {
    /// The status of the answer, if there was one.
    pub http_status: Option<u16>,
    /// Why it failed, as a stable name: that of the transport, or `http_status`, `timeout`, `secret_unreadable`.
    /// `None` when it arrived.
    pub error: Option<&'static str>,
    /// The start of the answer.
    pub response: Option<String>,
    /// How long it took.
    pub duration: Duration,
}

impl Attempt {
    /// Whether the receiver has it: it answered with a status of 200 to 299.
    #[must_use]
    pub fn arrived(&self) -> bool {
        self.error.is_none()
    }

    /// Whether the receiver says that it wants nothing more, ever.
    fn gone(&self) -> bool {
        self.http_status == Some(410)
    }
}

/// Where to send, as it is now.
#[derive(sqlx::FromRow)]
pub(crate) struct Target {
    id: Uuid,
    url: String,
    #[sqlx(try_from = "String")]
    scheme: Scheme,
    secret: Vec<u8>,
    previous_secret: Option<Vec<u8>>,
    pub(crate) off: bool,
    now: i64,
}

macro_rules! target {
    ($where:literal) => {
        concat!(
            "SELECT id, url, scheme, secret, CASE WHEN previous_until > now() THEN previous_secret END AS previous_secret,
                    off_reason IS NOT NULL AS off, extract(epoch FROM clock_timestamp())::bigint AS now
               FROM webhooks_out.endpoints WHERE ",
            $where
        )
    };
}
pub(crate) use target;

#[derive(sqlx::FromRow)]
struct Claimed {
    id: Uuid,
    attempts: i32,
    message_id: Uuid,
    body: String,
}

impl WebhooksOut {
    /// Registers the jobs of the module, which are on the queue [`QUEUE`].
    ///
    /// Give the queue a worker of its own: a receiver that does not answer takes a place for up to a minute at a time.
    #[must_use]
    pub fn register(&self, worker: Worker) -> Worker {
        let this = self.clone();
        worker
            .register(FAN_OUT_JOB, |ctx: JobCtx, payload| async move {
                let message = serde_json::from_value(payload)
                    .map_err(|_| JobError::fatal("the payload is no id"))?;
                Ok(fan_out(&ctx.pool, message).await?)
            })
            .register(DELIVER_JOB, move |ctx: JobCtx, payload| {
                let this = this.clone();
                async move {
                    let endpoint: Uuid = serde_json::from_value(payload)
                        .map_err(|_| JobError::fatal("the payload is no id"))?;
                    Ok(this.deliver(&ctx, endpoint).await?)
                }
            })
    }

    /// Enqueues jobs for the endpoints for which something is due. Returns how many were new. A source for a
    /// `kit_jobs::DueSweep`, every 30 seconds: without it no failed attempt is made again.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn sweep_due(&self, pool: &PgPool) -> Result<u64, sqlx::Error> {
        // Looks at the first delivery of each endpoint only, however many wait.
        let due: Vec<Uuid> = sqlx::query_scalar(
            "WITH RECURSIVE waiting (endpoint_id, next_at) AS (
                 (SELECT endpoint_id, next_at FROM webhooks_out.deliveries WHERE status = 'pending'
                   ORDER BY endpoint_id, next_at LIMIT 1)
                 UNION ALL
                 SELECT next.endpoint_id, next.next_at FROM waiting w
                  CROSS JOIN LATERAL (SELECT d.endpoint_id, d.next_at FROM webhooks_out.deliveries d
                                       WHERE d.status = 'pending' AND d.endpoint_id > w.endpoint_id
                                       ORDER BY d.endpoint_id, d.next_at LIMIT 1) next)
             SELECT endpoint_id FROM waiting WHERE next_at <= now() ORDER BY next_at LIMIT $1",
        )
        .bind(SWEEP)
        .fetch_all(pool)
        .await?;
        let jobs: Vec<Job> = due.into_iter().map(deliver_job).collect();
        enqueue_many(pool, &jobs).await
    }

    /// Sends what is due for an endpoint, one after the other.
    async fn deliver(&self, ctx: &JobCtx, endpoint: Uuid) -> Result<(), sqlx::Error> {
        let (pool, start) = (&ctx.pool, Instant::now());
        let mut failures = 0;
        give_up_lost(pool, endpoint).await?;
        while failures < PATIENCE {
            if start.elapsed() > RUN_LIMIT || ctx.shutdown.is_cancelled() {
                // Runs again after this one, behind others that wait.
                enqueue(pool, deliver_job(endpoint)).await?;
                break;
            }
            let target: Option<Target> = sqlx::query_as(target!("id = $1"))
                .bind(endpoint)
                .fetch_optional(pool)
                .await?;
            let Some(target) = target else { break };
            if target.off {
                give_up(pool, endpoint).await?;
                break;
            }
            let Some(claimed) = claim(pool, endpoint).await? else {
                break;
            };
            let attempt = self
                .attempt(&target, claimed.message_id, &claimed.body)
                .await;
            failures = if attempt.arrived() { 0 } else { failures + 1 };
            finish(pool, endpoint, &claimed, &attempt).await?;
        }
        Ok(())
    }

    /// Makes one request and tells how it went.
    pub(crate) async fn attempt(&self, target: &Target, id: Uuid, body: &str) -> Attempt {
        let start = Instant::now();
        let failed = |error| Attempt {
            http_status: None,
            error: Some(error),
            response: None,
            duration: start.elapsed(),
        };
        let open = |sealed: &[u8]| self.vault.open(target.id, sealed);
        // An old secret that does not open any more is no reason to be silent.
        let secrets = open(&target.secret).map(|current| Secrets {
            current,
            previous: target.previous_secret.as_deref().and_then(open),
        });
        let headers = secrets.and_then(|secrets| {
            signed_headers(
                target.scheme,
                &self.headers,
                &secrets,
                id,
                target.now,
                body.as_bytes(),
            )
        });
        let Some(mut headers) = headers else {
            return failed("secret_unreadable");
        };
        headers.push(("content-type", "application/json".to_owned()));
        headers.push(("user-agent", self.user_agent.to_string()));
        let sent = self.transport.post(&target.url, &headers, body.to_owned());
        match timeout(ATTEMPT_LIMIT, sent).await {
            Err(_) => failed("timeout"),
            Ok(Err(why)) => failed(why),
            Ok(Ok(answer)) => Attempt {
                http_status: Some(answer.status),
                error: (!(200..300).contains(&answer.status)).then_some("http_status"),
                response: Some(excerpt(&answer.body)),
                duration: start.elapsed(),
            },
        }
    }
}

/// Takes the delivery that is due first. The attempt counts and the next one has its time before anything is sent: a
/// process that dies loses nothing and sends nothing forever.
async fn claim(pool: &PgPool, endpoint: Uuid) -> Result<Option<Claimed>, sqlx::Error> {
    sqlx::query_as(
        "UPDATE webhooks_out.deliveries d
            SET attempts = d.attempts + 1, next_at = now() + make_interval(secs => ($2::float8[])[d.attempts + 1])
           FROM webhooks_out.messages m
          WHERE m.id = d.message_id
            AND d.id = (SELECT id FROM webhooks_out.deliveries
                         WHERE endpoint_id = $1 AND status = 'pending' AND next_at <= now() AND attempts < cardinality($2)
                         ORDER BY next_at, id LIMIT 1 FOR UPDATE SKIP LOCKED)
         RETURNING d.id, d.attempts, d.message_id, m.body",
    )
    .bind(endpoint)
    .bind(waits())
    .fetch_optional(pool)
    .await
}

/// Seconds until the next attempt, for each. After the last one, how long until it counts as lost.
fn waits() -> Vec<f64> {
    let lost = Duration::from_mins(5);
    RETRIES
        .iter()
        .chain([&lost])
        .map(Duration::as_secs_f64)
        .collect()
}

async fn finish(
    pool: &PgPool,
    endpoint: Uuid,
    claimed: &Claimed,
    attempt: &Attempt,
) -> Result<(), sqlx::Error> {
    let last = usize::try_from(claimed.attempts).is_ok_and(|made| made >= MAX_ATTEMPTS);
    let status = if attempt.arrived() {
        "delivered"
    } else if last || attempt.gone() {
        "dead"
    } else {
        "pending"
    };
    let mut tx = pool.begin().await?;
    // The endpoint first, as everybody who changes both.
    sqlx::query(
        "UPDATE webhooks_out.endpoints
            SET failing_since = CASE WHEN NOT $2 THEN COALESCE(failing_since, now()) END,
                off_reason = CASE WHEN off_reason IS NOT NULL THEN off_reason
                                  WHEN $3 THEN 'gone'
                                  WHEN $4 AND failing_since <= now() - make_interval(days => $5) THEN 'failing' END
          WHERE id = $1 AND (failing_since IS NOT NULL OR NOT $2)",
    )
    .bind(endpoint)
    .bind(attempt.arrived())
    .bind(attempt.gone())
    .bind(status == "dead")
    .bind(FAILING_DAYS)
    .execute(&mut *tx)
    .await?;
    // Unless somebody asked for all attempts again meanwhile.
    sqlx::query(
        "UPDATE webhooks_out.deliveries
            SET status = $3, http_status = $4, error = $5, response = $6, duration_ms = $7,
                finished_at = CASE WHEN $3 <> 'pending' THEN now() END
          WHERE id = $1 AND attempts = $2 AND status = 'pending'",
    )
    .bind(claimed.id)
    .bind(claimed.attempts)
    .bind(status)
    .bind(attempt.http_status.map(i32::from))
    .bind(attempt.error)
    .bind(&attempt.response)
    .bind(i32::try_from(attempt.duration.as_millis()).unwrap_or(i32::MAX))
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Ends deliveries whose last attempt never came back.
async fn give_up_lost(pool: &PgPool, endpoint: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE webhooks_out.deliveries SET status = 'dead', error = 'interrupted', finished_at = now()
          WHERE endpoint_id = $1 AND status = 'pending' AND next_at <= now() AND attempts >= $2",
    )
    .bind(endpoint)
    .bind(i32::try_from(MAX_ATTEMPTS).unwrap_or(i32::MAX))
    .execute(pool)
    .await?;
    Ok(())
}

/// Ends all that waits for an endpoint that is switched off.
async fn give_up(pool: &PgPool, endpoint: Uuid) -> Result<(), sqlx::Error> {
    loop {
        let done = sqlx::query(
            "UPDATE webhooks_out.deliveries SET status = 'dead', error = 'endpoint_off', finished_at = now()
              WHERE id = ANY (ARRAY(SELECT id FROM webhooks_out.deliveries
                                     WHERE endpoint_id = $1 AND status = 'pending' ORDER BY next_at, id LIMIT $2))
                AND status = 'pending'
                AND EXISTS (SELECT FROM webhooks_out.endpoints WHERE id = $1 AND off_reason IS NOT NULL)",
        )
        .bind(endpoint)
        .bind(BATCH)
        .execute(pool)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(());
        }
    }
}
