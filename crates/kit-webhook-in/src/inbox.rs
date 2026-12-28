//! Handling what was stored, and what people do about the events that failed.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::{Redacted, Uuid, new_id};
use kit_jobs::{Job, JobCtx, JobError, Worker, enqueue, enqueue_many};
use kit_tenant::ScopeId;
use ports::PortError;
use serde_json::Value;
use sqlx::types::Json;
use sqlx::{PgConnection, PgPool};

use crate::intake::NewEvent;
use crate::store::{lost_job, new_job};

/// The kind of the job that handles one event.
pub const PROCESS_JOB: &str = "webhook_in.process";

/// Attempts before an event counts as failed.
pub const MAX_ATTEMPTS: u32 = 8;

/// How long a handler may say that it is [not ready](Handled::NotReady) for an event.
pub const UNREADY_FOR: Duration = Duration::from_secs(600);

/// Days after which an event is forgotten, whatever became of it. One that comes again later is a new one.
pub const KEEP_DAYS: i32 = 30;

/// Most failed events in one page.
pub const MAX_PAGE: u32 = 100;

/// The pause after the first failure. It doubles with each.
const FIRST_PAUSE: Duration = Duration::from_secs(3);

/// The shortest and the longest pause a handler can ask for.
const LATER: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(24 * 60 * 60)];

/// Longest text of an error that is kept, in characters.
const MAX_ERROR: usize = 500;

/// An event to handle.
#[derive(Clone)]
#[non_exhaustive]
pub struct RawEvent {
    /// Its id here.
    pub id: Uuid,
    /// The workspace.
    pub scope: ScopeId,
    /// The name of the subject in the address.
    pub subject: String,
    /// The id that the service gave it.
    pub external_id: String,
    /// What kind of event it is.
    pub kind: String,
    /// The event.
    pub payload: Value,
    /// When it came first.
    pub received_at: DateTime<Utc>,
}

impl RawEvent {
    /// One that nothing stored, to test a [`Handler`] with.
    #[must_use]
    pub fn new(
        scope: ScopeId,
        subject: impl Into<String>,
        event: NewEvent,
        received_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: new_id(),
            scope,
            subject: subject.into(),
            external_id: event.external_id,
            kind: event.kind,
            payload: event.payload,
            received_at,
        }
    }
}

/// Without the content, which is that of a customer.
impl fmt::Debug for RawEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawEvent")
            .field("id", &self.id)
            .field("scope", &self.scope)
            .field("subject", &self.subject)
            .field("external_id", &self.external_id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// What a handler did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Handled {
    /// The event is done with, also when there was nothing to do. Its content is deleted.
    Done,
    /// Something it needs is not there yet, such as a message it is about. It comes again soon, for up to
    /// [`UNREADY_FOR`]; then it has failed.
    NotReady,
    /// Not now, for instance while the workspace is suspended. It comes again after this time, at least a second and at most a
    /// day, as often as it takes, until it is forgotten after [`KEEP_DAYS`].
    Later(Duration),
}

/// Handles the events of one service.
#[async_trait]
pub trait Handler: Send + Sync {
    /// Handles an event. `conn` is in the transaction that marks it as done, and what is written with it is undone unless the
    /// answer is [`Handled::Done`]. So it happens once, however often the job runs.
    ///
    /// What goes elsewhere can happen again after a failure. It also holds the transaction open: for a slow call enqueue a job
    /// of your own with `conn`.
    ///
    /// Events of a subject are handled at the same time and in any order.
    ///
    /// `conn` has the rights of the worker's pool and no workspace set, as in any job. Give each statement the
    /// [scope](RawEvent::scope) of the event.
    ///
    /// # Errors
    ///
    /// Tried again, up to [`MAX_ATTEMPTS`] in all. The text is kept for the people who look at failed events, so it must not
    /// hold a secret.
    async fn handle(&self, conn: &mut PgConnection, event: &RawEvent)
    -> Result<Handled, PortError>;
}

/// An event that failed.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[non_exhaustive]
pub struct FailedEvent {
    /// Its id here.
    pub id: Uuid,
    /// The service.
    pub provider: String,
    /// The name of the subject in the address.
    pub subject: String,
    /// The id that the service gave it.
    pub external_id: String,
    /// What kind of event it is.
    pub kind: String,
    /// What its handler said last, or `not_ready`, `interrupted` when the process died each time, or `no_handler`.
    pub error: String,
    /// When it came first.
    pub received_at: DateTime<Utc>,
}

/// The stored events of all services. Cheap to clone.
#[derive(Clone, Default)]
pub struct Inbox {
    handlers: Arc<HashMap<&'static str, Arc<dyn Handler>>>,
}

impl fmt::Debug for Inbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.handlers.keys()).finish()
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    provider: String,
    scope_id: Uuid,
    subject: String,
    external_id: String,
    kind: String,
    payload: Json<Value>,
    created_at: DateTime<Utc>,
}

impl Inbox {
    /// Without handlers.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the handler for the events of a service, by the name its [`Intake`](crate::Intake) has.
    #[must_use]
    pub fn handler(mut self, provider: &'static str, handler: Arc<dyn Handler>) -> Self {
        let handlers = Arc::make_mut(&mut self.handlers);
        handlers.insert(provider, handler);
        self
    }

    /// Registers the job on a worker for [`QUEUE`](crate::QUEUE).
    #[must_use]
    pub fn register(&self, worker: Worker) -> Worker {
        let this = self.clone();
        worker.register(PROCESS_JOB, move |ctx: JobCtx, payload| {
            let this = this.clone();
            async move {
                let event = serde_json::from_value(payload)
                    .map_err(|_| JobError::fatal("the payload is no id"))?;
                if let Some(again) = this.process(&ctx.pool, event).await? {
                    // If another worker has the job by now, that one does it.
                    ctx.put_off(again).await?;
                }
                Ok(())
            }
        })
    }

    /// Enqueues jobs for events that are due for a minute and have none, because a process died. Takes at most `limit` and
    /// returns how many it took, also those whose job is only late. A source for a `kit_jobs::DueSweep`, every 30 seconds.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn sweep_due(&self, pool: &PgPool, limit: i64) -> Result<u64, sqlx::Error> {
        let mut tx = pool.begin().await?;
        // Their time moves on, or those whose jobs are late would keep the others from being seen.
        let due: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE webhook_in.events SET next_at = now() + interval '1 minute' WHERE id = ANY (ARRAY(
                 SELECT id FROM webhook_in.events WHERE state = 'waiting' AND next_at <= now() - interval '1 minute'
                  ORDER BY next_at LIMIT $1 FOR UPDATE SKIP LOCKED))
              RETURNING id",
        )
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        let jobs: Vec<Job> = due.iter().copied().map(lost_job).collect();
        enqueue_many(&mut *tx, &jobs).await?;
        tx.commit().await?;
        Ok(due.len() as u64)
    }

    /// Deletes at most `limit` events that are older than [`KEEP_DAYS`]. Returns how many there were. A source for a
    /// `kit_jobs::DueSweep`, every hour.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn prune(&self, pool: &PgPool, limit: i64) -> Result<u64, sqlx::Error> {
        let gone = sqlx::query(
            "DELETE FROM webhook_in.events WHERE id = ANY (ARRAY(
                 SELECT id FROM webhook_in.events WHERE created_at <= now() - make_interval(days => $1)
                  ORDER BY created_at LIMIT $2 FOR UPDATE SKIP LOCKED))",
        )
        .bind(KEEP_DAYS)
        .bind(limit)
        .execute(pool)
        .await?;
        Ok(gone.rows_affected())
    }

    /// The events of a workspace that failed, the newest first; those before `before`, the id of the last one of the page
    /// before. At most [`MAX_PAGE`].
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn failed(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        before: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<FailedEvent>, sqlx::Error> {
        sqlx::query_as(
            "SELECT id, provider, subject, external_id, kind, COALESCE(error, '') AS error, created_at AS received_at
               FROM webhook_in.events
              WHERE scope_id = $1 AND state = 'failed' AND id < COALESCE($2, 'ffffffff-ffff-ffff-ffff-ffffffffffff')
              ORDER BY id DESC LIMIT $3",
        )
        .bind(scope.as_uuid())
        .bind(before)
        .bind(i64::from(limit.min(MAX_PAGE)))
        .fetch_all(conn)
        .await
    }

    /// Tries a failed event again, with all its attempts. Returns whether the workspace has it.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn retry(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        event: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let found = sqlx::query(
            "UPDATE webhook_in.events
                SET state = 'waiting', attempts = 0, next_at = now(), unready_since = NULL, error = NULL
              WHERE id = $1 AND scope_id = $2 AND state = 'failed'",
        )
        .bind(event)
        .bind(scope.as_uuid())
        .execute(&mut *conn)
        .await?;
        if found.rows_affected() == 0 {
            return Ok(false);
        }
        enqueue(conn, new_job(event)).await?;
        Ok(true)
    }

    /// Has a failed event count as done and deletes its content. Returns whether the workspace has it.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn dismiss(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        event: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let found = sqlx::query(
            "UPDATE webhook_in.events SET state = 'done', payload = NULL, error = NULL
              WHERE id = $1 AND scope_id = $2 AND state = 'failed'",
        )
        .bind(event)
        .bind(scope.as_uuid())
        .execute(conn)
        .await?;
        Ok(found.rows_affected() > 0)
    }

    /// Deletes at most `limit` events of a subject, for when its connection is removed. Returns how many there were: call it
    /// until there are none.
    ///
    /// Each process may store events for ten seconds more, by what the [`Source`](crate::Source) said before. So first have it
    /// say that nobody has the name, and delete again later, for instance with a job after a minute.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn delete_subject(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        provider: &str,
        subject: &str,
        limit: i64,
    ) -> Result<u64, sqlx::Error> {
        let gone = sqlx::query(
            "DELETE FROM webhook_in.events WHERE id = ANY (ARRAY(
                 SELECT id FROM webhook_in.events WHERE scope_id = $1 AND provider = $2 AND subject = $3
                  ORDER BY external_id LIMIT $4 FOR UPDATE))",
        )
        .bind(scope.as_uuid())
        .bind(provider)
        .bind(subject)
        .bind(limit)
        .execute(conn)
        .await?;
        Ok(gone.rows_affected())
    }

    /// Deletes at most `limit` events of a workspace that is deleted. Returns how many there were: call it until there are
    /// none, and again later as for [`delete_subject`](Self::delete_subject).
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
            "DELETE FROM webhook_in.events WHERE id = ANY (ARRAY(
                 SELECT id FROM webhook_in.events WHERE scope_id = $1
                  ORDER BY provider, subject, external_id LIMIT $2 FOR UPDATE))",
        )
        .bind(scope.as_uuid())
        .bind(limit)
        .execute(conn)
        .await?;
        Ok(gone.rows_affected())
    }

    /// One attempt. Returns after what time the next one is due.
    async fn process(&self, pool: &PgPool, id: Uuid) -> Result<Option<Duration>, sqlx::Error> {
        // Counted before anything happens: an event that kills the process does not do so for ever.
        let attempt: Option<i32> = sqlx::query_scalar(
            "UPDATE webhook_in.events SET attempts = attempts + 1, next_at = now() + interval '5 minutes'
              WHERE id = $1 AND state = 'waiting' RETURNING attempts",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        let Some(attempt) = attempt.map(i32::unsigned_abs) else {
            return Ok(None);
        };
        if attempt > MAX_ATTEMPTS {
            fail(pool, id, "interrupted").await?;
            return Ok(None);
        }
        match self.handle(pool, id).await {
            Ok(Handled::Done) => Ok(None),
            Ok(Handled::NotReady) => unready(pool, id).await,
            Ok(Handled::Later(after)) => {
                let [least, most] = LATER;
                let after = after.clamp(least, most);
                sqlx::query(
                    "UPDATE webhook_in.events
                        SET attempts = attempts - 1, unready_since = NULL, next_at = now() + make_interval(secs => $2)
                      WHERE id = $1 AND state = 'waiting' AND attempts > 0",
                )
                .bind(id)
                .bind(after.as_secs_f64())
                .execute(pool)
                .await?;
                Ok(Some(after))
            }
            Err(error) if attempt == MAX_ATTEMPTS => {
                fail(pool, id, &error).await?;
                Ok(None)
            }
            Err(error) => {
                let pause = FIRST_PAUSE * 2_u32.pow(attempt - 1);
                sqlx::query(
                    "UPDATE webhook_in.events
                        SET next_at = now() + make_interval(secs => $2), unready_since = NULL, error = $3
                      WHERE id = $1 AND state = 'waiting'",
                )
                .bind(id)
                .bind(pause.as_secs_f64())
                .bind(short(&error))
                .execute(pool)
                .await?;
                Ok(Some(pause))
            }
        }
    }

    /// Runs the handler in the transaction that marks the event as done. The error is its text, for people.
    async fn handle(&self, pool: &PgPool, id: Uuid) -> Result<Handled, String> {
        let shown = |error: sqlx::Error| Redacted(&error).to_string();
        let mut tx = pool.begin().await.map_err(shown)?;
        // Locked: nobody else handles or deletes it meanwhile.
        let row: Option<Row> = sqlx::query_as(
            "SELECT provider, scope_id, subject, external_id, kind, payload, created_at FROM webhook_in.events
              WHERE id = $1 AND state = 'waiting' FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(shown)?;
        let Some(row) = row else {
            return Ok(Handled::Done);
        };
        let Some(handler) = self.handlers.get(&*row.provider) else {
            return Err("no_handler".to_owned());
        };
        let event = RawEvent {
            id,
            scope: ScopeId::from_uuid(row.scope_id),
            subject: row.subject,
            external_id: row.external_id,
            kind: row.kind,
            payload: row.payload.0,
            received_at: row.created_at,
        };
        let handled = handler.handle(&mut tx, &event).await;
        let handled = handled.map_err(|error| error.to_string())?;
        if handled == Handled::Done {
            sqlx::query(
                "UPDATE webhook_in.events SET state = 'done', payload = NULL, error = NULL WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(shown)?;
            tx.commit().await.map_err(shown)?;
        }
        Ok(handled)
    }
}

/// The handler waits for something else. That costs no attempt, but has an end.
async fn unready(pool: &PgPool, id: Uuid) -> Result<Option<Duration>, sqlx::Error> {
    let waited: Option<f64> = sqlx::query_scalar(
        "UPDATE webhook_in.events
            SET attempts = attempts - 1, unready_since = COALESCE(unready_since, now())
          WHERE id = $1 AND state = 'waiting' AND attempts > 0
          RETURNING extract(epoch FROM now() - unready_since)::float8",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some(waited) = waited else {
        return Ok(None);
    };
    if waited >= UNREADY_FOR.as_secs_f64() {
        fail(pool, id, "not_ready").await?;
        return Ok(None);
    }
    // Soon at first, then less and less often.
    let pause = Duration::from_secs_f64((waited / 2.0).clamp(3.0, 60.0));
    sqlx::query(
        "UPDATE webhook_in.events SET next_at = now() + make_interval(secs => $2), error = 'not_ready'
          WHERE id = $1 AND state = 'waiting'",
    )
    .bind(id)
    .bind(pause.as_secs_f64())
    .execute(pool)
    .await?;
    Ok(Some(pause))
}

async fn fail(pool: &PgPool, id: Uuid, error: &str) -> Result<(), sqlx::Error> {
    let error = short(error);
    tracing::warn!(event = %id, "webhook event failed");
    sqlx::query(
        "UPDATE webhook_in.events SET state = 'failed', error = $2 WHERE id = $1 AND state = 'waiting'",
    )
    .bind(id)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

fn short(error: &str) -> String {
    let shown = error.chars().filter(|&one| one != '\0');
    shown.take(MAX_ERROR).collect()
}
