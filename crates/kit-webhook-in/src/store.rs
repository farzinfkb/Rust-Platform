//! Storing what came, once.

use kit_db::{Uuid, new_id};
use kit_jobs::{Job, enqueue_many};
use kit_tenant::ScopeId;
use sqlx::PgPool;

use crate::inbox::PROCESS_JOB;
use crate::intake::NewEvent;
use crate::server::QUEUE;

/// What became of the events of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Accepted {
    /// How many are new.
    pub stored: usize,
    /// How many had come before.
    pub known: usize,
}

fn key(event: Uuid) -> String {
    format!("{PROCESS_JOB}:{event}")
}

fn job(event: Uuid) -> Job {
    Job::new(PROCESS_JOB, event.to_string().into()).queue(QUEUE)
}

/// The job that handles an event which has just become due. The one that had it fail may not have ended yet; then it runs
/// once more.
pub(crate) fn new_job(event: Uuid) -> Job {
    job(event).coalesce(key(event))
}

/// The same for an event that is due for long: none if it has a job, which is only late.
pub(crate) fn lost_job(event: Uuid) -> Job {
    job(event).dedupe_while_active(key(event))
}

/// Stores the events that are new and enqueues their jobs. One that had failed is tried again: that is why the service
/// sends it once more.
pub(crate) async fn store(
    pool: &PgPool,
    scope: ScopeId,
    provider: &str,
    subject: &str,
    events: &[NewEvent],
) -> Result<Accepted, sqlx::Error> {
    if events.is_empty() {
        return Ok(Accepted::default());
    }
    let ids: Vec<Uuid> = events.iter().map(|_| new_id()).collect();
    let names: Vec<&str> = events.iter().map(|event| &*event.external_id).collect();
    let kinds: Vec<&str> = events.iter().map(|event| &*event.kind).collect();
    let payloads: Vec<String> = events.iter().map(|one| one.payload.to_string()).collect();
    let mut tx = pool.begin().await?;
    // In the order of their names, so that two requests with the same events do not wait for each other.
    let mut due: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO webhook_in.events (id, scope_id, provider, subject, external_id, kind, payload)
         SELECT new.id, $1, $2, $3, new.name, new.kind, new.payload::json
           FROM unnest($4::uuid[], $5::text[], $6::text[], $7::text[]) AS new (id, name, kind, payload)
          ORDER BY new.name
         ON CONFLICT (scope_id, provider, subject, external_id) DO NOTHING
         RETURNING id",
    )
    .bind(scope.as_uuid())
    .bind(provider)
    .bind(subject)
    .bind(ids)
    .bind(&names)
    .bind(kinds)
    .bind(payloads)
    .fetch_all(&mut *tx)
    .await?;
    let stored = due.len();
    if stored < events.len() {
        let again: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE webhook_in.events
                SET state = 'waiting', attempts = 0, next_at = now(), unready_since = NULL, error = NULL
              WHERE id = ANY (ARRAY(
                  SELECT id FROM webhook_in.events
                   WHERE scope_id = $1 AND provider = $2 AND subject = $3 AND external_id = ANY ($4)
                     AND state = 'failed'
                   ORDER BY external_id LIMIT $5 FOR UPDATE))
              RETURNING id",
        )
        .bind(scope.as_uuid())
        .bind(provider)
        .bind(subject)
        .bind(&names)
        .bind(i64::try_from(names.len()).unwrap_or(i64::MAX))
        .fetch_all(&mut *tx)
        .await?;
        due.extend(again);
    }
    let jobs: Vec<Job> = due.into_iter().map(new_job).collect();
    enqueue_many(&mut *tx, &jobs).await?;
    tx.commit().await?;
    Ok(Accepted {
        stored,
        known: events.len() - stored,
    })
}
