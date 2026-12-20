//! A signed-in customer changes their own phone or e-mail (AUTH-16, SEC-30): a one-time code to
//! the NEW identifier proves possession, then the identity of that kind is replaced.
//!
//! A user at KYC level 2 cannot change either (403 `kyc_locked`: the verified identity is tied to
//! the contact data; support does it, decisions §44.1). With no KYC port wired nothing is locked
//! (tests, development); a failing port refuses (503 `kyc_unavailable`). The lock is checked
//! before a code is sent, before one is consumed and again inside the transaction that writes.

use axum::{
    Json,
    extract::{FromRef, Request, State},
    http::{HeaderMap, StatusCode},
};
use kit_db::{Uuid, sqlx::PgConnection};
use kit_http::{ApiError, JsonBody};

use crate::{
    Auth, Identifier, Me, OtpIdentifier, OtpRequested, OtpVerify, SessionInfo, me, otp, ratelimit,
    session,
};

/// The caller's customer session. A staff session is refused: its e-mail is also kept in
/// `staff_credentials`, and changing only the identity would desync the two.
fn session_of(req: &Request) -> Result<SessionInfo, ApiError> {
    let s = req
        .extensions()
        .get::<SessionInfo>()
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "not_authenticated",
                "Sign in required",
            )
        })?;
    if s.kind != "customer" {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "customer_session_required",
            "customer_session_required",
        ));
    }
    Ok(s)
}

/// Refuses a verified (level 2) user; a KYC failure refuses too.
pub(crate) async fn ensure_unlocked(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<(), ApiError> {
    let Some(kyc) = auth.0.kyc.as_deref() else {
        return Ok(());
    };
    match kyc.level(conn, user).await {
        Ok(level) if level >= ports::kyc::LEVEL_VERIFIED => {
            tracing::info!(user_id = %user, "contact change refused: kyc level 2");
            Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "kyc_locked",
                "Contact data is locked",
            ))
        }
        Ok(_) => Ok(()),
        Err(e) => {
            tracing::error!(error = %e, "kyc unreadable: contact change refused");
            Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "kyc_unavailable",
                "kyc_unavailable",
            )
            .retry_after(60))
        }
    }
}

fn parse(id: &OtpIdentifier) -> Result<Identifier, ApiError> {
    match id {
        OtpIdentifier::Phone { phone } => crate::normalize_phone(phone).map(Identifier::Phone),
        OtpIdentifier::Email { email } => crate::normalize_email(email).map(Identifier::Email),
    }
    .ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "identifier_invalid",
            "Invalid identifier",
        )
    })
}

/// `POST /me/contact/otp`: sends a code to the new phone or e-mail. The answer is the same
/// whether or not another account already uses it (the clash shows only after the code proves
/// possession).
pub(crate) async fn request<S>(
    State(state): State<S>,
    headers: HeaderMap,
    req: Request,
) -> Result<Json<OtpRequested>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let me = session_of(&req)?;
    let body = read_body::<OtpIdentifier>(req).await?;
    let id = parse(&body)?;
    {
        let mut conn = auth.db().pool().acquire().await.map_err(session::db_err)?;
        ensure_unlocked(&auth, &mut conn, me.user_id).await?;
    }
    otp::issue(&auth, &headers, &id, otp::CONTACT_CHANGE)
        .await
        .map(Json)
}

/// `POST /me/contact/verify`: checks the code and makes the identifier the user's phone or
/// e-mail (replacing the old one of that kind).
pub(crate) async fn verify<S>(
    State(state): State<S>,
    headers: HeaderMap,
    req: Request,
) -> Result<Json<Me>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&state);
    let who = session_of(&req)?;
    let body = read_body::<OtpVerify>(req).await?;
    let id = parse(&body.identifier)?;
    {
        let mut conn = auth.db().pool().acquire().await.map_err(session::db_err)?;
        ensure_unlocked(&auth, &mut conn, who.user_id).await?;
    }
    let p = auth.config().otp.clone();
    let ip = session::client_ip(&auth, &headers);
    ratelimit::hit(
        auth.db(),
        &format!("otp-verify-ip:{ip}"),
        3600,
        p.per_ip_per_hour * 4,
    )
    .await?;

    let tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    let mut tx = otp::consume(&auth, tx, &id, &body.code, otp::CONTACT_CHANGE).await?;
    // Again, on the writing transaction: a verification that landed since the first check wins.
    ensure_unlocked(&auth, &mut tx, who.user_id).await?;

    let owner: Option<Uuid> = kit_db::sqlx::query_scalar(
        "SELECT user_id FROM auth.identities WHERE kind = $1 AND value = $2",
    )
    .bind(id.kind())
    .bind(id.value())
    .fetch_optional(&mut *tx)
    .await
    .map_err(session::db_err)?;
    match owner {
        Some(o) if o == who.user_id => {}
        Some(_) => return Err(in_use()),
        None => {
            kit_db::sqlx::query("DELETE FROM auth.identities WHERE user_id = $1 AND kind = $2")
                .bind(who.user_id)
                .bind(id.kind())
                .execute(&mut *tx)
                .await
                .map_err(session::db_err)?;
            let identity = kit_db::new_id();
            let inserted = kit_db::sqlx::query(
                "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
                 VALUES ($1, $2, $3, $4, now())",
            )
            .bind(identity)
            .bind(who.user_id)
            .bind(id.kind())
            .bind(id.value())
            .execute(&mut *tx)
            .await;
            if let Err(e) = inserted {
                // A concurrent claim of the same identifier hits the UNIQUE (kind, value).
                if e.as_database_error().and_then(|d| d.code()).as_deref() == Some("23505") {
                    return Err(in_use());
                }
                return Err(session::db_err(e));
            }
            // Outbox, same transaction: the event exists exactly when the change does. It
            // names the user and the kind only, never an identifier value.
            kit_jobs::enqueue(
                &mut *tx,
                kit_jobs::Job::new(
                    CONTACT_CHANGED,
                    serde_json::json!({"user_id": who.user_id, "kind": id.kind()}),
                )
                .dedupe_key(format!("{CONTACT_CHANGED}:{identity}")),
            )
            .await
            .map_err(session::db_err)?;
        }
    }
    tx.commit().await.map_err(session::db_err)?;
    tracing::info!(user_id = %who.user_id, kind = id.kind(), "contact changed");
    Ok(Json(me::build_me(&auth, who.user_id, &who.kind).await?))
}

/// Outbox event kind enqueued when a customer changes their phone or e-mail.
pub const CONTACT_CHANGED: &str = "auth.contact_changed";

fn in_use() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "identifier_in_use",
        "identifier_in_use",
    )
}

/// The JSON body of a request whose other parts were already read.
async fn read_body<T: serde::de::DeserializeOwned>(req: Request) -> Result<T, ApiError> {
    use axum::extract::FromRequest;
    JsonBody::<T>::from_request(req, &())
        .await
        .map(|JsonBody(v)| v)
}
