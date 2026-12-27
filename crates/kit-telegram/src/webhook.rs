//! Webhook intake: secret check (constant time), parse, dedupe by `update_id`.
//!
//! An `update_id` is recorded before the update is handled, so delivery to the handlers is at most
//! once: a redelivery of an update whose handler failed or crashed is dropped as a duplicate.

use std::sync::{Arc, PoisonError, RwLock};

use axum::http::StatusCode;
use kit_db::{Db, Redacted, describe};
use kit_egress::Secret;
use tokio::sync::Semaphore;
use tracing::Instrument;

use crate::core::types::Update;
use crate::router::HandlerError;

/// The header with the secret given to `setWebhook`.
pub const SECRET_HEADER: &str = "x-telegram-bot-api-secret-token";

/// Why a delivery was not accepted. `BadSecret` and `BadBody` will fail the same way again; the others are
/// worth a redelivery.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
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
    /// [`Webhook::max_running`] updates are being handled.
    #[error("too many updates at once")]
    Busy,
}

impl WebhookError {
    /// What to answer Telegram: 401, 400, 500 or 503. It repeats the delivery after each of them.
    pub fn status(&self) -> StatusCode {
        match self {
            Self::BadSecret => StatusCode::UNAUTHORIZED,
            Self::BadBody => StatusCode::BAD_REQUEST,
            Self::Db => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Busy => StatusCode::SERVICE_UNAVAILABLE,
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

/// Updates handled at the same time, unless [`Webhook::max_running`] says otherwise.
const MAX_RUNNING: u32 = 1_000;

fn places(updates: u32) -> Arc<Semaphore> {
    let most = usize::try_from(updates).unwrap_or(Semaphore::MAX_PERMITS);
    Arc::new(Semaphore::new(most.min(Semaphore::MAX_PERMITS)))
}

/// Entry point of Telegram deliveries: authenticates, parses and records each `update_id` so a
/// redelivery is not handled twice. The id is recorded before handling, so an update whose handler
/// fails is not retried.
#[derive(Clone)]
pub struct Webhook {
    db: Db,
    secret: Arc<RwLock<Secret>>,
    running: Arc<Semaphore>,
    max_running: u32,
}

impl Webhook {
    /// `secret` is the value given to `setWebhook`. A host that checks deliveries itself, see
    /// [`Webhook::handle_verified`], gives an empty one, which matches nothing.
    pub fn new(db: Db, secret: Secret) -> Self {
        Self {
            db,
            secret: Arc::new(RwLock::new(secret)),
            running: places(MAX_RUNNING),
            max_running: MAX_RUNNING,
        }
    }

    /// Replaces the secret in this one and in every clone, for example when
    /// [`heal_webhook`](crate::heal_webhook) has set a new one. It reaches this process only.
    pub fn set_secret(&self, secret: Secret) {
        *self.secret.write().unwrap_or_else(PoisonError::into_inner) = secret;
    }

    /// How many updates [`Webhook::handle`] takes on at once, 1,000 at first. Telegram closes a delivery that
    /// is answered too late and sends the next, so slow handlers would otherwise pile up without end.
    #[must_use]
    pub fn max_running(mut self, updates: u32) -> Self {
        self.running = places(updates);
        self.max_running = updates;
        self
    }

    /// Takes on no more updates and waits for those [`Webhook::handle`] still runs, whose deliveries may be
    /// closed already. Call it after the server has stopped and before the process ends, with a time limit:
    /// an update cut off then does not come again. Every clone answers [`WebhookError::Busy`] from here on.
    pub async fn finish(&self) {
        if let Ok(places) = self.running.acquire_many(self.max_running).await {
            places.forget();
        }
    }

    /// `header` is the `X-Telegram-Bot-Api-Secret-Token` value.
    pub fn verify(&self, header: Option<&str>) -> bool {
        let secret = self.secret.read().unwrap_or_else(PoisonError::into_inner);
        secret_matches(secret.expose(), header)
    }

    /// Accepts one delivery and runs `run` on its update, unless the update was seen before. `body` is as
    /// received; limit its size in the route, as axum does.
    ///
    /// The id is stored and `run` works on a task of their own, so that a delivery whose connection closes
    /// half-way is handled to the end: its update counts as seen and will not come again. This waits for it. An
    /// error or a panic of `run` is logged and still `Ok`, because Telegram repeats a delivery that is not
    /// answered with 200. A handler without a time limit of its own holds its place for as long as it takes.
    ///
    /// # Errors
    ///
    /// The delivery was not accepted: answer [`WebhookError::status`].
    pub async fn handle<Fut, T>(
        &self,
        header: Option<&str>,
        body: &[u8],
        run: impl FnOnce(Update) -> Fut + Send + 'static,
    ) -> Result<(), WebhookError>
    where
        Fut: Future<Output = Result<T, HandlerError>> + Send,
        T: Send,
    {
        if !self.verify(header) {
            return Err(WebhookError::BadSecret);
        }
        self.handle_verified(body, run).await
    }

    /// [`Webhook::handle`] for a host that has checked the header itself: it keeps the secret where several
    /// processes read it, or only its hash. Anybody can write to the address of a webhook, so an unchecked
    /// body must never come here.
    ///
    /// # Errors
    ///
    /// As [`Webhook::handle`], without `BadSecret`.
    pub async fn handle_verified<Fut, T>(
        &self,
        body: &[u8],
        run: impl FnOnce(Update) -> Fut + Send + 'static,
    ) -> Result<(), WebhookError>
    where
        Fut: Future<Output = Result<T, HandlerError>> + Send,
        T: Send,
    {
        let update = parse(body)?;
        let update_id = update.update_id;
        let place = Arc::clone(&self.running)
            .try_acquire_owned()
            .map_err(|_| WebhookError::Busy)?;
        let this = self.clone();
        let task = async move {
            let _place = place;
            if !this.record(update_id).await? {
                return Ok(());
            }
            if let Err(e) = run(update).await {
                tracing::error!(error = %describe(e.as_ref()), update_id, "tg: update handling failed");
            }
            this.prune_now_and_then(update_id).await;
            Ok(())
        };
        tokio::spawn(task.in_current_span())
            .await
            .unwrap_or_else(|_| {
                tracing::error!(update_id, "tg: update handling panicked");
                Ok(())
            })
    }

    /// Accepts one delivery: checks the secret, parses the update and records its id. Every 256th update id
    /// also prunes old dedupe rows (a failure there is only logged).
    ///
    /// For a host with an order of its own. An update whose id is recorded and whose handling is then dropped,
    /// with the connection for example, is lost: call this and the handler on one task, as
    /// [`Webhook::handle`] does.
    pub async fn intake(&self, header: Option<&str>, body: &[u8]) -> Result<Intake, WebhookError> {
        if !self.verify(header) {
            return Err(WebhookError::BadSecret);
        }
        let update = parse(body)?;
        if !self.record(update.update_id).await? {
            return Ok(Intake::Duplicate(update.update_id));
        }
        self.prune_now_and_then(update.update_id).await;
        Ok(Intake::New(Box::new(update)))
    }

    /// Stores the id; `false` when it was there.
    async fn record(&self, update_id: i64) -> Result<bool, WebhookError> {
        let inserted = sqlx::query(
            "INSERT INTO tg.updates_seen (update_id) VALUES ($1) ON CONFLICT DO NOTHING",
        )
        .bind(update_id)
        .execute(self.db.pool())
        .await
        .map_err(|e| {
            tracing::error!(error = %Redacted(&e), "tg: updates_seen insert failed");
            WebhookError::Db
        })?;
        Ok(inserted.rows_affected() > 0)
    }

    async fn prune_now_and_then(&self, update_id: i64) {
        if update_id % 256 == 0
            && let Err(e) = prune_updates_seen(&self.db).await
        {
            tracing::warn!(error = %Redacted(&e), "tg: prune updates_seen failed");
        }
    }
}

fn parse(body: &[u8]) -> Result<Update, WebhookError> {
    serde_json::from_slice(body).map_err(|_| WebhookError::BadBody)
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
