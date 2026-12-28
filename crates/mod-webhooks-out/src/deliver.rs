//! Sending: one job for each endpoint, which works off what is due there.

use std::fmt;
use std::time::{Duration, Instant};

use kit_db::Uuid;
use kit_jobs::{Job, JobCtx, JobError, Worker, enqueue, enqueue_many};
use sqlx::{PgConnection, PgPool};
use tokio::time::timeout;

use crate::consumer::{FAN_OUT_JOB, fan_out, fan_out_job};
use crate::core::{
    MAX_ATTEMPTS, RETRIES, Scheme, Secrets, excerpt, pause, signed_headers, turns_down,
};
use crate::{QUEUE, WebhooksOut};

/// The kind of the job that sends what is due for one endpoint.
pub const DELIVER_JOB: &str = "webhooks_out.deliver";

/// How long one attempt may take, whatever the transport allows.
pub const ATTEMPT_LIMIT: Duration = Duration::from_secs(20);

/// How long one job works for an endpoint before others get its place.
const RUN_LIMIT: Duration = Duration::from_secs(40);

/// Days without any success after which an endpoint is switched off, once a delivery has used all its attempts or there were
/// [`MANY`] failures.
const FAILING_DAYS: i32 = 3;

/// Where so much waits that no delivery ever comes to its last attempt, this many failures say the same. With the longest
/// pauses they take less than a day; an endpoint with few events does not come so far.
const MANY: i32 = 100;

/// The number of the last attempt.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "it is 9"
)]
pub(crate) const LAST_ATTEMPT: i32 = MAX_ATTEMPTS as i32;

/// Endpoints, and events, for which one sweep enqueues jobs.
const SWEEP: i64 = 1_000;

/// Deliveries that are given up or deleted with one statement.
const BATCH: i64 = 1_000;

/// An answer that takes this long keeps others waiting.
const SLOW: Duration = Duration::from_secs(5);

/// Behind the jobs of endpoints that answer soon.
const LAST: i16 = 200;

/// The job that sends what is due for an endpoint. At most one runs, and one that comes meanwhile runs after it.
///
/// Those of endpoints that failed or were slow last time go `behind` the others.
pub(crate) fn deliver_job(endpoint: Uuid, behind: bool) -> Job {
    let job = Job::new(DELIVER_JOB, endpoint.to_string().into())
        .queue(QUEUE)
        .coalesce(format!("{DELIVER_JOB}:{endpoint}"));
    if behind { job.priority(LAST) } else { job }
}

/// How an attempt went.
#[derive(Clone, PartialEq, Eq)]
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

/// Without the answer, which can say anything.
impl fmt::Debug for Attempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Attempt")
            .field("http_status", &self.http_status)
            .field("error", &self.error)
            .field("duration", &self.duration)
            .finish_non_exhaustive()
    }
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

    fn slow(&self) -> bool {
        self.duration >= SLOW
    }

    /// Whether it says something about this message only, and soon.
    fn turned_down(&self) -> bool {
        self.http_status.is_some_and(turns_down) && !self.slow()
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
    generation: i32,
    off: bool,
    paused: bool,
    behind: bool,
    now: i64,
}

macro_rules! target {
    ($where:literal) => {
        concat!(
            "SELECT id, url, scheme, secret, CASE WHEN previous_until > now() THEN previous_secret END AS previous_secret,
                    generation, off_reason IS NOT NULL AS off, COALESCE(paused_until > now(), false) AS paused,
                    failures > 0 OR slow AS behind, extract(epoch FROM clock_timestamp())::bigint AS now
               FROM webhooks_out.endpoints WHERE ",
            $where
        )
    };
}
pub(crate) use target;

#[derive(sqlx::FromRow)]
struct Claimed {
    id: Uuid,
    lost: bool,
    attempts: i32,
    message_id: Uuid,
    body: String,
}

impl WebhooksOut {
    /// Registers the jobs of the module, which are on the queue [`QUEUE`].
    ///
    /// Give the queue a worker of its own with many places: a receiver that does not answer takes one for up to a minute at
    /// first, and for twenty seconds after each pause.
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

    /// Enqueues jobs for the endpoints for which something is due, and for events whose job came to nothing. Returns how
    /// many were new. A source for a `kit_jobs::DueSweep`, every 30 seconds: without it no failed attempt is made again.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn sweep_due(&self, pool: &PgPool) -> Result<u64, sqlx::Error> {
        // Looks at the first delivery of each generation of an endpoint only, however many wait. Those of an endpoint that
        // is deleted wait for their deletion.
        let due: Vec<(Uuid, bool)> = sqlx::query_as(
            "WITH RECURSIVE waiting (endpoint_id, generation, next_at) AS (
                 (SELECT endpoint_id, generation, next_at FROM webhooks_out.deliveries WHERE status = 'pending'
                   ORDER BY endpoint_id, generation, next_at LIMIT 1)
                 UNION ALL
                 SELECT next.endpoint_id, next.generation, next.next_at FROM waiting w
                  CROSS JOIN LATERAL (SELECT d.endpoint_id, d.generation, d.next_at FROM webhooks_out.deliveries d
                                       WHERE d.status = 'pending'
                                         AND (d.endpoint_id, d.generation) > (w.endpoint_id, w.generation)
                                       ORDER BY d.endpoint_id, d.generation, d.next_at LIMIT 1) next)
             SELECT w.endpoint_id, COALESCE(bool_or(e.failures > 0 OR e.slow), false) FROM waiting w
               LEFT JOIN webhooks_out.endpoints e ON e.id = w.endpoint_id
              WHERE w.next_at <= now() AND (e.paused_until IS NULL OR e.paused_until <= now())
              GROUP BY w.endpoint_id ORDER BY min(w.next_at) LIMIT $1",
        )
        .bind(SWEEP)
        .fetch_all(pool)
        .await?;
        let left: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM webhooks_out.messages
              WHERE fanned_out_at IS NULL AND created_at <= now() - interval '5 minutes' ORDER BY created_at LIMIT $1",
        )
        .bind(SWEEP)
        .fetch_all(pool)
        .await?;
        let mut jobs: Vec<Job> = left.into_iter().map(fan_out_job).collect();
        let sending = due.into_iter();
        jobs.extend(sending.map(|(endpoint, behind)| deliver_job(endpoint, behind)));
        enqueue_many(pool, &jobs).await
    }

    /// Sends what is due for an endpoint, one after the other.
    async fn deliver(&self, ctx: &JobCtx, endpoint: Uuid) -> Result<(), sqlx::Error> {
        let (pool, start) = (&ctx.pool, Instant::now());
        let mut generation = None;
        loop {
            let target: Option<Target> = sqlx::query_as(target!("id = $1"))
                .bind(endpoint)
                .fetch_optional(pool)
                .await?;
            let Some(target) = target else {
                return delete_log(pool, endpoint).await;
            };
            if generation.replace(target.generation) != Some(target.generation) {
                give_up(pool, &target).await?;
            }
            if target.off || target.paused {
                return Ok(());
            }
            if start.elapsed() > RUN_LIMIT || ctx.shutdown.is_cancelled() {
                // Runs again after this one, behind others that wait.
                enqueue(pool, deliver_job(endpoint, target.behind)).await?;
                return Ok(());
            }
            let Some(claimed) = claim(pool, &target).await? else {
                return Ok(());
            };
            if claimed.lost {
                continue;
            }
            let attempt = self
                .attempt(&target, claimed.message_id, &claimed.body)
                .await;
            finish(pool, &target, &claimed, &attempt).await?;
        }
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
/// process that dies loses nothing and sends nothing forever. One whose last attempt never came back ends here.
async fn claim(pool: &PgPool, target: &Target) -> Result<Option<Claimed>, sqlx::Error> {
    sqlx::query_as(
        "UPDATE webhooks_out.deliveries d
            SET attempts = LEAST(d.attempts + 1, $4),
                next_at = now() + make_interval(secs => COALESCE(($3::float8[])[d.attempts + 1], 0)),
                status = CASE WHEN d.attempts < $4 THEN d.status ELSE 'dead' END,
                error = CASE WHEN d.attempts < $4 THEN d.error ELSE 'interrupted' END,
                finished_at = CASE WHEN d.attempts < $4 THEN NULL ELSE now() END
           FROM webhooks_out.messages m
          WHERE m.id = d.message_id
            AND d.id = (SELECT id FROM webhooks_out.deliveries
                         WHERE endpoint_id = $1 AND generation = $2 AND status = 'pending' AND next_at <= now()
                         ORDER BY next_at, id LIMIT 1 FOR UPDATE SKIP LOCKED)
         RETURNING d.id, d.status = 'dead' AS lost, d.attempts, d.message_id, m.body",
    )
    .bind(target.id)
    .bind(target.generation)
    .bind(waits())
    .bind(LAST_ATTEMPT)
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

/// Writes down how an attempt went.
async fn finish(
    pool: &PgPool,
    target: &Target,
    claimed: &Claimed,
    attempt: &Attempt,
) -> Result<(), sqlx::Error> {
    let last = claimed.attempts >= LAST_ATTEMPT;
    let mut tx = pool.begin().await?;
    // The endpoint first, as everybody who changes both.
    let status = if attempt.arrived() {
        works(&mut tx, target, attempt.slow()).await?;
        "delivered"
    } else {
        let gone = fails(&mut tx, target, last, attempt).await?;
        if last || gone { "dead" } else { "pending" }
    };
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

/// Something arrived: the failures before it are forgotten. Mostly there are none and nothing is written.
async fn works(conn: &mut PgConnection, target: &Target, slow: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE webhooks_out.endpoints SET failing_since = NULL, failures = 0, paused_until = NULL, slow = $4
          WHERE id = $1 AND (failing_since IS NOT NULL OR slow <> $4) AND url = $2 AND generation = $3",
    )
    .bind(target.id)
    .bind(&target.url)
    .bind(target.generation)
    .bind(slow)
    .execute(conn)
    .await?;
    Ok(())
}

/// Counts a failure, and gives the endpoint a pause or switches it off. Returns whether the receiver is gone.
///
/// One that turns down a single message works, so that brings no pause. But when nothing else arrives for days either, it
/// is switched off as well.
///
/// What was sent to an address that has changed meanwhile, or before the endpoint was switched off, says nothing about how
/// it is now.
async fn fails(
    conn: &mut PgConnection,
    target: &Target,
    last: bool,
    attempt: &Attempt,
) -> Result<bool, sqlx::Error> {
    let state: Option<(i32, bool)> = sqlx::query_as(
        "SELECT failures, COALESCE(failing_since <= now() - make_interval(days => $4), false)
           FROM webhooks_out.endpoints WHERE id = $1 AND url = $2 AND generation = $3 FOR NO KEY UPDATE",
    )
    .bind(target.id)
    .bind(&target.url)
    .bind(target.generation)
    .bind(FAILING_DAYS)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((before, long)) = state else {
        return Ok(false);
    };
    let (gone, counts) = (attempt.gone(), !attempt.turned_down());
    let failures = before.saturating_add(counts.into());
    let off = if gone {
        Some("gone")
    } else if long && (last || failures >= MANY) {
        Some("failing")
    } else {
        None
    };
    let pause = pause(failures.unsigned_abs()).filter(|_| counts);
    sqlx::query(
        "UPDATE webhooks_out.endpoints
            SET failures = $2, failing_since = COALESCE(failing_since, now()),
                paused_until = now() + make_interval(secs => $3), off_reason = $4,
                generation = generation + CASE WHEN $4 IS NULL THEN 0 ELSE 1 END
          WHERE id = $1",
    )
    .bind(target.id)
    .bind(failures)
    .bind(pause.map(|pause| pause.as_secs_f64()))
    .bind(off)
    .execute(conn)
    .await?;
    Ok(gone)
}

/// Ends all that waits from before the endpoint was last switched off. What somebody else has locked is left for the next
/// sweep: whoever deletes events holds theirs and waits for ours.
async fn give_up(pool: &PgPool, target: &Target) -> Result<(), sqlx::Error> {
    loop {
        let done = sqlx::query(
            "UPDATE webhooks_out.deliveries SET status = 'dead', error = 'endpoint_off', finished_at = now()
              WHERE id = ANY (ARRAY(SELECT id FROM webhooks_out.deliveries
                                     WHERE endpoint_id = $1 AND generation < $2 AND status = 'pending'
                                     ORDER BY generation, next_at, id LIMIT $3 FOR UPDATE SKIP LOCKED))
                AND generation < $2 AND status = 'pending'",
        )
        .bind(target.id)
        .bind(target.generation)
        .bind(BATCH)
        .execute(pool)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(());
        }
    }
}

/// Deletes the deliveries of an endpoint that is deleted. What somebody else has locked goes with its event at the latest.
async fn delete_log(pool: &PgPool, endpoint: Uuid) -> Result<(), sqlx::Error> {
    loop {
        let done = sqlx::query(
            "DELETE FROM webhooks_out.deliveries WHERE id = ANY (ARRAY(
                 SELECT id FROM webhooks_out.deliveries WHERE endpoint_id = $1
                  ORDER BY id LIMIT $2 FOR UPDATE SKIP LOCKED))",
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
