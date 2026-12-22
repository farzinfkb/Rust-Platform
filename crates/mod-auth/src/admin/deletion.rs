//! The staff side of account deletion: the queue, approve and reject.
//!
//! Permission `users.delete.manage`, seeded to no role (the all-permissions owner role has it).
//! Both decisions need a reason and write `auth.admin_audit` in the same transaction as the change.
//! Approval is the dangerous one: it re-checks every blocker under locks, runs every module's
//! anonymisation and this module's erasure in one transaction, and leaves the user row as a
//! tombstone. If any step fails, nothing changes and the request stays pending.

use axum::{
    Json,
    extract::{FromRef, State},
};
use chrono::{DateTime, Utc};
use kit_api::PageQuery;
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody, Path, Query};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Caller, audit, conflict, denied, parse_id, self_denied, users::lock_target};
use crate::{Auth, Identifier, deletion, session::db_err};

/// The permission that opens the queue and both decisions.
pub(crate) const DELETE_MANAGE: &str = "users.delete.manage";
const STATUSES: &[&str] = &["pending", "approved", "rejected", "cancelled"];
const MIN_REASON: usize = 3;
const MAX_REASON: usize = 500;

/// One request in the queue.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AdminDeletionRequest {
    pub id: Uuid,
    /// The customer's user id (after approval the tombstone the financial rows still point at).
    pub user_id: Uuid,
    /// `pending`, `approved`, `rejected` or `cancelled`.
    pub status: String,
    pub requested_at: DateTime<Utc>,
    pub decided_by: Option<Uuid>,
    pub decided_at: Option<DateTime<Utc>>,
    /// The deciding staff member's reason.
    pub reason: Option<String>,
    /// The customer's display name; absent after approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_name: Option<String>,
    /// The customer's phone or e-mail, masked; absent after approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_contact: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct AdminDeletionPage {
    /// Oldest request first, so the queue is worked in order.
    pub results: Vec<AdminDeletionRequest>,
    pub count: i64,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(crate) struct DeletionQuery {
    /// `pending` (default), `approved`, `rejected` or `cancelled`.
    pub status: Option<String>,
    pub page: Option<u32>,
    pub page_size: Option<u32>,
}

/// Body of approve and reject.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeletionDecision {
    /// Why; trimmed, 3 to 500 characters. Shown to the customer when rejecting.
    pub reason: String,
}

pub(crate) fn page_example() -> Value {
    json!({"results": [request_example_fields()], "count": 1})
}

fn request_example_fields() -> Value {
    json!({"id": "01938a6e-7c1d-7b3a-9f10-4c2b8d1e0a21",
           "user_id": "01938a6e-7c1d-7b3a-9f10-4c2b8d1e0a11", "status": "pending",
           "requested_at": "2026-12-15T09:30:00Z", "decided_by": null, "decided_at": null,
           "reason": null, "customer_name": "Sara", "customer_contact": "0912***4567"})
}

pub(crate) fn request_example() -> Value {
    request_example_fields()
}

/// The decision reason: trimmed, 3..=500 characters, no control characters.
fn clean_reason(raw: &str) -> Result<String, ApiError> {
    let r = raw.trim();
    let n = r.chars().count();
    if n == 0 {
        return Err(ApiError::validation().field("reason", "field_required"));
    }
    if n > MAX_REASON {
        return Err(ApiError::validation().field("reason", "field_too_long"));
    }
    if n < MIN_REASON || r.chars().any(char::is_control) {
        return Err(ApiError::validation().field("reason", "field_invalid"));
    }
    Ok(r.to_owned())
}

type Row = (
    Uuid,
    Uuid,
    String,
    DateTime<Utc>,
    Option<Uuid>,
    Option<DateTime<Utc>>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

const COLUMNS: &str =
    "r.id, r.user_id, r.status, r.requested_at, r.decided_by, r.decided_at, r.reason,
    u.display_name,
    (SELECT i.value FROM auth.identities i WHERE i.user_id = u.id AND i.kind = 'phone'
      ORDER BY (i.verified_at IS NULL), i.created_at LIMIT 1),
    (SELECT i.value FROM auth.identities i WHERE i.user_id = u.id AND i.kind = 'email'
      ORDER BY (i.verified_at IS NULL), i.created_at LIMIT 1)";

fn item(r: Row) -> AdminDeletionRequest {
    let contact =
        r.8.map(Identifier::Phone)
            .or_else(|| r.9.map(Identifier::Email))
            .map(|i| i.masked());
    AdminDeletionRequest {
        id: r.0,
        user_id: r.1,
        status: r.2,
        requested_at: r.3,
        decided_by: r.4,
        decided_at: r.5,
        reason: r.6,
        customer_name: r.7,
        customer_contact: contact,
    }
}

pub(crate) async fn list<S>(
    State(s): State<S>,
    caller: Caller,
    Query(q): Query<DeletionQuery>,
) -> Result<Json<AdminDeletionPage>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    if !caller.has(DELETE_MANAGE) {
        return Err(denied());
    }
    let auth = Auth::from_ref(&s);
    let status = q.status.as_deref().unwrap_or("pending");
    if !STATUSES.contains(&status) {
        return Err(ApiError::validation().field("status", "field_invalid"));
    }
    let page = PageQuery {
        page: q.page,
        page_size: q.page_size,
    };
    let count: i64 =
        kit_db::sqlx::query_scalar("SELECT count(*) FROM auth.deletion_requests WHERE status = $1")
            .bind(status)
            .fetch_one(auth.db().pool())
            .await
            .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<Row> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM auth.deletion_requests r JOIN auth.users u ON u.id = r.user_id
          WHERE r.status = $1 ORDER BY r.requested_at, r.id LIMIT $2 OFFSET $3"
    )))
    .bind(status)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(auth.db().pool())
    .await
    .map_err(db_err)?;
    Ok(Json(AdminDeletionPage {
        results: rows.into_iter().map(item).collect(),
        count,
    }))
}

async fn fetch(
    conn: &mut kit_db::sqlx::PgConnection,
    id: Uuid,
) -> Result<AdminDeletionRequest, ApiError> {
    let row: Option<Row> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM auth.deletion_requests r JOIN auth.users u ON u.id = r.user_id
          WHERE r.id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    row.map(item).ok_or_else(ApiError::not_found)
}

/// The open request `id` and its user, locked (the request row first, then the user row: every
/// path takes them in this order).
async fn lock_pending(conn: &mut kit_db::sqlx::PgConnection, id: Uuid) -> Result<Uuid, ApiError> {
    let row: Option<(Uuid, String)> = kit_db::sqlx::query_as(
        "SELECT user_id, status FROM auth.deletion_requests WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    match row {
        None => Err(ApiError::not_found()),
        Some((user, status)) if status == "pending" => Ok(user),
        Some(_) => Err(conflict("invalid_state", "The request is not pending")),
    }
}

/// Writes the decision on the request row (the CHECK on the table insists on all of it).
async fn decide(
    conn: &mut kit_db::sqlx::PgConnection,
    id: Uuid,
    status: &str,
    actor: Uuid,
    reason: &str,
) -> Result<(), ApiError> {
    kit_db::sqlx::query(
        "UPDATE auth.deletion_requests
            SET status = $2, decided_by = $3, decided_at = now(), reason = $4
          WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(actor)
    .bind(reason)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

pub(crate) async fn approve<S>(
    State(s): State<S>,
    caller: Caller,
    Path(raw_id): Path<String>,
    JsonBody(body): JsonBody<DeletionDecision>,
) -> Result<Json<AdminDeletionRequest>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    // The route names the permission; checked again so a mis-wired route cannot open it.
    if !caller.has(DELETE_MANAGE) {
        return Err(denied());
    }
    let auth = Auth::from_ref(&s);
    let id = parse_id(&raw_id)?;
    let reason = clean_reason(&body.reason)?;

    let (mut tx, caller) = caller.begin(&auth, DELETE_MANAGE, None).await?;
    let user = lock_pending(&mut tx, id).await?;
    if user == caller.user {
        return Err(self_denied());
    }
    let target = lock_target(&mut tx, user).await?;
    if target.is_staff || deletion::is_staff(&mut tx, user).await? {
        return Err(conflict(
            "not_customer_user",
            "Staff accounts are not deleted here",
        ));
    }
    if target.status == "deleted" {
        return Err(conflict("invalid_state", "The account is deleted"));
    }
    // Things may have changed since the customer asked: a new order, a top-up, a debt.
    if let Some(b) = deletion::first_blocker(&auth, &mut tx, user).await? {
        tracing::info!(user_id = %user, code = b.code(), "deletion approval refused");
        return Err(deletion::blocker_error(b));
    }
    deletion::anonymise_everywhere(&auth, &mut tx, user).await?;
    deletion::erase_user(&mut tx, user).await?;
    decide(&mut tx, id, "approved", caller.user, &reason).await?;
    audit(
        &mut tx,
        caller.user,
        "user.deletion_approved",
        "user",
        user,
        json!({"request_id": id, "reason": reason}),
    )
    .await?;
    // Read before the commit: a failure after it would report a decision that stands as failed.
    let out = fetch(&mut tx, id).await?;
    tx.commit().await.map_err(db_err)?;
    tracing::info!(actor = %caller.user, user_id = %user, request_id = %id, "account deleted");
    Ok(Json(out))
}

pub(crate) async fn reject<S>(
    State(s): State<S>,
    caller: Caller,
    Path(raw_id): Path<String>,
    JsonBody(body): JsonBody<DeletionDecision>,
) -> Result<Json<AdminDeletionRequest>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    if !caller.has(DELETE_MANAGE) {
        return Err(denied());
    }
    let auth = Auth::from_ref(&s);
    let id = parse_id(&raw_id)?;
    let reason = clean_reason(&body.reason)?;

    let (mut tx, caller) = caller.begin(&auth, DELETE_MANAGE, None).await?;
    let user = lock_pending(&mut tx, id).await?;
    decide(&mut tx, id, "rejected", caller.user, &reason).await?;
    audit(
        &mut tx,
        caller.user,
        "user.deletion_rejected",
        "user",
        user,
        json!({"request_id": id, "reason": reason}),
    )
    .await?;
    // Read before the commit: a failure after it would report a decision that stands as failed.
    let out = fetch(&mut tx, id).await?;
    tx.commit().await.map_err(db_err)?;
    tracing::info!(actor = %caller.user, user_id = %user, request_id = %id, "deletion request rejected");
    Ok(Json(out))
}
