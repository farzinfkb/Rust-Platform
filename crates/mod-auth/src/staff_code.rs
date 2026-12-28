//! Staff sign-in with a code sent by e-mail in place of the password. The second factor is asked for as always.
//!
//! The request stores a code that nobody can know, for any address, and queues [`STAFF_CODE_REQUESTED`] when the
//! address is one of an active staff account. The host's handler calls [`send_staff_code`], which makes the real
//! code when the mail goes out. So the code is never in the queue, and wrong codes count the same and get the same
//! answers whether or not the account exists.

use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, StatusCode},
};
use chrono::{DateTime, Utc};
use kit_db::{Uuid, sqlx::PgConnection};
use kit_http::{ApiError, JsonBody};
use serde_json::{Value, json};

use crate::{
    Auth, Identifier, OtpRequested, StaffChallenge, StaffCodeRequest, StaffCodeVerify, crypto, otp,
    ratelimit, session::db_err, staff_first_factor,
};

/// Outbox event kind: somebody asked for a sign-in code of an active staff account. Payload `{request_id}`. Hand it
/// to [`send_staff_code`].
pub const STAFF_CODE_REQUESTED: &str = "auth.staff_code_requested";

/// Seconds a code can be used, from the request on. Longer than a code by SMS: a mail may take minutes.
const VALID_SECONDS: i64 = 600;
/// How the audit log names this first factor.
const METHOD: &str = "email_code";

/// What the host needs to write the mail. `Debug` hides the address and the code.
#[non_exhaustive]
pub struct StaffCodeMail {
    /// Address of the account.
    pub to: String,
    /// The code for `POST /auth/staff/code/verify`; never log or store it.
    pub code: String,
    /// Language the person has chosen (`fa`, `en` or `ar`), if any.
    pub locale: Option<String>,
    /// When the code stops working.
    pub expires_at: DateTime<Utc>,
}

impl StaffCodeMail {
    /// A mail as the module makes it, for the tests of a host's mailer.
    pub fn new(
        to: impl Into<String>,
        code: impl Into<String>,
        locale: Option<String>,
        expires_at: DateTime<Utc>,
    ) -> Self {
        Self {
            to: to.into(),
            code: code.into(),
            locale,
            expires_at,
        }
    }
}

impl std::fmt::Debug for StaffCodeMail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaffCodeMail")
            .field("locale", &self.locale)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Delivery of the sign-in codes of staff, implemented by the app.
#[async_trait::async_trait]
pub trait StaffCodeMailer: Send + Sync {
    /// Sends the mail. The error ends up in logs: it must contain neither the address nor the code.
    async fn send(&self, mail: StaffCodeMail) -> Result<(), String>;
}

fn mailer(auth: &Auth) -> Result<&Arc<dyn StaffCodeMailer>, ApiError> {
    auth.0.staff_code_mailer.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "staff_code_unavailable",
            "Signing in with a code by e-mail is not available",
        )
    })
}

fn address(email: &str) -> Result<Identifier, ApiError> {
    crate::normalize_email(email)
        .map(Identifier::Email)
        .ok_or_else(|| ApiError::validation().field("email", "email_invalid"))
}

pub(crate) async fn request<S>(
    State(state): State<S>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<StaffCodeRequest>,
) -> Result<Json<OtpRequested>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    mailer(&auth)?;
    let id = address(&body.email)?;
    let network = otp::limit_requests(&auth, &headers, &id).await?;

    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    let request = kit_db::new_id();
    let code = otp::NewCode {
        challenge: request,
        // The hash of no code: until the mail is made, nothing matches it.
        hash: crypto::random_bytes::<32>().to_vec(),
        ttl_seconds: VALID_SECONDS,
        purpose: otp::STAFF_LOGIN,
        user: None,
        network: &network,
    };
    // One code for each network that asks. A code is good for longer than one of a customer, and with many open at once
    // the wrong guesses of a single stranger would use up the limit for everybody.
    kit_db::sqlx::query(
        "DELETE FROM auth.otp_challenges
          WHERE kind = $1 AND value = $2 AND purpose = $3 AND network = $4",
    )
    .bind(id.kind())
    .bind(id.value())
    .bind(otp::STAFF_LOGIN)
    .bind(&network)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    otp::store(&mut tx, &id, code).await?;
    let known: bool = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.staff_credentials c JOIN auth.users u ON u.id = c.user_id
                         WHERE c.email = $1 AND u.status = 'active')",
    )
    .bind(id.value())
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    if known {
        let job = kit_jobs::Job::new(STAFF_CODE_REQUESTED, json!({"request_id": request}));
        kit_jobs::enqueue(&mut *tx, job).await.map_err(db_err)?;
    } else {
        // One write like the event, so the time does not tell.
        let key = format!("staff-code-unknown:{}", otp::subject(&auth, &id));
        ratelimit::count(&mut tx, &key, std::time::Duration::from_secs(3600), 1).await?;
    }
    tx.commit().await.map_err(db_err)?;
    Ok(Json(OtpRequested {
        cooldown_seconds: auth.config().otp.cooldown_seconds,
        expires_in: VALID_SECONDS,
        length: auth.config().otp.length,
        channel: id.channel().into(),
    }))
}

/// Makes the code of a request, stores its hash and hands the code to the [`StaffCodeMailer`]. Call it from the
/// handler of [`STAFF_CODE_REQUESTED`] with the `request_id` of its payload.
///
/// A retry makes a new code for the same request, so a handler that died after its mail sends a second one, and the
/// code of that one works. Nothing is sent, and the answer is `Ok`, for a request that is unknown, used, older than
/// 10 minutes, or followed by another one from the same network, for one from before the sessions of the account were ended, and for an account that is not active staff
/// any more.
///
/// # Errors
/// When no mailer is set, the database fails or the mailer does; none carries the address or the code.
pub async fn send_staff_code(auth: &Auth, request: Uuid) -> Result<(), String> {
    let mailer = mailer(auth).map_err(|e| e.message)?;
    let code = otp::new_code(auth);
    let row: Option<(String, Option<String>, DateTime<Utc>)> = kit_db::sqlx::query_as(
        "UPDATE auth.otp_challenges o SET code_hash = $2
           FROM auth.staff_credentials c JOIN auth.users u ON u.id = c.user_id
          WHERE o.id = $1 AND o.purpose = $3 AND o.kind = 'email' AND o.consumed_at IS NULL
            AND o.expires_at > now() AND c.email = o.value AND u.status = 'active'
         RETURNING c.email, u.locale, o.expires_at",
    )
    .bind(request)
    .bind(otp::code_hash(auth, request, &code))
    .bind(otp::STAFF_LOGIN)
    .fetch_optional(auth.db().pool())
    .await
    .map_err(|e| kit_db::Redacted(&e).to_string())?;
    let Some((to, locale, expires_at)) = row else {
        return Ok(());
    };
    mailer
        .send(StaffCodeMail::new(to, code, locale, expires_at))
        .await
}

pub(crate) async fn verify<S>(
    State(state): State<S>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<StaffCodeVerify>,
) -> Result<Json<StaffChallenge>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    mailer(&auth)?;
    let id = address(&body.email)?;
    otp::limit_checks(&auth, &headers).await?;

    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    crate::account::lock_owner(&mut tx, id.kind(), id.value()).await?;
    let mut tx = otp::consume(&auth, &headers, tx, &id, &body.code, otp::STAFF_LOGIN, None)
        .await
        .map_err(one_refusal)?;
    let staff: Option<Uuid> =
        kit_db::sqlx::query_scalar("SELECT user_id FROM auth.staff_credentials WHERE email = $1")
            .bind(id.value())
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
    let staff = staff.ok_or_else(|| otp::otp_error("otp_invalid"))?;
    let challenge = staff_first_factor::open_own(&auth, &mut tx, staff, METHOD)
        .await
        .map_err(one_refusal)?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(challenge))
}

/// One answer for a wrong code, none open and an account that may not sign in: the difference would tell when the
/// owner of the address has signed in, and so that there is an account.
fn one_refusal(e: ApiError) -> ApiError {
    if e.status == StatusCode::UNPROCESSABLE_ENTITY {
        otp::otp_error("otp_invalid")
    } else {
        e
    }
}

/// Ends the codes sent to `email`, and the requests for one that still wait in the queue.
pub(crate) async fn end_codes(conn: &mut PgConnection, email: &str) -> Result<(), ApiError> {
    kit_db::sqlx::query(
        "UPDATE auth.otp_challenges SET consumed_at = now()
          WHERE kind = 'email' AND value = $1 AND purpose = $2 AND consumed_at IS NULL",
    )
    .bind(email)
    .bind(otp::STAFF_LOGIN)
    .execute(conn)
    .await
    .map(|_| ())
    .map_err(db_err)
}

pub(crate) fn requested_example() -> Value {
    json!({"cooldown_seconds": 60, "expires_in": VALID_SECONDS, "length": 6, "channel": "email"})
}
