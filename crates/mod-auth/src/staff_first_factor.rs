//! Staff sign-in that the host has checked, such as by a message from a linked Telegram account.
//!
//! [`open_staff_sign_in`] takes the place of the password only: the second factor is asked for as always.
//! [`open_staff_session`] opens the session at once. It is off until the host turns it on, because whoever holds
//! the host's factor then holds the account.

use axum::{
    http::{HeaderMap, HeaderName, HeaderValue},
    response::AppendHeaders,
};
use chrono::{DateTime, Utc};
use kit_db::{
    Uuid,
    sqlx::{Connection, PgConnection},
};
use kit_http::ApiError;
use serde_json::json;

use crate::{
    Auth, StaffChallenge,
    admin::audit,
    ratelimit,
    session::{self, db_err},
    staff,
};

/// Counts the sign-ins opened for `user` without a password: by the host, and with a code by e-mail.
pub(crate) fn open_key(user: Uuid) -> String {
    format!("staff-open:{user}")
}

/// Such sign-ins of one account in [`OPEN_WINDOW`]. Each writes an audit row that cannot be
/// deleted, so somebody who holds only the first factor must not be able to write them without end.
pub(crate) const OPEN_LIMIT: u32 = 30;
pub(crate) const OPEN_WINDOW: std::time::Duration = std::time::Duration::from_secs(3600);

/// Opens the sign-in of `staff` as the password step does, after the host has checked another first
/// factor. The answer is for `POST /auth/staff/totp` or the passkey routes, which finish it.
///
/// `method` names that factor in the audit log (`staff.first_factor`): a constant such as `"telegram"`. `"email_code"` is
/// the name of the code that this module sends itself.
///
/// The host answers for the first factor: the link between it and the account, that the proof is fresh and
/// used once, and that the challenge reaches only the browser that asked to sign in. Call this in the
/// transaction that uses up the proof, so that both hold or neither does. The messages of the errors speak of
/// a password; show your own.
///
/// # Errors
/// 422 `credentials_invalid` for an id that is not a staff account, and for an account that is disabled or
/// locked; 429 `rate_limited` after too many failed second factors, or more than 30 openings in an hour;
/// 500 when the database fails. Nothing is written then.
pub async fn open_staff_sign_in(
    auth: &Auth,
    conn: &mut PgConnection,
    staff: Uuid,
    method: &'static str,
) -> Result<StaffChallenge, ApiError> {
    // A savepoint when the caller has a transaction: the locks hold until the challenge is stored.
    let mut tx = conn.begin().await.map_err(db_err)?;
    let opened = open(auth, &mut tx, staff, method, Some(method)).await;
    // Awaited also after a refusal: a dropped transaction keeps its locks until the connection is used again.
    match opened {
        Ok(_) => tx.commit().await,
        Err(_) => tx.rollback().await,
    }
    .map_err(db_err)?;
    opened
}

/// [`open_staff_sign_in`] after a first factor that this module has checked. The sign-in does not count as one of the
/// host. The caller rolls its transaction back after an error.
pub(crate) async fn open_own(
    auth: &Auth,
    conn: &mut PgConnection,
    staff: Uuid,
    method: &'static str,
) -> Result<StaffChallenge, ApiError> {
    open(auth, conn, staff, method, None).await
}

/// `method` is for the audit log, `of_host` stays with the sign-in.
async fn open(
    auth: &Auth,
    conn: &mut PgConnection,
    staff: Uuid,
    method: &'static str,
    of_host: Option<&'static str>,
) -> Result<StaffChallenge, ApiError> {
    usable(conn, staff).await?;
    let challenge = staff::open_challenge(auth, conn, staff, of_host).await?;
    let detail = json!({"method": method});
    audit(conn, staff, "staff.first_factor", "staff", staff, detail).await?;
    Ok(challenge)
}

/// Locks the account, user row first, and refuses one that may not sign in now. Counts the opening.
async fn usable(conn: &mut PgConnection, staff: Uuid) -> Result<(), ApiError> {
    let usable: Option<bool> = kit_db::sqlx::query_scalar(
        "SELECT u.status = 'active' AND COALESCE(c.locked_until <= now(), true)
           FROM auth.users u JOIN auth.staff_credentials c ON c.user_id = u.id
          WHERE u.id = $1 FOR SHARE OF u FOR UPDATE OF c",
    )
    .bind(staff)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    if usable != Some(true) {
        return Err(staff::invalid());
    }
    staff::refuse_spent_factors(conn, staff).await?;
    ratelimit::hit_in(conn, &open_key(staff), OPEN_WINDOW, OPEN_LIMIT).await
}

/// A staff session the host has opened. Its cookies go into the answer to the browser that signs in.
#[must_use = "without its cookies nobody can use the session"]
pub struct StaffSession {
    cookies: AppendHeaders<[(HeaderName, HeaderValue); 2]>,
}

impl StaffSession {
    /// The session cookie and a new CSRF cookie, as a part of the response.
    pub fn into_cookies(self) -> AppendHeaders<[(HeaderName, HeaderValue); 2]> {
        self.cookies
    }
}

/// Hides the cookies: they hold the session token.
impl std::fmt::Debug for StaffSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaffSession").finish_non_exhaustive()
    }
}

/// Signs `staff` in without a password and without a second factor, after the host has checked the person in a
/// way of its own. A full staff session: whoever can pass the host's check has everything the account may do.
/// Needs [`Auth::with_host_staff_sessions`].
///
/// `method` is kept with the session and in the audit log (`staff.host_session`): a constant such as
/// `"telegram"`. When the link behind it is gone, end what it opened with [`end_staff_sessions`].
/// `linked_at` is when the host linked its factor to the account, by the clock of the database. A link from before
/// the last new authenticator or e-mail of the account is refused: those take the account back from
/// whoever held it, also while the host has not removed the link yet. When you make a link, ask for the
/// password with [`confirm_staff_password`](crate::confirm_staff_password) and take the time from
/// [`lock_open_staff_session`](crate::lock_open_staff_session): a session that a recovery is ending must not leave a
/// new link behind.
/// `headers` are those of the browser's request, for the list of devices.
///
/// The host answers for what [`open_staff_sign_in`] names, and tells the person about every such sign-in in
/// another place. Call this in the transaction that uses up the proof, and send the cookies after its commit.
/// Lock the row of the link in it: a link that is removed at the same moment must not open a session afterwards.
///
/// # Errors
/// Those of [`open_staff_sign_in`], with the same limits; 422 `credentials_invalid` for a link that is too old, and 500 when the host has not turned it on.
pub async fn open_staff_session(
    auth: &Auth,
    conn: &mut PgConnection,
    staff: Uuid,
    method: &'static str,
    linked_at: DateTime<Utc>,
    headers: &HeaderMap,
) -> Result<StaffSession, ApiError> {
    if !auth.0.host_staff_sessions {
        tracing::error!("open_staff_session needs Auth::with_host_staff_sessions");
        return Err(ApiError::internal());
    }
    let mut tx = conn.begin().await.map_err(db_err)?;
    let opened = open_session(auth, &mut tx, staff, method, linked_at, headers).await;
    match opened {
        Ok(_) => tx.commit().await,
        Err(_) => tx.rollback().await,
    }
    .map_err(db_err)?;
    opened
}

async fn open_session(
    auth: &Auth,
    conn: &mut PgConnection,
    staff: Uuid,
    method: &'static str,
    linked_at: DateTime<Utc>,
    headers: &HeaderMap,
) -> Result<StaffSession, ApiError> {
    usable(conn, staff).await?;
    // Read under the lock that `usable` took.
    let current: bool = kit_db::sqlx::query_scalar(
        "SELECT COALESCE(recovered_at < $2, true) FROM auth.staff_credentials WHERE user_id = $1",
    )
    .bind(staff)
    .bind(linked_at)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    if !current {
        return Err(staff::invalid());
    }
    let token = session::create_by(conn, auth, staff, "staff", Some(method), headers).await?;
    let detail = json!({"method": method});
    audit(conn, staff, "staff.host_session", "staff", staff, detail).await?;
    Ok(StaffSession {
        cookies: session::session_cookies(auth, &token, "staff"),
    })
}

/// When the password, the authenticator or the e-mail of `staff` was last replaced, by the person, a colleague or the
/// CLI; `None` when none of them was, or for an account without staff credentials. Passkeys do not count.
///
/// For a host whose links must not outlive a new password: [`open_staff_session`] refuses a link from before a new
/// authenticator or e-mail, but not one from before a new password. A link holds only when its time, taken from
/// [`lock_open_staff_session`](crate::lock_open_staff_session), is later than this one; an equal time is too old. This time
/// commits with the change itself, so it is there also when the event about the change could not be queued.
///
/// Ask after [`open_staff_session`] or [`open_staff_sign_in`] in the same transaction: the account is locked then, and no
/// change can slip in between. Roll that transaction back when the link is too old, or the session stays.
///
/// A new authenticator or e-mail counts from v0.5.1 on, and a new password as far back as the audit log goes, where it
/// has the start of its transaction. While
/// a version before this function still runs beside this one, the new passwords it sets have no time.
///
/// # Errors
/// 500 when the database fails.
pub async fn staff_credentials_changed_at(
    conn: &mut PgConnection,
    staff: Uuid,
) -> Result<Option<DateTime<Utc>>, ApiError> {
    let changed: Option<Option<DateTime<Utc>>> = kit_db::sqlx::query_scalar(
        "SELECT GREATEST(password_changed_at, recovered_at) FROM auth.staff_credentials WHERE user_id = $1",
    )
    .bind(staff)
    .fetch_optional(conn)
    .await
    .map_err(db_err)?;
    Ok(changed.flatten())
}

/// Ends the sessions of `staff` that began with this `method` of the host, by [`open_staff_session`] or
/// [`open_staff_sign_in`], and its sign-ins that still wait for a second factor. Returns how many sessions ended. Other
/// sessions and the API tokens stay. Call it in the transaction that removes the link, after the link's row is
/// deleted or locked: a sign-in takes the locks in that order too. The host audits it.
///
/// Sign-ins from before v0.5.1 carry no method and stay; [`revoke_staff_sessions`](crate::revoke_staff_sessions)
/// ends all sessions of an account.
///
/// # Errors
/// 500 when the database fails.
pub async fn end_staff_sessions(
    conn: &mut PgConnection,
    staff: Uuid,
    method: &'static str,
) -> Result<u64, ApiError> {
    let mut tx = conn.begin().await.map_err(db_err)?;
    // A sign-in at the same moment holds this row: it is seen below, or finds the link gone.
    kit_db::sqlx::query("SELECT 1 FROM auth.users WHERE id = $1 FOR UPDATE")
        .bind(staff)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    kit_db::sqlx::query("DELETE FROM auth.staff_challenges WHERE user_id = $1 AND method = $2")
        .bind(staff)
        .bind(method)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    let ended = kit_db::sqlx::query(
        "UPDATE auth.sessions SET revoked_at = now()
          WHERE user_id = $1 AND method = $2 AND revoked_at IS NULL AND expires_at > now()",
    )
    .bind(staff)
    .bind(method)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?
    .rows_affected();
    tx.commit().await.map_err(db_err)?;
    Ok(ended)
}
