//! Find-or-create of customer accounts by identity (shared by OTP, Telegram and Google sign-in).

use kit_db::Uuid;
use kit_db::sqlx::PgConnection;
use kit_http::ApiError;

use crate::session::db_err;

/// Locks (`FOR SHARE`) the user row that owns identity (`kind`, `value`), when there is one.
///
/// Sign-in flows call it before they lock their code or login row: blocking and erasing an account
/// lock the user first and then delete those rows, and the same order everywhere cannot deadlock.
pub(crate) async fn lock_owner(
    conn: &mut PgConnection,
    kind: &str,
    value: &str,
) -> Result<(), ApiError> {
    kit_db::sqlx::query(
        "SELECT 1 FROM auth.identities i JOIN auth.users u ON u.id = i.user_id
          WHERE i.kind = $1 AND i.value = $2 FOR SHARE OF u",
    )
    .bind(kind)
    .bind(value)
    .execute(&mut *conn)
    .await
    .map(|_| ())
    .map_err(db_err)
}

/// Whether `user` is a staff account: it has a staff role or staff credentials.
pub(crate) async fn is_staff(
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<bool, kit_db::sqlx::Error> {
    kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.user_roles ur JOIN auth.roles r ON r.id = ur.role_id
                         WHERE ur.user_id = $1 AND r.staff)
             OR EXISTS (SELECT 1 FROM auth.staff_credentials sc WHERE sc.user_id = $1)",
    )
    .bind(user)
    .fetch_one(conn)
    .await
}

/// The active user owning identity (`kind`, `value`), creating user + identity + customer role
/// when none exists, and whether it was created now. `Ok(None)` means the account exists but is blocked or deleted. The user row
/// stays locked until the caller commits, so the session it opens cannot outlive a block.
pub(crate) async fn find_or_create_customer(
    conn: &mut PgConnection,
    kind: &str,
    value: &str,
    display_name: Option<&str>,
) -> Result<Option<(Uuid, bool)>, ApiError> {
    if let Some(found) = find_customer(conn, kind, value).await? {
        return Ok(found.map(|user| (user, false)));
    }
    if let Some(created) = create_customer(conn, kind, value, display_name, true).await? {
        return Ok(Some((created, true)));
    }
    // Another first sign-in with the same identity came first, and has ended by now.
    let found = find_customer(conn, kind, value).await?.ok_or_else(|| {
        tracing::error!(kind, "an identity came and went during a sign-in");
        ApiError::internal()
    })?;
    Ok(found.map(|user| (user, false)))
}

/// The owner of the identity: `None` when there is none, `Some(None)` when the account is not active.
async fn find_customer(
    conn: &mut PgConnection,
    kind: &str,
    value: &str,
) -> Result<Option<Option<Uuid>>, ApiError> {
    let existing: Option<(Uuid, String)> = kit_db::sqlx::query_as(
        "SELECT i.user_id, u.status FROM auth.identities i JOIN auth.users u ON u.id = i.user_id
         WHERE i.kind = $1 AND i.value = $2 FOR SHARE OF u",
    )
    .bind(kind)
    .bind(value)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let Some((uid, status)) = existing else {
        return Ok(None);
    };
    if status != "active" {
        return Ok(Some(None));
    }
    kit_db::sqlx::query(
        "UPDATE auth.identities SET verified_at = COALESCE(verified_at, now()) WHERE kind = $1 AND value = $2",
    )
    .bind(kind)
    .bind(value)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(Some(Some(uid)))
}

/// Creates the account with its first identity; `None`, and nothing stays, when somebody else has
/// the identity by now.
pub(crate) async fn create_customer(
    conn: &mut PgConnection,
    kind: &str,
    value: &str,
    display_name: Option<&str>,
    announce: bool,
) -> Result<Option<Uuid>, ApiError> {
    let uid = kit_db::new_id();
    kit_db::sqlx::query("INSERT INTO auth.users (id, display_name) VALUES ($1, $2)")
        .bind(uid)
        .bind(display_name.map(|n| n.chars().take(100).collect::<String>()))
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    // Waits for another transaction that is storing the same identity.
    let added = kit_db::sqlx::query(
        "INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
         VALUES ($1, $2, $3, $4, now()) ON CONFLICT (kind, value) DO NOTHING",
    )
    .bind(kit_db::new_id())
    .bind(uid)
    .bind(kind)
    .bind(value)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?
    .rows_affected();
    if added == 0 {
        kit_db::sqlx::query("DELETE FROM auth.users WHERE id = $1")
            .bind(uid)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
        return Ok(None);
    }
    kit_db::sqlx::query(
        "INSERT INTO auth.user_roles (user_id, role_id) SELECT $1, id FROM auth.roles WHERE name = 'customer'",
    )
    .bind(uid)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    // Outbox, same transaction: exactly one event per new customer account. Ids only.
    if announce {
        kit_jobs::enqueue(
            &mut *conn,
            kit_jobs::Job::new(CUSTOMER_REGISTERED, serde_json::json!({"user_id": uid}))
                .dedupe_key(format!("{CUSTOMER_REGISTERED}:{uid}")),
        )
        .await
        .map_err(db_err)?;
    }
    if kind == "telegram" {
        // Outbox: a Telegram identity now belongs to this customer.
        // Ids only; the consumer reads the Telegram id through the directory port.
        kit_jobs::enqueue(
            &mut *conn,
            kit_jobs::Job::new(TELEGRAM_LINKED, serde_json::json!({"user_id": uid}))
                .dedupe_key(format!("{TELEGRAM_LINKED}:{uid}")),
        )
        .await
        .map_err(db_err)?;
    }
    Ok(Some(uid))
}

/// Outbox event kind enqueued when a customer's Telegram identity is created (today only by the
/// first Telegram sign-in; a future "link to my account" flow must enqueue it too). Payload
/// `{user_id}`, dedupe `auth.telegram_linked:<user id>`.
pub const TELEGRAM_LINKED: &str = "auth.telegram_linked";

/// Outbox event kind enqueued when a customer's Telegram identity goes away (account erasure).
/// Payload `{user_id}`, dedupe `auth.telegram_unlinked:<user id>`.
pub const TELEGRAM_UNLINKED: &str = "auth.telegram_unlinked";

/// Outbox event kind enqueued when a customer account is created by a first sign-in (OTP,
/// Telegram or Google) or with a new password ([`MemberAuth::register`](crate::MemberAuth::register)). Payload `{user_id}`, dedupe `auth.customer_registered:<user id>`. Never
/// emitted for staff accounts or imported customers.
pub const CUSTOMER_REGISTERED: &str = "auth.customer_registered";
