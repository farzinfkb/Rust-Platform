//! A signed-in customer changes their own phone or e-mail: a one-time code to
//! the NEW identifier proves possession, then the identity of that kind is replaced.
//!
//! A user at KYC level 2 cannot change either (403 `kyc_locked`: the verified identity is tied to
//! the contact data; support does it). With no KYC port wired nothing is locked
//! (tests, development); a failing port refuses (503 `kyc_unavailable`). The lock is checked
//! before a code is sent, before one is consumed and again before the change is written.
//!
//! The new contact is a way into the account, so a change made from a stolen session must not go
//! unnoticed: every other session of the user ends, and the old e-mail (after a phone change, the
//! e-mail on file) gets a notice through `auth.contact_changed`, whose `notice_id` the mailer
//! hands to `ContactNoticePort`. The change runs with the user row locked, so two changes, or a
//! change and an erasure, happen one after the other.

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

/// Refuses a staff account whatever kind of session it uses: its e-mail is also kept in
/// `staff_credentials`, and changing only the identity would desync the two.
async fn ensure_customer(conn: &mut PgConnection, user: Uuid) -> Result<(), ApiError> {
    if crate::deletion::is_staff(conn, user).await? {
        return Err(session::customer_required());
    }
    Ok(())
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
    let me = session::customer(&req)?;
    let body = read_body::<OtpIdentifier>(req).await?;
    let id = parse(&body)?;
    {
        let mut conn = auth.db().pool().acquire().await.map_err(session::db_err)?;
        ensure_customer(&mut conn, me.user_id).await?;
        ensure_unlocked(&auth, &mut conn, me.user_id).await?;
    }
    otp::issue(&auth, &headers, &id, otp::CONTACT_CHANGE, Some(me.user_id))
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
    let who = session::customer(&req)?;
    let body = read_body::<OtpVerify>(req).await?;
    let id = parse(&body.identifier)?;
    let p = auth.config().otp.clone();
    let ip = ratelimit::client_tag(&auth, &headers);
    ratelimit::hit(
        auth.db(),
        &format!("otp-verify-ip:{ip}"),
        3600,
        p.per_ip_per_hour * 4,
    )
    .await?;

    let mut tx = auth.db().pool().begin().await.map_err(session::db_err)?;
    session::lock_open(&auth, &mut tx, who.user_id, who.id).await?;
    ensure_customer(&mut tx, who.user_id).await?;
    ensure_unlocked(&auth, &mut tx, who.user_id).await?;
    let mut tx = otp::consume(
        &auth,
        &headers,
        tx,
        &id,
        &body.code,
        otp::CONTACT_CHANGE,
        Some(who.user_id),
    )
    .await?;
    // Again: a verification that landed while the code was checked wins.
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
        // Already theirs, perhaps never proven (an imported account): now it is.
        Some(o) if o == who.user_id => {
            kit_db::sqlx::query(
                "UPDATE auth.identities SET verified_at = now()
                  WHERE kind = $1 AND value = $2 AND verified_at IS NULL",
            )
            .bind(id.kind())
            .bind(id.value())
            .execute(&mut *tx)
            .await
            .map_err(session::db_err)?;
        }
        Some(_) => return Err(in_use()),
        None => replace_identity(&mut tx, &who, &id).await?,
    }
    tx.commit().await.map_err(session::db_err)?;
    tracing::info!(user_id = %who.user_id, kind = id.kind(), "contact changed");
    Ok(Json(me::build_me(&auth, who.user_id, &who.kind).await?))
}

/// Makes `id` the caller's identity of its kind, ends their other sessions and queues the notice.
/// The caller holds the user row's lock.
async fn replace_identity(
    conn: &mut PgConnection,
    who: &SessionInfo,
    id: &Identifier,
) -> Result<(), ApiError> {
    let db = session::db_err;
    let user = who.user_id;
    let old: Vec<String> = kit_db::sqlx::query_scalar(
        "DELETE FROM auth.identities WHERE user_id = $1 AND kind = $2 RETURNING value",
    )
    .bind(user)
    .bind(id.kind())
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    let inserted = kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
         VALUES ($1, $2, $3, $4, now())",
    )
    .bind(kit_db::new_id())
    .bind(user)
    .bind(id.kind())
    .bind(id.value())
    .execute(&mut *conn)
    .await;
    if let Err(e) = inserted {
        // A concurrent claim of the same identifier hits the UNIQUE (kind, value).
        if crate::admin::is_unique_violation(&e) {
            return Err(in_use());
        }
        return Err(db(e));
    }
    end_other_sessions(conn, who).await?;
    queue_notice(conn, user, id.kind(), old.into_iter().next()).await
}

/// Ends every session of the caller but the one they are using: after a change of the ways in, only
/// the person who made it stays signed in.
pub(crate) async fn end_other_sessions(
    conn: &mut PgConnection,
    who: &SessionInfo,
) -> Result<(), ApiError> {
    kit_db::sqlx::query(
        "UPDATE auth.sessions SET revoked_at = now()
          WHERE user_id = $1 AND id <> $2 AND revoked_at IS NULL",
    )
    .bind(who.user_id)
    .bind(who.id)
    .execute(conn)
    .await
    .map(|_| ())
    .map_err(session::db_err)
}

/// Stores the notice about a change of `kind` (`phone`, `email` or `google`) and queues
/// [`CONTACT_CHANGED`] for it, on the change's transaction.
pub(crate) async fn queue_notice(
    conn: &mut PgConnection,
    user: Uuid,
    kind: &str,
    old: Option<String>,
) -> Result<(), ApiError> {
    let (notice, _) = store_notice(conn, user, kind, old).await?;
    // Outbox, same transaction: the event exists exactly when the change does. It holds ids and
    // the kind only, never an identifier value.
    kit_jobs::enqueue(
        &mut *conn,
        kit_jobs::Job::new(
            CONTACT_CHANGED,
            serde_json::json!({"notice_id": notice, "user_id": user, "kind": kind}),
        )
        .dedupe_key(format!("{CONTACT_CHANGED}:{notice}")),
    )
    .await
    .map_err(session::db_err)?;
    Ok(())
}

/// Stores who is told about a contact change of `user` and returns the notice id and whether there
/// is an address. After an e-mail change that is the old e-mail (`old`). An old phone cannot be
/// reached until SMS notices exist, so after any other change the e-mail on file is told, if any.
pub(crate) async fn store_notice(
    conn: &mut PgConnection,
    user: Uuid,
    kind: &str,
    old: Option<String>,
) -> Result<(Uuid, bool), ApiError> {
    let email: Option<String> = if kind == "email" {
        old
    } else {
        kit_db::sqlx::query_scalar(
            "SELECT value FROM auth.identities
              WHERE user_id = $1 AND kind = 'email' AND verified_at IS NOT NULL
              ORDER BY created_at LIMIT 1",
        )
        .bind(user)
        .fetch_optional(&mut *conn)
        .await
        .map_err(session::db_err)?
    };
    let notice = kit_db::new_id();
    kit_db::sqlx::query(
        "INSERT INTO auth.contact_notices (id, user_id, kind, email) VALUES ($1, $2, $3, $4)",
    )
    .bind(notice)
    .bind(user)
    .bind(kind)
    .bind(&email)
    .execute(&mut *conn)
    .await
    .map_err(session::db_err)?;
    Ok((notice, email.is_some()))
}

/// Outbox event kind enqueued when a customer changes their phone or e-mail or links a Google
/// account. Payload `{notice_id, user_id, kind}` (`kind` is `phone`, `email` or `google`; never a
/// value). The host mails the notice to the
/// address `ContactNoticePort::pending` gives for `notice_id`, then calls `complete`.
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
