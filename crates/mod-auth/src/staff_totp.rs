//! A new authenticator for a staff account; the one place that replaces it, for the panel and the CLI.

use kit_db::{Uuid, sqlx::PgConnection};
use kit_http::ApiError;
use serde_json::{Value, json};

use crate::{Auth, admin::end_sessions, session::db_err, staff};

/// Outbox event kind: the authenticator of a staff account was replaced and its passkeys removed, by a colleague
/// or the CLI. Payload `{user_id}`. A host that links other sign-ins to the account ends those links.
pub const STAFF_TOTP_RESET: &str = "auth.staff_totp_reset";

/// Replaces the authenticator secret of `user`, removes the passkeys, lifts the sign-in limits, ends
/// every session, API token and open sign-in, and queues [`STAFF_TOTP_RESET`]. Returns the enrolment URI, to be shown
/// once, and the detail for the audit row. The caller holds the lock on the user row, and audits.
pub(crate) async fn replace(
    auth: &Auth,
    conn: &mut PgConnection,
    user: Uuid,
    email: &str,
) -> Result<Replaced, ApiError> {
    let (sealed, otpauth_uri) = staff::new_totp(auth, user, email).map_err(|e| {
        tracing::error!(error = %e, "cannot seal a TOTP secret");
        ApiError::internal()
    })?;
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET totp_sealed = $2, totp_last_step = 0,
                failed_count = 0, locked_until = NULL, updated_at = now(), recovered_at = clock_timestamp()
          WHERE user_id = $1",
    )
    .bind(user)
    .bind(sealed)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    let sessions_revoked = end_sessions(auth, conn, user).await?;
    let passkeys = crate::webauthn::remove_all(conn, user).await?;
    staff::clear_throttle(auth, conn, user, email)
        .await
        .map_err(db_err)?;
    staff::queue_aside(conn, STAFF_TOTP_RESET, user).await;
    Ok(Replaced {
        otpauth_uri,
        sessions_revoked,
        detail: json!({"sessions_revoked": sessions_revoked, "passkeys_removed": passkeys}),
    })
}

/// Result of [`replace`]. No `Debug`: the URI holds the secret.
pub(crate) struct Replaced {
    pub otpauth_uri: String,
    pub sessions_revoked: u64,
    pub detail: Value,
}
