//! What was sent and how it went, for the people who look after an endpoint.

use std::fmt;
use std::time::Duration;

use chrono::{DateTime, Utc};
use kit_db::{Uuid, new_id, ratelimit};
use kit_jobs::enqueue;
use kit_tenant::ScopeId;
use serde_json::json;
use sqlx::{Acquire, PgConnection, PgPool};

use crate::deliver::{Attempt, LAST_ATTEMPT, Target, deliver_job, target};
use crate::{WebhookError, WebhooksOut, core};

/// Most deliveries of one page.
pub const MAX_PAGE: i64 = 100;

/// Days for which deliveries and what they told are kept.
pub const KEEP_DAYS: i32 = 30;

/// The kind of event of a test message.
pub const TEST_KIND: &str = "webhook.test";

/// Test messages of a workspace in a minute.
const TESTS: u32 = 10;

/// Deliveries that a workspace can ask for again in a minute.
const REPEATS: u32 = 60;

const MINUTE: Duration = Duration::from_mins(1);

const RATE_LIMITS: &str = "webhooks_out.rate_limits";

/// Counts something that a person of the workspace asks for. By workspace, for an endpoint is quickly made anew.
async fn limit(
    conn: &mut PgConnection,
    scope: ScopeId,
    what: &str,
    most: u32,
) -> Result<(), WebhookError> {
    let key = format!("{what}:{}", scope.as_uuid());
    let hit = ratelimit::hit(conn, RATE_LIMITS, &key, MINUTE, most).await?;
    if hit.allowed {
        return Ok(());
    }
    Err(WebhookError::TooOften {
        retry_after: hit.retry_after.as_secs(),
    })
}

/// How far a delivery is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum DeliveryStatus {
    /// It is sent soon, or again.
    Pending,
    /// The receiver has it.
    Delivered,
    /// Nobody tries any more.
    Dead,
}

impl DeliveryStatus {
    /// Its name for an API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivered => "delivered",
            Self::Dead => "dead",
        }
    }
}

/// One event for one endpoint.
#[derive(Clone, PartialEq, sqlx::FromRow)]
#[non_exhaustive]
pub struct Delivery {
    /// Its id.
    pub id: Uuid,
    /// The endpoint.
    pub endpoint_id: Uuid,
    /// The event, whose id the receiver got.
    pub event_id: Uuid,
    /// The kind of the event.
    pub kind: String,
    /// How far it is.
    pub status: DeliveryStatus,
    /// Attempts so far.
    pub attempts: i32,
    /// When the next one is; `None` when there is none.
    pub next_at: Option<DateTime<Utc>>,
    /// The status of the last answer.
    pub http_status: Option<i32>,
    /// Why the last attempt failed, as [`Attempt::error`] says, or `interrupted` or `endpoint_off`.
    pub error: Option<String>,
    /// The start of the last answer.
    pub response: Option<String>,
    /// How long the last attempt took, in milliseconds.
    pub duration_ms: Option<i32>,
    /// When the event was written.
    pub created_at: DateTime<Utc>,
    /// When it arrived or was given up.
    pub finished_at: Option<DateTime<Utc>>,
}

/// Without the answer, which can say anything.
impl fmt::Debug for Delivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Delivery")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("status", &self.status)
            .field("attempts", &self.attempts)
            .field("http_status", &self.http_status)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl WebhooksOut {
    /// The deliveries of an endpoint, the newest first: `limit` of them, 1 to [`MAX_PAGE`], older than `before`.
    ///
    /// # Errors
    ///
    /// [`WebhookError::EndpointNotFound`], or a database error.
    pub async fn deliveries(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        endpoint: Uuid,
        status: Option<DeliveryStatus>,
        before: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<Delivery>, WebhookError> {
        self.get(conn, scope, endpoint).await?;
        // Two statements, so that each has its index.
        let page = if let Some(status) = status {
            sqlx::query_as(
                "SELECT d.id, d.endpoint_id, d.message_id AS event_id, m.kind, d.status, d.attempts,
                        CASE WHEN d.status = 'pending' THEN d.next_at END AS next_at, d.http_status, d.error,
                        d.response, d.duration_ms, m.created_at, d.finished_at
                   FROM webhooks_out.deliveries d JOIN webhooks_out.messages m ON m.id = d.message_id
                  WHERE d.endpoint_id = $1 AND d.id < $2 AND d.status = $4 ORDER BY d.id DESC LIMIT $3",
            )
            .bind(endpoint)
            .bind(before.unwrap_or(Uuid::max()))
            .bind(limit.clamp(1, MAX_PAGE))
            .bind(status.as_str())
            .fetch_all(conn)
            .await?
        } else {
            sqlx::query_as(
                "SELECT d.id, d.endpoint_id, d.message_id AS event_id, m.kind, d.status, d.attempts,
                        CASE WHEN d.status = 'pending' THEN d.next_at END AS next_at, d.http_status, d.error,
                        d.response, d.duration_ms, m.created_at, d.finished_at
                   FROM webhooks_out.deliveries d JOIN webhooks_out.messages m ON m.id = d.message_id
                  WHERE d.endpoint_id = $1 AND d.id < $2 ORDER BY d.id DESC LIMIT $3",
            )
            .bind(endpoint)
            .bind(before.unwrap_or(Uuid::max()))
            .bind(limit.clamp(1, MAX_PAGE))
            .fetch_all(conn)
            .await?
        };
        Ok(page)
    }

    /// Sends a delivery that failed again, as soon as others that are due have gone. One that has no attempts left gets all
    /// of them once more. A pause of the endpoint ends.
    ///
    /// # Errors
    ///
    /// - [`WebhookError::DeliveryNotFound`]
    /// - [`WebhookError::NotRetryable`]: it arrived, or was not tried yet.
    /// - [`WebhookError::EndpointOff`]
    /// - [`WebhookError::TooOften`]
    /// - A database error.
    pub async fn retry(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        delivery: Uuid,
    ) -> Result<(), WebhookError> {
        limit(conn, scope, "retry", REPEATS).await?;
        // All or nothing: a refusal leaves the pause as it is.
        let mut tx = conn.begin().await?;
        // The endpoint first, as everybody who changes both.
        let (endpoint, generation, off): (Uuid, i32, bool) = sqlx::query_as(
            "UPDATE webhooks_out.endpoints SET paused_until = NULL
              WHERE scope_id = $2 AND id = (SELECT endpoint_id FROM webhooks_out.deliveries WHERE id = $1)
              RETURNING id, generation, off_reason IS NOT NULL",
        )
        .bind(delivery)
        .bind(scope.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(WebhookError::DeliveryNotFound)?;
        if off {
            return Err(WebhookError::EndpointOff);
        }
        let again = sqlx::query(
            "UPDATE webhooks_out.deliveries
                SET attempts = CASE WHEN status = 'dead' OR attempts >= $3 THEN 0 ELSE attempts END,
                    status = 'pending', generation = $2, next_at = now(), finished_at = NULL
              WHERE id = $1 AND (status = 'dead' OR status = 'pending' AND attempts > 0 AND error IS NOT NULL)",
        )
        .bind(delivery)
        .bind(generation)
        .bind(LAST_ATTEMPT)
        .execute(&mut *tx)
        .await?;
        if again.rows_affected() == 0 {
            return Err(WebhookError::NotRetryable);
        }
        enqueue(&mut *tx, deliver_job(endpoint, false)).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Sends an endpoint a message of the kind [`TEST_KIND`] and waits for the answer, also when it is switched off.
    /// Nothing of it is stored and nothing sent again.
    ///
    /// # Errors
    ///
    /// [`WebhookError::EndpointNotFound`], [`WebhookError::TooOften`], or a database error. What the receiver says is
    /// no error.
    pub async fn test(
        &self,
        pool: &PgPool,
        scope: ScopeId,
        endpoint: Uuid,
    ) -> Result<Attempt, WebhookError> {
        let mut conn = pool.acquire().await?;
        let found: Option<Target> = sqlx::query_as(target!("id = $1 AND scope_id = $2"))
            .bind(endpoint)
            .bind(scope.as_uuid())
            .fetch_optional(&mut *conn)
            .await?;
        let target = found.ok_or(WebhookError::EndpointNotFound)?;
        limit(&mut conn, scope, "test", TESTS).await?;
        let now: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&mut *conn)
            .await?;
        // The receiver can take its time.
        drop(conn);
        let id = new_id();
        let body = core::body(id, TEST_KIND, now, &json!({"endpointId": endpoint}));
        Ok(self.attempt(&target, id, &body).await)
    }

    /// Deletes at most `limit` events that are older than [`KEEP_DAYS`], with their deliveries, and as many secrets that no
    /// longer count after a rotation, and old counters. Returns how many events and secrets there were. A source for a
    /// `kit_jobs::DueSweep`, every hour.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn prune(&self, pool: &PgPool, limit: i64) -> Result<u64, sqlx::Error> {
        let gone = sqlx::query(
            "DELETE FROM webhooks_out.messages WHERE id = ANY (ARRAY(
                 SELECT id FROM webhooks_out.messages WHERE created_at <= now() - make_interval(days => $1)
                  ORDER BY created_at LIMIT $2 FOR UPDATE SKIP LOCKED))",
        )
        .bind(KEEP_DAYS)
        .bind(limit)
        .execute(pool)
        .await?;
        let secrets = sqlx::query(
            "UPDATE webhooks_out.endpoints SET previous_secret = NULL, previous_until = NULL WHERE id = ANY (ARRAY(
                 SELECT id FROM webhooks_out.endpoints WHERE previous_until <= now()
                  ORDER BY previous_until LIMIT $1 FOR UPDATE SKIP LOCKED))",
        )
        .bind(limit)
        .execute(pool)
        .await?;
        ratelimit::prune(pool, RATE_LIMITS, MINUTE).await?;
        Ok(gone.rows_affected() + secrets.rows_affected())
    }

    /// Deletes what was told about a subject, or waits to be, for when its data must go. Returns how many events there
    /// were. What a receiver got already is there.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn forget(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        subject: Uuid,
    ) -> Result<u64, sqlx::Error> {
        let gone = sqlx::query(
            "DELETE FROM webhooks_out.messages WHERE scope_id = $1 AND subject_id = $2",
        )
        .bind(scope.as_uuid())
        .bind(subject)
        .execute(conn)
        .await?;
        Ok(gone.rows_affected())
    }

    /// Deletes the endpoints of a workspace that goes, and at most `limit` of its events. Returns how many events there
    /// were: call it until that is 0.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn delete_scope(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        limit: i64,
    ) -> Result<u64, sqlx::Error> {
        let gone = sqlx::query(
            "DELETE FROM webhooks_out.messages WHERE id = ANY (ARRAY(
                 SELECT id FROM webhooks_out.messages WHERE scope_id = $1 LIMIT $2))",
        )
        .bind(scope.as_uuid())
        .bind(limit)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if gone == 0 {
            // Last, when nothing hangs on them.
            sqlx::query("DELETE FROM webhooks_out.endpoints WHERE scope_id = $1")
                .bind(scope.as_uuid())
                .execute(conn)
                .await?;
        }
        Ok(gone)
    }
}
