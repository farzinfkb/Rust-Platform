//! Running a request once for each key.

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use axum::http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::FutureExt as _;
use kit_db::Redacted;
use kit_http::{ApiError, i18n};
use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use tracing::Instrument as _;

use crate::claim::{Claim, Found, Owner};
use crate::core::{self, Fingerprint, Refusal};

/// How long a key is remembered at least. After that [`Idempotency::prune`] forgets it, and the same key is a new request.
pub const RETENTION: Duration = Duration::from_hours(24);

/// Why there is no answer.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum IdempotencyError {
    /// The client has to do something else.
    #[error(transparent)]
    Refused(#[from] Refusal),
    /// The database failed.
    #[error("{}", Redacted(.0))]
    Db(#[from] sqlx::Error),
    /// The answer cannot be written as JSON.
    #[error("the answer is not JSON")]
    Answer,
}

/// Without what the database says about values.
impl std::fmt::Debug for IdempotencyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "IdempotencyError({self})")
    }
}

impl From<Refusal> for ApiError {
    fn from(refusal: Refusal) -> Self {
        let status = StatusCode::from_u16(refusal.status()).unwrap_or(StatusCode::CONFLICT);
        let error = Self::new(status, refusal.code(), refusal.to_string());
        match refusal {
            Refusal::InProgress => error.retry_after(1),
            _ => error,
        }
    }
}

impl From<IdempotencyError> for ApiError {
    fn from(error: IdempotencyError) -> Self {
        match error {
            IdempotencyError::Refused(refusal) => refusal.into(),
            failed => Self::logged("idempotency", failed),
        }
    }
}

/// The key in the headers of a request. `None`: the client sent none.
///
/// # Errors
///
/// [`Refusal::KeyInvalid`]: it is malformed, or there are two.
pub fn key(headers: &HeaderMap) -> Result<Option<&str>, Refusal> {
    let values = headers.get_all(core::HEADER).iter();
    core::key(values.map(HeaderValue::as_bytes))
}

/// [`key`] on a route that needs one.
///
/// # Errors
///
/// [`Refusal::KeyRequired`]: there is none. [`Refusal::KeyInvalid`]: it is malformed.
pub fn required_key(headers: &HeaderMap) -> Result<&str, Refusal> {
    key(headers)?.ok_or(Refusal::KeyRequired)
}

/// What a client gets, the first time and every time after that.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Answer {
    /// The status.
    pub status: u16,
    /// The body, as JSON.
    pub body: String,
    /// Whether it was given before.
    pub replayed: bool,
}

/// Without the body, which may have personal data.
impl std::fmt::Debug for Answer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Answer")
            .field("status", &self.status)
            .field("replayed", &self.replayed)
            .finish_non_exhaustive()
    }
}

impl IntoResponse for Answer {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::OK);
        let mut response = if status == StatusCode::NO_CONTENT {
            status.into_response()
        } else {
            let json = HeaderValue::from_static("application/json");
            (status, [(CONTENT_TYPE, json)], self.body).into_response()
        };
        if self.replayed {
            let name = HeaderName::from_static("idempotent-replayed");
            let headers = response.headers_mut();
            headers.insert(name, HeaderValue::from_static("true"));
        }
        response
    }
}

/// Runs requests once for each key.
#[derive(Debug, Clone)]
pub struct Idempotency {
    pool: PgPool,
}

impl Idempotency {
    /// With its table in this database.
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Runs `work` if no request with this key has run, and otherwise gives the answer of that one.
    ///
    /// - A failure before the change is made gives the key back: the next request with it runs.
    /// - A failure after [`Claim::mark_in`] or [`Claim::mark`] does not. The next one hears [`Refusal::ResultUnknown`].
    /// - It runs to its end though the client is gone, for that is when a client sends the request again.
    /// - `work` has to say that its change is made. One that forgets it can be run a second time when its process dies, or
    ///   when it takes longer than [`ABANDONED_AFTER`](crate::ABANDONED_AFTER); a success without the word is logged as a
    ///   warning. A call to a provider that can take that long is marked before it is sent.
    /// - `status` is that of a success. Answers with an error are not kept.
    ///
    /// # Errors
    ///
    /// The error of `work`, a [`Refusal`], or a failure of the database before `work` began.
    ///
    /// # Panics
    ///
    /// When `work` does.
    pub async fn run<T, E, F, Fut>(
        &self,
        owner: Owner,
        key: &str,
        fingerprint: Fingerprint,
        status: StatusCode,
        work: F,
    ) -> Result<Answer, E>
    where
        T: Serialize + Send + 'static,
        E: From<IdempotencyError> + Send + 'static,
        F: FnOnce(Claim) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
    {
        let (pool, key) = (self.pool.clone(), key.to_owned());
        // From the key on: a client that leaves just after it is taken would else leave it taken.
        let to_the_end = async move {
            let claim = match Claim::take(&pool, owner, &key, &fingerprint).await {
                Ok(Found::Free(claim)) => claim,
                Ok(Found::Answered(answer)) => return Ok(Ok(Some(answer))),
                Err(error) => return Ok(Err(error.into())),
            };
            let given = claim.clone();
            let work = async move { work(given).await };
            // One that panics gives its key back like one that fails.
            let value = match AssertUnwindSafe(work).catch_unwind().await {
                Ok(Ok(value)) => value,
                Ok(Err(error)) => {
                    claim.failed().await;
                    return Ok(Err(error));
                }
                Err(panic) => {
                    claim.failed().await;
                    return Err(panic);
                }
            };
            let Ok(body) = serde_json::to_string(&value) else {
                // The work is done, and nobody can say what came of it.
                claim.unknown().await;
                return Ok(Ok(None));
            };
            let answer = Answer {
                status: status.as_u16(),
                body,
                replayed: false,
            };
            claim.answered(&answer).await;
            Ok(Ok(Some(answer)))
        };
        let to_the_end = i18n::with_locale(i18n::current(), to_the_end).in_current_span();
        let ended = match tokio::spawn(to_the_end).await {
            Ok(ended) => ended,
            // The runtime is going down.
            Err(_) => return Err(IdempotencyError::from(Refusal::InProgress).into()),
        };
        match ended {
            Ok(answer) => answer?.ok_or_else(|| IdempotencyError::Answer.into()),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Forgets up to `limit` keys that are older than [`RETENTION`]. Returns how many: call it again while it is `limit`.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn prune(&self, limit: i64) -> Result<u64, sqlx::Error> {
        let delete = sqlx::query(
            "DELETE FROM idempotency.claims WHERE (scope_id, owner_id, key) IN
              (SELECT scope_id, owner_id, key FROM idempotency.claims
                WHERE created_at < now() - make_interval(secs => $1)
                ORDER BY created_at LIMIT $2 FOR UPDATE SKIP LOCKED)",
        );
        let deleted = delete
            .bind(RETENTION.as_secs_f64())
            .bind(limit)
            .execute(&self.pool)
            .await?;
        Ok(deleted.rows_affected())
    }

    /// Forgets the keys of an owner that is deleted, in the transaction that deletes it. Answers can hold personal data.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn forget(conn: &mut PgConnection, owner: Owner) -> Result<u64, sqlx::Error> {
        let delete =
            sqlx::query("DELETE FROM idempotency.claims WHERE scope_id = $1 AND owner_id = $2");
        let deleted = delete
            .bind(owner.scope.as_uuid())
            .bind(owner.id)
            .execute(conn);
        Ok(deleted.await?.rows_affected())
    }
}
