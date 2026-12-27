use std::time::Duration;

use serde::{Serialize, de::DeserializeOwned};
use sqlx::PgPool;
use sqlx::types::Json;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::worker::JobError;

/// Context handed to a handler.
#[derive(Clone)]
pub struct JobCtx {
    /// The job's id, stable across retries, so usable as an idempotency key; not for a job that others
    /// [join](crate::Job::coalesce), whose later runs have the same id.
    pub id: Uuid,
    /// Queue the job was claimed from.
    pub queue: String,
    /// Kind the handler was registered under.
    pub kind: String,
    /// 1-based number of the current attempt. It goes on counting when a job is [put off](JobCtx::put_off)
    /// or runs once more because another [joined](crate::Job::coalesce) it.
    pub attempt: i32,
    /// When `attempt` reaches it, a failure makes the job `dead`. It grows with the attempts that do not count.
    pub max_attempts: i32,
    /// The worker's own pool.
    pub pool: PgPool,
    /// Cancelled when the worker is shutting down; long handlers should observe it.
    pub shutdown: CancellationToken,
}

impl JobCtx {
    /// Has the job run again `after` this attempt, counted from now, without spending the attempt: for a handler that
    /// finds it cannot work yet, because something is busy or a service asked to wait. The handler then returns `Ok`.
    ///
    /// It takes effect when the handler ends, so nothing else runs the job meanwhile. If the handler returns an error or
    /// its process dies, that counts instead. A later call replaces an earlier one. The job keeps its id, dedupe key and
    /// [state](JobCtx::state); the state only if no other job [joined](crate::Job::coalesce) it meanwhile.
    ///
    /// Until the handler has ended, [`run_next`](crate::run_next) does not see that the job waits. Where another job wakes
    /// this one, do not count on it alone: put off for no longer than the work may be late.
    ///
    /// Returns `false` and changes nothing if this attempt has lost the job to another worker or
    /// [handed it over](crate::hand_over).
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn put_off(&self, after: Duration) -> Result<bool, sqlx::Error> {
        let res = sqlx::query(
            "UPDATE kit_jobs.jobs
             SET put_off_until = now() + $3::float8 * interval '1 second', updated_at = now()
             WHERE id = $1 AND status = 'running' AND attempts = $2
               AND put_off_until IS DISTINCT FROM '-infinity'",
        )
        .bind(self.id)
        .bind(self.attempt)
        .bind(after.as_secs_f64())
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// What an earlier attempt, or this one, saved with [`JobCtx::save_state`]; `None` if nothing was.
    ///
    /// # Errors
    ///
    /// A database error, a state that is not a `T`, or this attempt has lost the job to another worker.
    pub async fn state<T: DeserializeOwned>(&self) -> Result<Option<T>, JobError> {
        let row: Option<Option<serde_json::Value>> = sqlx::query_scalar(
            "SELECT state FROM kit_jobs.jobs WHERE id = $1 AND status = 'running' AND attempts = $2",
        )
        .bind(self.id)
        .bind(self.attempt)
        .fetch_optional(&self.pool)
        .await?;
        let state = row.ok_or_else(lost)?;
        Ok(state.map(serde_json::from_value).transpose()?)
    }

    /// Keeps `state` for the next attempt, in place of what was saved before. It is stored when this returns, also if the
    /// attempt then fails or its process dies.
    ///
    /// For steps that must not be done twice: save that a message is about to be sent, send it, save its id. A next
    /// attempt that finds the first but not the second knows that the message may have arrived. Not in a job that
    /// others [join](crate::Job::coalesce): joining drops the state, and with it this knowledge.
    ///
    /// Like the payload it is stored as it is and archived with the job, so it is no place for secrets.
    ///
    /// # Errors
    ///
    /// A database error, a state that JSON cannot hold, or this attempt has lost the job to another worker. After an
    /// error the state is not known to be stored: do not go on with the step it was for.
    pub async fn save_state<T: Serialize>(&self, state: &T) -> Result<(), JobError> {
        let state = serde_json::to_value(state)?;
        let res = sqlx::query(
            "UPDATE kit_jobs.jobs SET state = $3, updated_at = now()
             WHERE id = $1 AND status = 'running' AND attempts = $2",
        )
        .bind(self.id)
        .bind(self.attempt)
        .bind(Json(state))
        .execute(&self.pool)
        .await?;
        if res.rows_affected() == 0 {
            return Err(lost());
        }
        Ok(())
    }
}

/// Nothing is recorded for an attempt that lost its job, so the kind of error does not matter.
fn lost() -> JobError {
    JobError::retry("the job was lost to another worker")
}
