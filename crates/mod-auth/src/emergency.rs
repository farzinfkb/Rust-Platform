//! Emergency operations for the `app-server` CLI.
//!
//! The recovery path when the panel cannot be used (the only owner lost the authenticator, is
//! locked out or forgot the password). Every function identifies the staff account by e-mail,
//! runs in one transaction with the account's rows locked, writes the same `auth.admin_audit`
//! rows as the panel (the actor is [`CLI_ACTOR`], and `detail.via` is `"cli"`), and returns
//! counts and flags only: never a hash, a secret or a token. The one exception is
//! [`TotpReset::otpauth_uri`], the new authenticator enrolment, shown once like `staff-create`.
//!
//! There are no permission or anti-escalation checks here: the operator who can run the binary
//! with the production environment is already trusted with the database and the server key.

use kit_db::Uuid;
use serde_json::{Value, json};

use crate::{
    Auth,
    admin::{audit, end_sessions, lock_owner_roles},
    normalize_email,
    staff::{clear_throttle, hash_in_slot, new_totp, password_acceptable},
    staff_email,
};

type Conn = kit_db::sqlx::PgConnection;

/// The audit `actor_id` of every CLI action: a reserved id that is never a user.
pub const CLI_ACTOR: Uuid = Uuid::from_u128(0xc11c_11c1_1c11_7c11_8c11_c11c_11c1_1c11);

/// Result of [`unlock_staff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaffUnlocked {
    /// The failed-attempt counter or the timed lock was set and is now cleared.
    pub lock_cleared: bool,
    /// A sign-in limit of the account (password tries by e-mail, failed second factors) was
    /// counting and is now cleared.
    pub throttle_cleared: bool,
    /// A disabled account was set back to active (only with `reactivate`).
    pub reactivated: bool,
    /// The account is still disabled (`reactivate` was not asked for): sign-in will still fail.
    pub still_disabled: bool,
}

/// Result of [`reset_staff_totp`]. `Debug` hides the URI (it holds the TOTP secret).
pub struct TotpReset {
    /// The new authenticator enrolment URI: show once (QR code), never log or store.
    pub otpauth_uri: String,
    /// Number of the account's sessions that were revoked. Its API tokens are revoked too but are
    /// not counted here.
    pub sessions_revoked: u64,
}

impl std::fmt::Debug for TotpReset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TotpReset")
            .field("sessions_revoked", &self.sessions_revoked)
            .finish_non_exhaustive()
    }
}

fn api(e: kit_http::ApiError) -> String {
    e.message
}

fn db(e: kit_db::sqlx::Error) -> String {
    kit_db::Redacted(&e).to_string()
}

/// One audit row with actor [`CLI_ACTOR`] about a staff account. `detail` holds names and counts
/// only; `"via": "cli"` is added here.
pub(crate) async fn audit_cli(
    conn: &mut Conn,
    action: &str,
    target: Uuid,
    mut detail: Value,
) -> Result<(), String> {
    if let Some(o) = detail.as_object_mut() {
        o.insert("via".into(), json!("cli"));
    }
    audit(conn, CLI_ACTOR, action, "staff", target, detail)
        .await
        .map_err(api)
}

/// A staff account looked up by e-mail, row-locked until the transaction ends.
struct Staff {
    id: Uuid,
    status: String,
    failed: i32,
    locked: bool,
}

/// The user row is locked before the credentials, in the order of the sign-in and the panel.
async fn lock_staff(conn: &mut Conn, email: &str) -> Result<(String, Staff), String> {
    let email = normalize_email(email).ok_or("invalid e-mail")?;
    let row: Option<(Uuid, String, i32, bool)> = kit_db::sqlx::query_as(
        "SELECT c.user_id, u.status, c.failed_count, COALESCE(c.locked_until > now(), false)
           FROM auth.staff_credentials c JOIN auth.users u ON u.id = c.user_id
          WHERE c.email = $1 FOR UPDATE OF u, c",
    )
    .bind(&email)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db)?;
    let (id, status, failed, locked) = row.ok_or("no staff account with that e-mail")?;
    Ok((
        email,
        Staff {
            id,
            status,
            failed,
            locked,
        },
    ))
}

/// Clears the sign-in lock (failed counter and timed lock), the per-address rate-limit buckets and
/// the count of failed second factors of a staff account. With `reactivate` a disabled (`blocked`)
/// account becomes active again.
/// Per-IP buckets cannot be cleared by e-mail; they expire within the hour.
///
/// # Errors
/// An unknown or invalid e-mail, a deleted account, or a database error; nothing is changed then.
pub async fn unlock_staff(
    auth: &Auth,
    email: &str,
    reactivate: bool,
) -> Result<StaffUnlocked, String> {
    let mut tx = auth.db().pool().begin().await.map_err(db)?;
    lock_owner_roles(&mut tx).await.map_err(api)?;
    let (email, t) = lock_staff(&mut tx, email).await?;
    if t.status == "deleted" {
        return Err("the account is deleted".into());
    }
    let lock_cleared = t.failed > 0 || t.locked;
    if lock_cleared {
        kit_db::sqlx::query(
            "UPDATE auth.staff_credentials SET failed_count = 0, locked_until = NULL,
                    updated_at = now() WHERE user_id = $1",
        )
        .bind(t.id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    }
    let throttle_cleared = clear_throttle(auth, &mut tx, t.id, &email)
        .await
        .map_err(db)?;
    let reactivated = reactivate && t.status == "blocked";
    if reactivated {
        kit_db::sqlx::query(
            "UPDATE auth.users SET status = 'active', updated_at = now() WHERE id = $1",
        )
        .bind(t.id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        audit_cli(
            &mut tx,
            "staff.enable",
            t.id,
            json!({"from": t.status, "to": "active"}),
        )
        .await?;
    }
    if lock_cleared || throttle_cleared {
        audit_cli(
            &mut tx,
            "staff.unlock",
            t.id,
            json!({"lock_cleared": lock_cleared, "throttle_cleared": throttle_cleared}),
        )
        .await?;
    }
    tx.commit().await.map_err(db)?;
    Ok(StaffUnlocked {
        lock_cleared,
        throttle_cleared,
        reactivated,
        still_disabled: t.status == "blocked" && !reactivated,
    })
}

/// Replaces the authenticator secret (the old one stops working at once), zeroes the replay
/// step, clears every sign-in limit and ends every session, API token and pending sign-in: the same change
/// as the panel's TOTP reset. The new enrolment URI is returned once.
///
/// # Errors
/// An unknown or invalid e-mail, or a database error; nothing is changed then.
pub async fn reset_staff_totp(auth: &Auth, email: &str) -> Result<TotpReset, String> {
    let mut tx = auth.db().pool().begin().await.map_err(db)?;
    let (email, t) = lock_staff(&mut tx, email).await?;
    let (sealed, otpauth_uri) = new_totp(auth, t.id, &email).map_err(|e| e.to_string())?;
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET totp_sealed = $2, totp_last_step = 0,
                failed_count = 0, locked_until = NULL, updated_at = now() WHERE user_id = $1",
    )
    .bind(t.id)
    .bind(sealed)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let sessions_revoked = end_sessions(auth, &mut tx, t.id).await.map_err(api)?;
    let passkeys = crate::webauthn::remove_all(&mut tx, t.id)
        .await
        .map_err(api)?;
    clear_throttle(auth, &mut tx, t.id, &email)
        .await
        .map_err(db)?;
    audit_cli(
        &mut tx,
        "staff.totp_reset",
        t.id,
        json!({"sessions_revoked": sessions_revoked, "passkeys_removed": passkeys}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(TotpReset {
        otpauth_uri,
        sessions_revoked,
    })
}

/// Gives a staff account another e-mail address, which is its sign-in name: the panel refuses that for one's
/// own account, so this is the way for an only owner. Ends every session, API token and pending
/// sign-in, and the old address gets a notice, as after the change in the panel. Returns how many sessions ended.
///
/// # Errors
/// An unknown or invalid e-mail, a deleted account, a new address that it already has or that is in use, or a
/// database error; nothing is changed then.
pub async fn change_staff_email(auth: &Auth, email: &str, new_email: &str) -> Result<u64, String> {
    let new = normalize_email(new_email).ok_or("invalid new e-mail")?;
    let mut tx = auth.db().pool().begin().await.map_err(db)?;
    // As in the panel, so that two changes which swap addresses wait for each other.
    lock_owner_roles(&mut tx).await.map_err(api)?;
    let (old, t) = lock_staff(&mut tx, email).await?;
    if t.status == "deleted" {
        return Err("the account is deleted".into());
    }
    if new == old {
        return Err("the account already has that e-mail".into());
    }
    let revoked = staff_email::change(auth, &mut tx, t.id, &old, &new)
        .await
        .map_err(api)?;
    audit_cli(
        &mut tx,
        "staff.update",
        t.id,
        json!({
            "kind": "email",
            "from": staff_email::masked(&old),
            "to": staff_email::masked(&new),
            "sessions_revoked": revoked,
        }),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(revoked)
}

/// Gives a staff account an existing staff role. Returns whether anything changed (the account
/// already held the role: nothing is written, as in the panel).
///
/// # Errors
/// An unknown or invalid e-mail, an unknown or non-staff role, or a database error; nothing is changed then.
pub async fn grant_staff_role(auth: &Auth, email: &str, role: &str) -> Result<bool, String> {
    let mut tx = auth.db().pool().begin().await.map_err(db)?;
    lock_owner_roles(&mut tx).await.map_err(api)?;
    let (_, t) = lock_staff(&mut tx, email).await?;
    let found: Option<(Uuid, String, bool)> =
        kit_db::sqlx::query_as("SELECT id, name, staff FROM auth.roles WHERE name = $1")
            .bind(role.trim())
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    let (role_id, name, staff) = found.ok_or("unknown role")?;
    if !staff {
        return Err("only staff roles can be given to staff accounts".into());
    }
    let done = kit_db::sqlx::query(
        "INSERT INTO auth.user_roles (user_id, role_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(t.id)
    .bind(role_id)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let changed = done.rows_affected() == 1;
    if changed {
        audit_cli(&mut tx, "user.role_grant", t.id, json!({"role": name})).await?;
    }
    tx.commit().await.map_err(db)?;
    Ok(changed)
}

/// Ends every live session, API token and pending sign-in of a staff account; returns how many
/// sessions were live.
///
/// # Errors
/// An unknown or invalid e-mail, or a database error; nothing is changed then.
pub async fn revoke_staff_sessions(auth: &Auth, email: &str) -> Result<u64, String> {
    let mut tx = auth.db().pool().begin().await.map_err(db)?;
    let (_, t) = lock_staff(&mut tx, email).await?;
    let revoked = end_sessions(auth, &mut tx, t.id).await.map_err(api)?;
    audit_cli(
        &mut tx,
        "user.sessions_revoke",
        t.id,
        json!({"sessions_revoked": revoked}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(revoked)
}

/// Sets a new password (the one staff rule: 12+ characters), lifts every sign-in limit and ends
/// every session of the account. The authenticator is untouched. Returns how many sessions ended.
///
/// # Errors
/// An unknown or invalid e-mail, a password that is too short or too long, or a database error; nothing is changed then.
pub async fn set_staff_password(auth: &Auth, email: &str, password: &str) -> Result<u64, String> {
    if !password_acceptable(password) {
        return Err(crate::staff::CreateError::Password.text());
    }
    let hash = hash_in_slot(password).await.map_err(api)?;
    let mut tx = auth.db().pool().begin().await.map_err(db)?;
    let (email, t) = lock_staff(&mut tx, email).await?;
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET password_hash = $2, failed_count = 0,
                locked_until = NULL, updated_at = now() WHERE user_id = $1",
    )
    .bind(t.id)
    .bind(hash)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let sessions_revoked = end_sessions(auth, &mut tx, t.id).await.map_err(api)?;
    // The new password must work at once, whoever filled the limits.
    clear_throttle(auth, &mut tx, t.id, &email)
        .await
        .map_err(db)?;
    audit_cli(
        &mut tx,
        "staff.password_set",
        t.id,
        json!({"sessions_revoked": sessions_revoked}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(sessions_revoked)
}
