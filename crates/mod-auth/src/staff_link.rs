//! What a host asks before something dangerous, such as linking a sign-in method of its own to a staff account: the
//! current password or a code of the authenticator app, and that the session which asks is still open at the moment the link is made.

use chrono::{DateTime, Utc};
use kit_db::{Uuid, sqlx::PgConnection};
use kit_http::ApiError;

use crate::{
    Auth, ratelimit,
    session::{self, SessionInfo, db_err},
    staff, webauthn,
};

/// Password checks of one account: in 15 minutes, and in a day.
const LIMITS: [(&str, i64, i64); 2] = [
    ("staff-confirm", 900, 10),
    ("staff-confirm-day", 86_400, 30),
];

/// Checks the current password of the staff account behind `session`, before something that a taken-over session
/// must not do alone, such as linking a new way to sign in. Opens no session and no sign-in.
///
/// Right or wrong, it counts: 10 checks in 15 minutes and 30 a day for one account, apart from the limits of the
/// sign-in, which a taken-over session could otherwise use up. A password proves nothing about later: in the
/// transaction that makes the link, call [`lock_open_staff_session`], which a password changed since then fails.
/// Do not hold a transaction open during this call: it takes connections of its own.
///
/// # Errors
/// 422 `password_invalid` for a wrong password; 401 `not_authenticated` for a session that has ended or is not a
/// staff session, and for an account that is disabled; 429 `rate_limited` over the limit; 500 when the database fails.
pub async fn confirm_staff_password(
    auth: &Auth,
    session: &SessionInfo,
    password: &str,
) -> Result<(), ApiError> {
    let user = session.user_id;
    let mut conn = auth.db().pool().acquire().await.map_err(db_err)?;
    require_staff(auth, &mut conn, user, session.id).await?;
    let hash: String = kit_db::sqlx::query_scalar(
        "SELECT c.password_hash FROM auth.staff_credentials c JOIN auth.users u ON u.id = c.user_id
          WHERE c.user_id = $1 AND u.status = 'active'",
    )
    .bind(user)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?
    .ok_or_else(session::signed_out)?;
    // The hash below takes a while: nobody waits for this connection meanwhile.
    drop(conn);
    for (name, window, limit) in LIMITS {
        ratelimit::hit(auth.db(), &format!("{name}:{user}"), window, limit).await?;
    }
    if staff::password_matches(hash, password.to_owned()).await? {
        return Ok(());
    }
    staff::count_wrong_password(auth, user).await?;
    Err(ApiError::new(
        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        "password_invalid",
        "The password is not correct",
    ))
}

/// Checks a code of the authenticator app of the staff account behind `session`, before something dangerous. Opens
/// no session and no sign-in.
///
/// A code works once: not again here, and not if the sign-in or another check has used it, or a later one, before. So
/// after a sign-in the person waits for the next code, up to 30 seconds. Right or wrong, each check counts: 10 in 15
/// minutes and 30 a day for one account, together with the checks that this crate makes before it adds a passkey or an
/// API token. The limits of the sign-in are apart, for a taken-over session could otherwise lock the person out.
///
/// It works on a transaction of its own, which has ended when it returns: in one of the caller, a rollback would make
/// a used code good again. Do not hold a transaction open during this call. A code proves nothing about later: in the
/// transaction of the dangerous action, call [`lock_open_staff_session`], which a session that has ended since fails.
///
/// # Errors
/// 422 `totp_invalid` for a wrong or used code; 401 `not_authenticated` for a session that has ended or is not a staff
/// session, and for an account that is not active; 429 `rate_limited` over the limit; 500 when the database fails.
pub async fn confirm_staff_totp(
    auth: &Auth,
    session: &SessionInfo,
    code: &str,
) -> Result<(), ApiError> {
    let user = session.user_id;
    let mut conn = auth.db().pool().acquire().await.map_err(db_err)?;
    require_staff(auth, &mut conn, user, session.id).await?;
    drop(conn);
    webauthn::step_up_limit(auth, user).await?;
    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    lock_open_staff_session(auth, &mut tx, user, session.id).await?;
    webauthn::step_up(auth, &mut tx, user, code).await?;
    tx.commit().await.map_err(db_err)
}

/// A staff session that is open, as [`lock_open_staff_session`] found it.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct OpenStaffSession {
    /// The staff account.
    pub staff: Uuid,
    /// The session that asks.
    pub session_id: Uuid,
    /// The clock of the database under the lock: the `linked_at` of a link made in this transaction.
    pub now: DateTime<Utc>,
}

/// Locks the account `staff` and checks that it is active and that `session_id` is a staff session of it which is still
/// open, its longest idle time and age included. Call it in the transaction that makes a link for
/// [`open_staff_session`](crate::open_staff_session), and store `now` as its `linked_at`: a recovery at the same moment
/// has either ended the session already, or comes later and makes the link too old.
///
/// The ids may be ones the host stored when the person asked: everything about the session is read here. Lock the rows of
/// the host first, such as the link, then call this: a sign-in and [`end_staff_sessions`](crate::end_staff_sessions) take
/// the locks in that order too. The lock holds until the transaction ends. The transaction must be `READ COMMITTED`, as
/// PostgreSQL starts them: a stricter one looks at the session as it was before the lock.
///
/// # Errors
/// 401 `not_authenticated` when the session has ended or is not a staff session, and for an account that is not
/// active; 500 when the database fails.
pub async fn lock_open_staff_session(
    auth: &Auth,
    conn: &mut PgConnection,
    staff: Uuid,
    session_id: Uuid,
) -> Result<OpenStaffSession, ApiError> {
    let status: Option<String> =
        kit_db::sqlx::query_scalar("SELECT status FROM auth.users WHERE id = $1 FOR UPDATE")
            .bind(staff)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?;
    if status.as_deref() != Some("active") {
        return Err(session::signed_out());
    }
    require_staff(auth, conn, staff, session_id).await?;
    let now = kit_db::sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(conn)
        .await
        .map_err(db_err)?;
    Ok(OpenStaffSession {
        staff,
        session_id,
        now,
    })
}

/// Refuses a session that is not an open staff session. Its kind is read again, not taken from the caller.
async fn require_staff(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    session: Uuid,
) -> Result<(), ApiError> {
    let kind = session::open_kind(auth, conn, user, session).await?;
    if kind.as_deref() == Some("staff") {
        Ok(())
    } else {
        Err(session::signed_out())
    }
}
