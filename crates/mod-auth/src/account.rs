//! Find-or-create of customer accounts by identity (shared by OTP, Telegram and Google sign-in).

use kit_db::Uuid;
use kit_db::sqlx::PgConnection;
use kit_http::ApiError;

use crate::session::db_err;

/// The active user owning identity (`kind`, `value`), creating user + identity + customer role
/// when none exists. `Ok(None)` means the account exists but is blocked or deleted.
pub(crate) async fn find_or_create_customer(
    conn: &mut PgConnection,
    kind: &str,
    value: &str,
    display_name: Option<&str>,
) -> Result<Option<Uuid>, ApiError> {
    let existing: Option<(Uuid, String)> = kit_db::sqlx::query_as(
        "SELECT i.user_id, u.status FROM auth.identities i JOIN auth.users u ON u.id = i.user_id
         WHERE i.kind = $1 AND i.value = $2",
    )
    .bind(kind)
    .bind(value)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    match existing {
        Some((uid, status)) if status == "active" => {
            kit_db::sqlx::query(
                "UPDATE auth.identities SET verified_at = COALESCE(verified_at, now()) WHERE kind = $1 AND value = $2",
            )
            .bind(kind)
            .bind(value)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
            Ok(Some(uid))
        }
        Some(_) => Ok(None),
        None => {
            let uid = kit_db::new_id();
            kit_db::sqlx::query("INSERT INTO auth.users (id, display_name) VALUES ($1, $2)")
                .bind(uid)
                .bind(display_name.map(|n| n.chars().take(100).collect::<String>()))
                .execute(&mut *conn)
                .await
                .map_err(db_err)?;
            kit_db::sqlx::query(
                "INSERT INTO auth.identities (id, user_id, kind, value, verified_at) VALUES ($1, $2, $3, $4, now())",
            )
            .bind(kit_db::new_id())
            .bind(uid)
            .bind(kind)
            .bind(value)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
            kit_db::sqlx::query(
                "INSERT INTO auth.user_roles (user_id, role_id) SELECT $1, id FROM auth.roles WHERE name = 'customer'",
            )
            .bind(uid)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
            // Outbox, same transaction: exactly one event per new customer account. Ids only.
            kit_jobs::enqueue(
                &mut *conn,
                kit_jobs::Job::new(CUSTOMER_REGISTERED, serde_json::json!({"user_id": uid}))
                    .dedupe_key(format!("{CUSTOMER_REGISTERED}:{uid}")),
            )
            .await
            .map_err(db_err)?;
            if kind == "telegram" {
                // Outbox: a Telegram identity now belongs to this customer (decisions §112).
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
    }
}

/// Outbox event kind enqueued when a customer's Telegram identity is created (today only by the
/// first Telegram sign-in; a future "link to my account" flow must enqueue it too). Payload
/// `{user_id}`, dedupe `auth.telegram_linked:<user id>`.
pub const TELEGRAM_LINKED: &str = "auth.telegram_linked";

/// Outbox event kind enqueued when a customer's Telegram identity goes away (account erasure).
/// Payload `{user_id}`, dedupe `auth.telegram_unlinked:<user id>`.
pub const TELEGRAM_UNLINKED: &str = "auth.telegram_unlinked";

/// Outbox event kind enqueued when a customer account is created by a first sign-in (OTP,
/// Telegram or Google). Payload `{user_id}`, dedupe `auth.customer_registered:<user id>`. Never
/// emitted for staff accounts or imported customers.
pub const CUSTOMER_REGISTERED: &str = "auth.customer_registered";
