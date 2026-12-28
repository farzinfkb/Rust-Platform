//! Holding a key while its request runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kit_db::{Redacted, Uuid, new_id};
use kit_tenant::ScopeId;
use sqlx::{PgConnection, PgPool};

use crate::core::{Fingerprint, Refusal};
use crate::run::{Answer, IdempotencyError};

/// A request that has not ended after this long must have died, and the next one with its key runs.
pub const ABANDONED_AFTER: Duration = Duration::from_mins(5);

/// Whose keys they are. Two owners never meet, whatever keys they choose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    /// The workspace.
    pub scope: ScopeId,
    /// Who sends the key: an access key, a person.
    pub id: Uuid,
}

/// The key of a request that runs. The change says through it that it is made.
#[derive(Debug, Clone)]
pub struct Claim {
    pool: PgPool,
    owner: Owner,
    key: Arc<str>,
    run: Uuid,
    written: Arc<AtomicBool>,
}

/// What a request finds under its key.
pub(crate) enum Found {
    /// It is the one that runs.
    Free(Claim),
    /// It has run.
    Answered(Answer),
}

type Row = (Vec<u8>, String, bool, Option<i32>, Option<String>);

impl Claim {
    /// Takes the key, or tells what came of the request that has it.
    pub(crate) async fn take(
        pool: &PgPool,
        owner: Owner,
        key: &str,
        fingerprint: &Fingerprint,
    ) -> Result<Found, IdempotencyError> {
        let claim = Self {
            pool: pool.clone(),
            owner,
            key: key.into(),
            run: new_id(),
            written: Arc::default(),
        };
        // Twice at most: between the two looks at it, the key may have been given back.
        for _ in 0..2 {
            if claim.insert(fingerprint).await? {
                return Ok(Found::Free(claim));
            }
            let row: Option<Row> = sqlx::query_as(
                "SELECT fingerprint, state, created_at < now() - make_interval(secs => $4), status, body::text
                   FROM idempotency.claims WHERE scope_id = $1 AND owner_id = $2 AND key = $3",
            )
            .bind(owner.scope.as_uuid())
            .bind(owner.id)
            .bind(key)
            .bind(ABANDONED_AFTER.as_secs_f64())
            .fetch_optional(pool)
            .await?;
            let Some((held_for, state, abandoned, status, body)) = row else {
                continue;
            };
            if held_for != fingerprint.as_bytes() {
                return Err(Refusal::KeyReused.into());
            }
            if let (Some(status), Some(body)) = (status, body) {
                let status = u16::try_from(status).unwrap_or(200);
                return Ok(Found::Answered(Answer {
                    status,
                    body,
                    replayed: true,
                }));
            }
            // Between its change and its answer a request is still running.
            if state == "unknown" || (state == "written" && abandoned) {
                return Err(Refusal::ResultUnknown.into());
            }
            if claim.take_over(fingerprint).await? {
                return Ok(Found::Free(claim));
            }
            return Err(Refusal::InProgress.into());
        }
        Err(Refusal::InProgress.into())
    }

    async fn insert(&self, fingerprint: &Fingerprint) -> Result<bool, sqlx::Error> {
        let insert = sqlx::query(
            "INSERT INTO idempotency.claims (scope_id, owner_id, key, run_id, fingerprint)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        );
        let inserted = insert
            .bind(self.owner.scope.as_uuid())
            .bind(self.owner.id)
            .bind(&*self.key)
            .bind(self.run)
            .bind(&fingerprint.as_bytes()[..])
            .execute(&self.pool)
            .await?;
        Ok(inserted.rows_affected() > 0)
    }

    /// Waits for a run that is just now making its change, and then finds the key written.
    async fn take_over(&self, fingerprint: &Fingerprint) -> Result<bool, sqlx::Error> {
        let update = sqlx::query(
            "UPDATE idempotency.claims SET run_id = $4, created_at = now()
              WHERE scope_id = $1 AND owner_id = $2 AND key = $3 AND fingerprint = $5 AND state = 'running'
                AND created_at < now() - make_interval(secs => $6)",
        );
        let updated = update
            .bind(self.owner.scope.as_uuid())
            .bind(self.owner.id)
            .bind(&*self.key)
            .bind(self.run)
            .bind(&fingerprint.as_bytes()[..])
            .bind(ABANDONED_AFTER.as_secs_f64())
            .execute(&self.pool)
            .await?;
        Ok(updated.rows_affected() > 0)
    }

    /// The key that the client sent, for [`derived_uuid`](crate::core::derived_uuid).
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Says in the transaction of the change that it is made. The two are one from then on: with the change goes the word
    /// about it, and no process that dies in between leaves one without the other. Call it before other rows are locked for
    /// long, and commit.
    ///
    /// # Errors
    ///
    /// [`Refusal::InProgress`]: this request took so long that another one has the key by now. Roll back, for that one makes
    /// the change. Otherwise the database failed.
    pub async fn mark_in(&self, conn: &mut PgConnection) -> Result<(), IdempotencyError> {
        if self.mark_with(conn, "written").await? {
            Ok(())
        } else {
            Err(Refusal::InProgress.into())
        }
    }

    /// Says that a change outside of the database is made, such as a payment at a provider. Call it right after that, or
    /// before it if the provider may take longer than [`ABANDONED_AFTER`]: by then another request can have the key. From
    /// then on the key is not given back, whatever fails. A failure to store it is logged, and it is tried once more at the
    /// end of the request.
    pub async fn mark(&self) {
        self.written.store(true, Ordering::Release);
        self.store_mark("written").await;
    }

    /// The request ends without an answer to keep, though its change is made.
    pub(crate) async fn unknown(&self) {
        self.store_mark("unknown").await;
    }

    async fn store_mark(&self, state: &'static str) {
        let marked = async {
            self.mark_with(&mut *self.pool.acquire().await?, state)
                .await
        };
        match marked.await {
            Ok(true) => {}
            Ok(false) => {
                tracing::error!(run = %self.run, "a change was made after another request took its key")
            }
            Err(error) => {
                tracing::error!(run = %self.run, error = %Redacted(&error), "a change was not marked as made");
            }
        }
    }

    async fn mark_with(
        &self,
        conn: &mut PgConnection,
        state: &'static str,
    ) -> Result<bool, sqlx::Error> {
        let update = sqlx::query(
            "UPDATE idempotency.claims SET state = $5
              WHERE scope_id = $1 AND owner_id = $2 AND key = $3 AND run_id = $4 AND state <> 'answered'",
        );
        let updated = update
            .bind(self.owner.scope.as_uuid())
            .bind(self.owner.id)
            .bind(&*self.key)
            .bind(self.run)
            .bind(state)
            .execute(conn)
            .await?;
        Ok(updated.rows_affected() > 0)
    }

    /// Keeps the answer. If that fails, the change is made all the same: then at least the key says so.
    pub(crate) async fn answered(&self, answer: &Answer) {
        let update = sqlx::query_scalar(
            "WITH before AS (
               SELECT state FROM idempotency.claims
                WHERE scope_id = $1 AND owner_id = $2 AND key = $3 AND run_id = $4 FOR UPDATE)
             UPDATE idempotency.claims SET state = 'answered', status = $5, body = $6::json
               FROM before
              WHERE scope_id = $1 AND owner_id = $2 AND key = $3 AND run_id = $4
             RETURNING before.state",
        );
        let stored = update
            .bind(self.owner.scope.as_uuid())
            .bind(self.owner.id)
            .bind(&*self.key)
            .bind(self.run)
            .bind(i32::from(answer.status))
            .bind(&answer.body)
            .fetch_optional(&self.pool)
            .await;
        let before: Option<String> = match stored {
            Ok(before) => before,
            Err(error) => {
                tracing::error!(run = %self.run, error = %Redacted(&error), "an answer was not stored");
                self.unknown().await;
                return;
            }
        };
        match before.as_deref() {
            None => {
                tracing::error!(run = %self.run, "a request ended after another one took its key: both may have made the change");
            }
            Some("running") => {
                tracing::warn!(run = %self.run, "a request ended well without a word that its change is made");
            }
            Some(_) => {}
        }
    }

    /// The request failed. The key is free again, unless the change is made.
    pub(crate) async fn failed(&self) {
        if self.written.load(Ordering::Acquire) {
            self.unknown().await;
            return;
        }
        // The mark of a transaction is there only if that was committed.
        let give_back = sqlx::query(
            "WITH free AS (
               DELETE FROM idempotency.claims
                WHERE scope_id = $1 AND owner_id = $2 AND key = $3 AND run_id = $4 AND state = 'running')
             UPDATE idempotency.claims SET state = 'unknown'
              WHERE scope_id = $1 AND owner_id = $2 AND key = $3 AND run_id = $4 AND state = 'written'",
        );
        let given_back = give_back
            .bind(self.owner.scope.as_uuid())
            .bind(self.owner.id)
            .bind(&*self.key)
            .bind(self.run)
            .execute(&self.pool)
            .await;
        if let Err(error) = given_back {
            tracing::error!(run = %self.run, error = %Redacted(&error), "a key was not given back");
        }
    }
}
