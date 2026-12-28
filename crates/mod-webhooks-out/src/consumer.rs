//! From an event to a delivery for each endpoint that hears of it.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::{Uuid, new_id};
use kit_jobs::{Job, enqueue, enqueue_many};
use kit_tenant::ScopeId;
use ports::PortError;
use ports::events::{DomainEvent, EventConsumer};
use sqlx::{PgConnection, PgPool};

use crate::deliver::deliver_job;
use crate::endpoint::MAX_ENDPOINTS;
use crate::{QUEUE, WebhookError, WebhooksOut, core};

/// Before the jobs that send, because many wait for this one and it waits for nobody.
const FIRST: i16 = 50;

/// The kind of the job that finds the endpoints for an event.
pub const FAN_OUT_JOB: &str = "webhooks_out.fan_out";

#[async_trait]
impl EventConsumer for WebhooksOut {
    async fn wants(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        kind: &str,
    ) -> Result<bool, PortError> {
        if !self.knows(kind) {
            return Ok(false);
        }
        let wanted = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM webhooks_out.endpoints
                             WHERE scope_id = $1 AND off_reason IS NULL AND $2 = ANY (kinds))",
        )
        .bind(scope.as_uuid())
        .bind(kind)
        .fetch_one(conn)
        .await;
        wanted.map_err(|error| WebhookError::from(error).into())
    }

    /// Stores what will be sent. The endpoints are found by a job: their own jobs have keys, for which the changes of a
    /// workspace would wait for each other here.
    async fn recorded(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        event: &DomainEvent,
    ) -> Result<(), PortError> {
        if !event.public {
            return Ok(());
        }
        let stored = store(conn, scope, event).await;
        stored.map_err(|error| WebhookError::from(error).into())
    }
}

/// The job that makes the deliveries of an event.
pub(crate) fn fan_out_job(message: Uuid) -> Job {
    Job::new(FAN_OUT_JOB, message.to_string().into())
        .queue(QUEUE)
        .priority(FIRST)
        .dedupe_while_active(format!("{FAN_OUT_JOB}:{message}"))
}

async fn store(
    conn: &mut PgConnection,
    scope: ScopeId,
    event: &DomainEvent,
) -> Result<(), sqlx::Error> {
    let new = sqlx::query(
        "INSERT INTO webhooks_out.messages (id, scope_id, kind, subject_id, body)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (id) DO NOTHING",
    )
    .bind(event.id)
    .bind(scope.as_uuid())
    .bind(&event.kind)
    .bind(event.subject)
    .bind(core::body(event.id, &event.kind, event.at, &event.data))
    .execute(&mut *conn)
    .await?;
    if new.rows_affected() > 0 {
        enqueue(conn, fan_out_job(event.id)).await?;
    }
    Ok(())
}

/// Makes a delivery for each endpoint and enqueues their jobs, once for an event.
pub(crate) async fn fan_out(pool: &PgPool, message: Uuid) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let found: Option<(Uuid, String, DateTime<Utc>)> = sqlx::query_as(
        "UPDATE webhooks_out.messages SET fanned_out_at = now() WHERE id = $1 AND fanned_out_at IS NULL
         RETURNING scope_id, kind, created_at",
    )
    .bind(message)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((scope, kind, at)) = found else {
        return Ok(());
    };
    let endpoints: Vec<(Uuid, i32, bool, bool)> = sqlx::query_as(
        "SELECT id, generation, failures > 0 OR slow, COALESCE(paused_until > now(), false) FROM webhooks_out.endpoints
          WHERE scope_id = $1 AND off_reason IS NULL AND $2 = ANY (kinds) AND on_since <= $4
          ORDER BY id LIMIT $3 FOR KEY SHARE",
    )
    .bind(scope)
    .bind(kind)
    .bind(MAX_ENDPOINTS)
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    let ids: Vec<Uuid> = endpoints.iter().map(|_| new_id()).collect();
    let (these, generations): (Vec<Uuid>, Vec<i32>) =
        endpoints.iter().map(|one| (one.0, one.1)).unzip();
    sqlx::query(
        "INSERT INTO webhooks_out.deliveries (id, endpoint_id, generation, message_id)
         SELECT new.id, new.endpoint, new.generation, $4
           FROM unnest($1::uuid[], $2::uuid[], $3::integer[]) AS new (id, endpoint, generation)",
    )
    .bind(ids)
    .bind(these)
    .bind(generations)
    .bind(message)
    .execute(&mut *tx)
    .await?;
    // One that has a pause waits for the sweep.
    let jobs: Vec<Job> = endpoints
        .into_iter()
        .filter(|&(.., paused)| !paused)
        .map(|(endpoint, _, behind, _)| deliver_job(endpoint, behind))
        .collect();
    enqueue_many(&mut *tx, &jobs).await?;
    tx.commit().await
}
