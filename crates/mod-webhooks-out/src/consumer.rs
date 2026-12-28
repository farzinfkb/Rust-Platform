//! From an event to a delivery for each endpoint that hears of it.

use async_trait::async_trait;
use kit_db::{Uuid, new_id};
use kit_jobs::{Job, enqueue, enqueue_many};
use kit_tenant::ScopeId;
use ports::PortError;
use ports::events::{DomainEvent, EventConsumer};
use sqlx::{PgConnection, PgPool};

use crate::deliver::deliver_job;
use crate::endpoint::MAX_ENDPOINTS;
use crate::{QUEUE, WebhookError, WebhooksOut, core};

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
        let job = Job::new(FAN_OUT_JOB, event.id.to_string().into()).queue(QUEUE);
        enqueue(conn, job).await?;
    }
    Ok(())
}

/// Makes a delivery for each endpoint and enqueues their jobs.
pub(crate) async fn fan_out(pool: &PgPool, message: Uuid) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let endpoints: Vec<Uuid> = sqlx::query_scalar(
        "SELECT e.id FROM webhooks_out.messages m
           JOIN webhooks_out.endpoints e ON e.scope_id = m.scope_id
          WHERE m.id = $1 AND e.off_reason IS NULL AND m.kind = ANY (e.kinds)
          ORDER BY e.id LIMIT $2 FOR KEY SHARE",
    )
    .bind(message)
    .bind(MAX_ENDPOINTS)
    .fetch_all(&mut *tx)
    .await?;
    let ids: Vec<Uuid> = endpoints.iter().map(|_| new_id()).collect();
    sqlx::query(
        "INSERT INTO webhooks_out.deliveries (id, endpoint_id, message_id)
         SELECT new.id, new.endpoint, $3 FROM unnest($1::uuid[], $2::uuid[]) AS new (id, endpoint)
         ON CONFLICT (message_id, endpoint_id) DO NOTHING",
    )
    .bind(ids)
    .bind(&endpoints)
    .bind(message)
    .execute(&mut *tx)
    .await?;
    let jobs: Vec<Job> = endpoints.into_iter().map(deliver_job).collect();
    enqueue_many(&mut *tx, &jobs).await?;
    tx.commit().await
}
