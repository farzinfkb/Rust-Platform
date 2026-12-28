//! The e-mail of a staff account is its sign-in name and lives in two tables; this is the one place that
//! changes it.

use kit_db::{Uuid, sqlx::PgConnection};
use kit_http::ApiError;
use serde_json::json;

use crate::{
    Auth, Identifier,
    admin::{CONTACT_CHANGED_BY_STAFF, conflict, end_sessions},
    session::db_err,
    staff,
};

fn taken_or(e: kit_db::sqlx::Error) -> ApiError {
    if kit_db::is_unique_violation(&e) {
        conflict("email_taken", "This e-mail is already in use")
    } else {
        db_err(e)
    }
}

/// Moves the staff account `user` from the e-mail `old` to `new` (both normalized) and returns how many
/// sessions ended. The caller holds the lock on the user row, has checked that the two differ, and audits.
///
/// Whoever reads the old mailbox may have started a sign-in or hold a session, so all of them end. The old
/// address gets a notice through `auth.contact_changed_by_staff`. The password limits of the old
/// address go; the failed second factors belong to the account and stay counted.
///
/// 409 `email_taken` when another account has `new`, verified or not.
pub(crate) async fn change(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    old: &str,
    new: &str,
) -> Result<u64, ApiError> {
    kit_db::sqlx::query("DELETE FROM auth.identities WHERE user_id = $1 AND kind = 'email'")
        .bind(user)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
         VALUES ($1, $2, 'email', $3, now())",
    )
    .bind(kit_db::new_id())
    .bind(user)
    .bind(new)
    .execute(&mut *conn)
    .await
    .map_err(taken_or)?;
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET email = $2, updated_at = now(), recovered_at = clock_timestamp()
          WHERE user_id = $1",
    )
    .bind(user)
    .bind(new)
    .execute(&mut *conn)
    .await
    .map_err(taken_or)?;
    let revoked = end_sessions(auth, conn, user).await?;
    // That ends the codes to the new address only.
    crate::staff_code::end_codes(conn, old).await?;
    staff::clear_email_throttle(auth, conn, old)
        .await
        .map_err(db_err)?;
    let (notice, _) =
        crate::contact::store_notice(conn, user, "email", Some(old.to_owned())).await?;
    kit_jobs::enqueue(
        &mut *conn,
        kit_jobs::Job::new(
            CONTACT_CHANGED_BY_STAFF,
            json!({"notice_id": notice, "user_id": user, "kind": "email"}),
        )
        .dedupe_key(format!("{CONTACT_CHANGED_BY_STAFF}:{notice}")),
    )
    .await
    .map_err(db_err)?;
    Ok(revoked)
}

/// An address as the audit log may keep it.
pub(crate) fn masked(email: &str) -> String {
    Identifier::Email(email.to_owned()).masked()
}
