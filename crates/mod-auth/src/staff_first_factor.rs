//! Staff sign-in whose first factor the host has checked, such as a message from a linked Telegram
//! account. It takes the place of the password only: the second factor is asked for as always.

use kit_db::{
    Uuid,
    sqlx::{Connection, PgConnection},
};
use kit_http::ApiError;
use serde_json::json;

use crate::{Auth, StaffChallenge, admin::audit, ratelimit, session::db_err, staff};

/// Counts the sign-ins the host opened for `user`.
pub(crate) fn open_key(user: Uuid) -> String {
    format!("staff-open:{user}")
}

/// Sign-ins the host may open for one account in [`OPEN_WINDOW`]. Each writes an audit row that cannot be
/// deleted, so somebody who holds only the first factor must not be able to write them without end.
const OPEN_LIMIT: u32 = 30;
const OPEN_WINDOW: std::time::Duration = std::time::Duration::from_secs(3600);

/// Opens the sign-in of `staff` as the password step does, after the host has checked another first
/// factor. The answer is for `POST /auth/staff/totp` or the passkey routes, which finish it.
///
/// `method` names that factor in the audit log (`staff.first_factor`): a constant such as `"telegram"`.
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
    let opened = open(auth, &mut tx, staff, method).await;
    // Awaited also after a refusal: a dropped transaction keeps its locks until the connection is used again.
    match opened {
        Ok(_) => tx.commit().await,
        Err(_) => tx.rollback().await,
    }
    .map_err(db_err)?;
    opened
}

async fn open(
    auth: &Auth,
    conn: &mut PgConnection,
    staff: Uuid,
    method: &'static str,
) -> Result<StaffChallenge, ApiError> {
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
    ratelimit::hit_in(conn, &open_key(staff), OPEN_WINDOW, OPEN_LIMIT).await?;
    let challenge = staff::open_challenge(auth, conn, staff).await?;
    let detail = json!({"method": method});
    audit(conn, staff, "staff.first_factor", "staff", staff, detail).await?;
    Ok(challenge)
}
