//! Webhook intake: secret check (constant time), parse, dedupe by `update_id`.
//!
//! An `update_id` is recorded before the update is handled, so delivery to the handlers is at most
//! once: a redelivery of an update whose handler failed or crashed is dropped as a duplicate.

use axum::http::StatusCode;
use kit_db::{Db, Redacted};
use kit_egress::Secret;
use tracing::Instrument;

use crate::core::types::Update;
use crate::router::HandlerError;

/// The header with the secret given to `setWebhook`.
pub const SECRET_HEADER: &str = "x-telegram-bot-api-secret-token";

/// Why a delivery was not accepted. `BadSecret` and `BadBody` will fail the same way again; `Db` is
/// worth a redelivery.
#[derive(Debug, thiserror::Error)]
pub enum WebhookError {
    /// The secret header is absent or wrong: not from Telegram.
    #[error("bad webhook secret")]
    BadSecret,
    /// Not the JSON of an update.
    #[error("body is not a Telegram update")]
    BadBody,
    /// The update could not be stored.
    #[error("database error")]
    Db,
}

impl WebhookError {
    /// What to answer Telegram: 401, 400 or 500. It repeats the delivery after each of them.
    pub fn status(&self) -> StatusCode {
        match self {
            Self::BadSecret => StatusCode::UNAUTHORIZED,
            Self::BadBody => StatusCode::BAD_REQUEST,
            Self::Db => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// Result of accepting a delivery.
#[derive(Debug)]
pub enum Intake {
    /// An update to handle now; it will not be delivered as new again.
    New(Box<Update>),
    /// This `update_id` was accepted before.
    Duplicate(i64),
}

/// Takes the same time whatever the contents; an empty expected secret never matches.
fn secret_matches(expected: &str, provided: Option<&str>) -> bool {
    !expected.is_empty()
        && provided.is_some_and(|p| kit_crypto::ct_eq(expected.as_bytes(), p.as_bytes()))
}

/// The text of a handler's error for the log; a database error anywhere below it is redacted.
fn describe(e: &HandlerError) -> String {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(e.as_ref());
    while let Some(c) = cause {
        if let Some(db) = c.downcast_ref::<sqlx::Error>() {
            return Redacted(db).to_string();
        }
        cause = c.source();
    }
    e.to_string()
}

/// Entry point of Telegram deliveries: authenticates, parses and records each `update_id` so a
/// redelivery is not handled twice. The id is recorded before handling, so an update whose handler
/// fails is not retried.
#[derive(Clone)]
pub struct Webhook {
    db: Db,
    secret: Secret,
}

impl Webhook {
    /// `secret` is the value given to `setWebhook`.
    pub fn new(db: Db, secret: Secret) -> Self {
        Self { db, secret }
    }

    /// `header` is the `X-Telegram-Bot-Api-Secret-Token` value.
    pub fn verify(&self, header: Option<&str>) -> bool {
        secret_matches(self.secret.expose(), header)
    }

    /// Accepts one delivery and runs `run` on its update, unless the update was seen before. `body` is as
    /// received; limit its size in the route, as axum does.
    ///
    /// `run` works on a task of its own, so that a delivery whose connection closes half-way is handled to the
    /// end: its update counts as seen and will not come again. This waits for it. An error or a panic of `run`
    /// is logged and still `Ok`, because Telegram repeats a delivery that is not answered with 200.
    ///
    /// # Errors
    ///
    /// The delivery was not accepted: answer [`WebhookError::status`].
    pub async fn handle<Fut, T>(
        &self,
        header: Option<&str>,
        body: &[u8],
        run: impl FnOnce(Update) -> Fut,
    ) -> Result<(), WebhookError>
    where
        Fut: Future<Output = Result<T, HandlerError>> + Send + 'static,
        T: Send + 'static,
    {
        let Intake::New(update) = self.intake(header, body).await? else {
            return Ok(());
        };
        let update_id = update.update_id;
        let running = run(*update);
        let task = async move {
            if let Err(e) = running.await {
                tracing::error!(error = %describe(&e), update_id, "tg: update handling failed");
            }
        };
        if tokio::spawn(task.in_current_span()).await.is_err() {
            tracing::error!(update_id, "tg: update handling panicked");
        }
        Ok(())
    }

    /// Accepts one delivery: checks the secret, parses the update and records its id. Every 256th
    /// update id also prunes old dedupe rows (a failure there is only logged).
    pub async fn intake(&self, header: Option<&str>, body: &[u8]) -> Result<Intake, WebhookError> {
        if !self.verify(header) {
            return Err(WebhookError::BadSecret);
        }
        let update: Update = serde_json::from_slice(body).map_err(|_| WebhookError::BadBody)?;
        let inserted = sqlx::query(
            "INSERT INTO tg.updates_seen (update_id) VALUES ($1) ON CONFLICT DO NOTHING",
        )
        .bind(update.update_id)
        .execute(self.db.pool())
        .await
        .map_err(|e| {
            tracing::error!(error = %Redacted(&e), "tg: updates_seen insert failed");
            WebhookError::Db
        })?
        .rows_affected();
        if inserted == 0 {
            return Ok(Intake::Duplicate(update.update_id));
        }
        if update.update_id % 256 == 0
            && let Err(e) = prune_updates_seen(&self.db).await
        {
            tracing::warn!(error = %Redacted(&e), "tg: prune updates_seen failed");
        }
        Ok(Intake::New(Box::new(update)))
    }
}

/// Deletes dedupe rows older than 7 days.
pub async fn prune_updates_seen(db: &Db) -> Result<u64, sqlx::Error> {
    Ok(
        sqlx::query("DELETE FROM tg.updates_seen WHERE seen_at < now() - interval '7 days'")
            .execute(db.pool())
            .await?
            .rows_affected(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_comparison() {
        assert!(secret_matches("s3cret", Some("s3cret")));
        assert!(!secret_matches("s3cret", Some("s3creT")));
        assert!(!secret_matches("s3cret", Some("s3cre")));
        assert!(!secret_matches("s3cret", Some("s3cret!")));
        assert!(!secret_matches("s3cret", Some("")));
        assert!(!secret_matches("s3cret", None));
        assert!(!secret_matches("", Some("")));
    }
}
