//! A new password for a staff account: forgotten and set again through a mail, or set by the CLI.
//!
//! The mail replaces the password only. The next sign-in asks for the second factor as always, and its
//! limits stay as they were: whoever reads the mailbox gets no new guesses at the authenticator.
//!
//! The request only queues [`STAFF_PASSWORD_RESET_REQUESTED`]. The host's handler calls
//! [`send_staff_password_reset`], which makes the token when the mail goes out, so the token is never in the
//! queue, and the answer to the request takes no longer for an account that exists.

use std::sync::Arc;

use axum::{
    extract::{FromRef, State},
    http::{HeaderMap, StatusCode},
};
use chrono::{DateTime, Duration, Utc};
use kit_db::{Uuid, sqlx::PgConnection};
use kit_http::{ApiError, JsonBody};
use serde_json::json;

use crate::{
    Auth, StaffPasswordForgot, StaffPasswordReset,
    admin::{audit, end_sessions},
    crypto, ratelimit,
    session::db_err,
    staff,
};

/// Outbox event kind: somebody asked for a new password of an active staff account. Payload
/// `{user_id, requested_at}`, the time in RFC 3339. Hand both to [`send_staff_password_reset`].
pub const STAFF_PASSWORD_RESET_REQUESTED: &str = "auth.staff_password_reset_requested";

/// Outbox event kind: a staff account has a new password, by the mail or the CLI. Payload `{user_id}`. The host
/// tells the owner of the account.
pub const STAFF_PASSWORD_CHANGED: &str = "auth.staff_password_changed";

/// Minutes a token lives after its mail, and a request before its mail.
const VALID_MINUTES: i64 = 30;
/// Requests per address and network in an hour.
const NET_LIMIT: i64 = 3;
/// Requests per address in an hour over all networks, except those the account was used from before.
const EMAIL_LIMIT: i64 = 10;
const WINDOW: i64 = 3600;

/// What the host needs to write the mail. `Debug` hides the address and the token.
#[non_exhaustive]
pub struct StaffPasswordMail {
    /// Address of the account.
    pub to: String,
    /// The secret for `POST /auth/staff/password/reset`. Put it in the fragment of the link (`#`), which no
    /// server and no `Referer` sees; never log or store it.
    pub token: String,
    /// Language the person has chosen (`fa`, `en` or `ar`), if any.
    pub locale: Option<String>,
    /// When the token stops working.
    pub expires_at: DateTime<Utc>,
}

impl StaffPasswordMail {
    /// A mail as the module makes it, for the tests of a host's mailer.
    pub fn new(
        to: impl Into<String>,
        token: impl Into<String>,
        locale: Option<String>,
        expires_at: DateTime<Utc>,
    ) -> Self {
        Self {
            to: to.into(),
            token: token.into(),
            locale,
            expires_at,
        }
    }
}

impl std::fmt::Debug for StaffPasswordMail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaffPasswordMail")
            .field("locale", &self.locale)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Delivery of the link for a new staff password, implemented by the app.
#[async_trait::async_trait]
pub trait StaffPasswordMailer: Send + Sync {
    /// Sends the mail. The error ends up in logs: it must contain neither the address nor the token.
    async fn send(&self, mail: StaffPasswordMail) -> Result<(), String>;
}

fn mailer(auth: &Auth) -> Result<&Arc<dyn StaffPasswordMailer>, ApiError> {
    auth.0.staff_password_mailer.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "password_reset_unavailable",
            "Resetting the password by e-mail is not available",
        )
    })
}

fn token_invalid() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "reset_token_invalid",
        "This link is not valid any more",
    )
}

pub(crate) async fn forgot<S>(
    State(state): State<S>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<StaffPasswordForgot>,
) -> Result<StatusCode, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    mailer(&auth)?;
    let email = crate::normalize_email(&body.email)
        .ok_or_else(|| ApiError::validation().field("email", "email_invalid"))?;
    ratelimit::hit_client(&auth, &headers, "staff-forgot", WINDOW, 20).await?;
    let server_key = &auth.config().server_key;
    let tag = crypto::keyed_tag(server_key, &[b"rate-staff-forgot", email.as_bytes()]);
    let key = format!("staff-forgot:{tag}");
    let network = ratelimit::network_tag(&auth, &headers);
    // The narrow bucket first: what it refuses does not count towards the ceiling.
    ratelimit::hit(auth.db(), &format!("{key}:{network}"), WINDOW, NET_LIMIT).await?;
    let mut conn = auth.db().pool().acquire().await.map_err(db_err)?;
    // Strangers can fill the ceiling; the owner, at a place they signed in from before, gets through.
    let known = ratelimit::known_network(&auth, &mut conn, &headers, "email", &email).await?;
    let limit = if known {
        i64::from(u32::MAX)
    } else {
        EMAIL_LIMIT
    };
    drop(conn);
    ratelimit::hit(auth.db(), &key, WINDOW, limit).await?;

    // The clock that `end_open` compares it with.
    let user: Option<(Uuid, DateTime<Utc>)> = kit_db::sqlx::query_as(
        "SELECT u.id, clock_timestamp() FROM auth.staff_credentials c JOIN auth.users u ON u.id = c.user_id
          WHERE c.email = $1 AND u.status = 'active'",
    )
    .bind(&email)
    .fetch_optional(auth.db().pool())
    .await
    .map_err(db_err)?;
    match user {
        Some((user, now)) => {
            let payload = json!({"user_id": user, "requested_at": now.to_rfc3339()});
            let job = kit_jobs::Job::new(STAFF_PASSWORD_RESET_REQUESTED, payload);
            kit_jobs::enqueue(auth.db().pool(), job)
                .await
                .map_err(db_err)?;
        }
        // One write like the event, so the time does not tell.
        None => {
            let key = format!("{key}:unknown");
            ratelimit::hit(auth.db(), &key, WINDOW, i64::from(u32::MAX)).await?;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Makes the token for a requested password, stores its hash and hands the token to the
/// [`StaffPasswordMailer`]. Call it from the handler of [`STAFF_PASSWORD_RESET_REQUESTED`] with the values of
/// its payload, not the current time.
///
/// A new token ends the one before it. A retry of the same request makes a new token too, so a handler that
/// died after its mail sends a second one, and the link of that one works. Nothing is sent, and the answer is
/// `Ok`, for a request that is older than 30 minutes or than one that was answered already, for one from before
/// the sessions of the account were ended, and for an account that is not active staff any more.
///
/// # Errors
/// When no mailer is set, the database fails or the mailer does; none carries the address or the token.
pub async fn send_staff_password_reset(
    auth: &Auth,
    user: Uuid,
    requested_at: DateTime<Utc>,
) -> Result<(), String> {
    let mailer = mailer(auth).map_err(|e| e.message)?;
    let now = Utc::now();
    if requested_at < now - Duration::minutes(VALID_MINUTES) {
        tracing::warn!(user_id = %user, "a request for a new staff password is too old to answer");
        return Ok(());
    }
    let token = crypto::new_token();
    let expires_at = now + Duration::minutes(VALID_MINUTES);
    let row: Option<(String, Option<String>)> = kit_db::sqlx::query_as(
        "WITH active AS (
           SELECT id, locale FROM auth.users WHERE id = $1 AND status = 'active' FOR SHARE)
         UPDATE auth.staff_credentials c SET reset_hash = $2, reset_expires_at = $3,
                reset_requested_at = $4
           FROM active WHERE c.user_id = active.id
            AND (c.reset_requested_at IS NULL OR c.reset_requested_at <= $4)
         RETURNING c.email, active.locale",
    )
    .bind(user)
    .bind(crypto::sha256(token.as_bytes()))
    .bind(expires_at)
    // An older request that runs late must not end the token of a newer one.
    .bind(requested_at)
    .fetch_optional(auth.db().pool())
    .await
    .map_err(|e| kit_db::Redacted(&e).to_string())?;
    let Some((to, locale)) = row else {
        return Ok(());
    };
    mailer
        .send(StaffPasswordMail::new(to, token, locale, expires_at))
        .await
}

/// Ends the open reset and the sign-in codes of `user`, and every request made so far: one that still waits in the
/// queue sends no mail.
pub(crate) async fn end_open(conn: &mut PgConnection, user: Uuid) -> Result<(), ApiError> {
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET reset_hash = NULL, reset_expires_at = NULL,
                reset_requested_at = clock_timestamp()
          WHERE user_id = $1",
    )
    .bind(user)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    kit_db::sqlx::query(
        "UPDATE auth.otp_challenges SET consumed_at = now()
          WHERE kind = 'email' AND value = (SELECT email FROM auth.staff_credentials WHERE user_id = $1)
            AND purpose = $2 AND consumed_at IS NULL",
    )
    .bind(user)
    .bind(crate::otp::STAFF_LOGIN)
    .execute(conn)
    .await
    .map(|_| ())
    .map_err(db_err)
}

pub(crate) async fn reset<S>(
    State(state): State<S>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<StaffPasswordReset>,
) -> Result<StatusCode, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    mailer(&auth)?;
    ratelimit::hit_client(&auth, &headers, "staff-reset", WINDOW, 30).await?;
    if !staff::password_acceptable(&body.new_password) {
        return Err(ApiError::validation().field("new_password", "password_too_short"));
    }
    let hash = crypto::sha256(body.token.as_bytes());
    // Before the password is hashed, which costs a core and memory.
    let known: bool = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.staff_credentials
                         WHERE reset_hash = $1 AND reset_expires_at > now())",
    )
    .bind(&hash)
    .fetch_one(auth.db().pool())
    .await
    .map_err(db_err)?;
    if !known {
        return Err(token_invalid());
    }
    let password_hash = staff::hash_in_slot(&body.new_password).await?;

    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    let row: Option<(Uuid, String)> = kit_db::sqlx::query_as(
        "SELECT u.id, c.email FROM auth.staff_credentials c JOIN auth.users u ON u.id = c.user_id
          WHERE c.reset_hash = $1 AND c.reset_expires_at > now() AND u.status = 'active'
            FOR UPDATE OF u, c",
    )
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    let (user, email) = row.ok_or_else(token_invalid)?;
    let revoked = replace(&auth, &mut tx, user, &password_hash).await?;
    staff::clear_email_throttle(&auth, &mut tx, &email)
        .await
        .map_err(db_err)?;
    let detail = json!({"sessions_revoked": revoked});
    audit(&mut tx, user, "staff.password_reset", "staff", user, detail).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Stores the new password hash, ends every session, API token, open sign-in and reset of the account, and
/// queues [`STAFF_PASSWORD_CHANGED`]; returns how many sessions ended. The caller holds the locks on the user
/// and the credentials, and audits.
pub(crate) async fn replace(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    password_hash: &str,
) -> Result<u64, ApiError> {
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET password_hash = $2, failed_count = 0,
                locked_until = NULL, updated_at = now(), password_changed_at = clock_timestamp()
          WHERE user_id = $1",
    )
    .bind(user)
    .bind(password_hash)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    let revoked = end_sessions(auth, conn, user).await?;
    staff::queue_aside(conn, STAFF_PASSWORD_CHANGED, user).await;
    Ok(revoked)
}
