//! Customers: search, detail, block / unblock, end sessions. Staff accounts show up here too,
//! but changing one also needs `staff.manage` and permissions at least equal to theirs.

use axum::{
    Json,
    body::Bytes,
    extract::{FromRef, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_api::PageQuery;
use kit_db::Uuid;
use kit_http::ApiError;
use serde_json::json;

use super::{
    AdminSession, AdminSessionList, AdminUser, AdminUserPage, AdminUserSummary, BlockBody, Caller,
    Conn, IdentityView, Qs, STAFF_MANAGE, UserListQuery, audit, conflict, denied, end_sessions,
    is_owner, last_owner, lock_owner_roles, other_active_owners, parse_id, permissions_of,
    self_denied,
};
use crate::devices::Revoked;
use crate::ident::ascii_digits;
use crate::{Auth, session::db_err};

/// kind, value, verified at, created at.
type IdentityRow = (String, String, Option<DateTime<Utc>>, DateTime<Utc>);

/// id, created, last seen, expires, kind, user agent (cut to 200 characters), masked network.
type SessionRow = (
    Uuid,
    DateTime<Utc>,
    DateTime<Utc>,
    DateTime<Utc>,
    String,
    Option<String>,
    Option<String>,
);

const STATUSES: &[&str] = &["active", "blocked", "deleted"];

/// id, display name, status, created, e-mail, phone, is_staff, roles, last seen, avatar upload id.
type Row = (
    Uuid,
    Option<String>,
    String,
    DateTime<Utc>,
    Option<String>,
    Option<String>,
    bool,
    Vec<String>,
    Option<DateTime<Utc>>,
    Option<Uuid>,
);

const COLUMNS: &str = "u.id, u.display_name, u.status, u.created_at,
    (SELECT i.value FROM auth.identities i WHERE i.user_id = u.id AND i.kind = 'email'
      ORDER BY (i.verified_at IS NULL), i.created_at LIMIT 1),
    (SELECT i.value FROM auth.identities i WHERE i.user_id = u.id AND i.kind = 'phone'
      ORDER BY (i.verified_at IS NULL), i.created_at LIMIT 1),
    EXISTS (SELECT 1 FROM auth.staff_credentials c WHERE c.user_id = u.id),
    COALESCE((SELECT array_agg(r.name ORDER BY r.name) FROM auth.user_roles ur
               JOIN auth.roles r ON r.id = ur.role_id WHERE ur.user_id = u.id), '{}'),
    (SELECT max(s.last_seen_at) FROM auth.sessions s WHERE s.user_id = u.id),
    u.avatar_media_id";

fn summary(r: Row) -> AdminUserSummary {
    AdminUserSummary {
        id: r.0,
        display_name: r.1,
        status: r.2,
        created_at: r.3,
        email: r.4,
        phone: r.5,
        is_staff: r.6,
        roles: r.7,
        last_seen_at: r.8,
        // Filled by the list from one batched media lookup.
        avatar_url: None,
    }
}

/// `%text%` for ILIKE with `\`, `%` and `_` taken literally.
fn like(s: &str) -> String {
    let mut out = String::from("%");
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

pub(crate) async fn list<S>(
    State(s): State<S>,
    Qs(q): Qs<UserListQuery>,
) -> Result<Json<AdminUserPage>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let page = PageQuery {
        page: q.page,
        page_size: q.page_size,
    };
    if q.status.as_deref().is_some_and(|s| !STATUSES.contains(&s)) {
        return Err(ApiError::validation().field("status", "field_invalid"));
    }
    let term = q.search.as_deref().map(str::trim).filter(|t| !t.is_empty());
    if term.is_some_and(|t| t.chars().count() > 100) {
        return Err(ApiError::validation().field("search", "field_too_long"));
    }
    let text = term.map(like);
    let id: Option<Uuid> = term.and_then(|t| t.parse().ok());
    // A local number typed with its leading zero (0912...) is stored as +98912...
    let phone = term
        .map(ascii_digits)
        .filter(|d| d.starts_with('0') && d.chars().all(|c| c.is_ascii_digit()))
        .map(|d| like(&d[1..]));
    let filter = "($1::text IS NULL OR u.status = $1)
        AND ($2::bool IS NULL OR EXISTS (SELECT 1 FROM auth.staff_credentials c WHERE c.user_id = u.id) = $2)
        AND ($3::text IS NULL OR u.id = $4 OR u.display_name ILIKE $3
             OR EXISTS (SELECT 1 FROM auth.identities i WHERE i.user_id = u.id
                          AND i.kind IN ('email', 'phone') AND (i.value ILIKE $3 OR i.value ILIKE $5)))";
    let count: i64 = kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM auth.users u WHERE {filter}"
    )))
    .bind(&q.status)
    .bind(q.staff)
    .bind(&text)
    .bind(id)
    .bind(&phone)
    .fetch_one(auth.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<Row> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM auth.users u WHERE {filter}
         ORDER BY u.created_at DESC, u.id DESC LIMIT $6 OFFSET $7"
    )))
    .bind(&q.status)
    .bind(q.staff)
    .bind(&text)
    .bind(id)
    .bind(&phone)
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(auth.db().pool())
    .await
    .map_err(db_err)?;
    // One batched lookup for the page's avatars; none when storage is off or the lookup fails.
    let avatar_ids: Vec<Uuid> = rows.iter().filter_map(|r| r.9).collect();
    let urls = crate::me::avatar_urls(&auth, &avatar_ids).await;
    let results = rows
        .into_iter()
        .map(|r| {
            let url = r.9.and_then(|a| urls.get(&a).cloned());
            AdminUserSummary {
                avatar_url: url,
                ..summary(r)
            }
        })
        .collect();
    Ok(Json(AdminUserPage { results, count }))
}

pub(crate) async fn detail<S>(
    State(s): State<S>,
    Path(id): Path<String>,
) -> Result<Json<AdminUser>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let id = parse_id(&id)?;
    let row: Option<Row> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM auth.users u WHERE u.id = $1"
    )))
    .bind(id)
    .fetch_optional(auth.db().pool())
    .await
    .map_err(db_err)?;
    let u = summary(row.ok_or_else(ApiError::not_found)?);
    let ids: Vec<IdentityRow> = kit_db::sqlx::query_as(
        "SELECT kind, value, verified_at, created_at FROM auth.identities
          WHERE user_id = $1 ORDER BY created_at, id",
    )
    .bind(id)
    .fetch_all(auth.db().pool())
    .await
    .map_err(db_err)?;
    // The reason of the latest block (user.block or staff.disable), only while blocked.
    let blocked_reason: Option<String> = if u.status == "blocked" {
        kit_db::sqlx::query_scalar(
            "SELECT detail->>'reason' FROM auth.admin_audit
              WHERE target_id = $1 AND action IN ('user.block', 'staff.disable')
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(id)
        .fetch_optional(auth.db().pool())
        .await
        .map_err(db_err)?
        .flatten()
    } else {
        None
    };
    // Public URL of the profile picture, when there is one and storage is on (decisions §87).
    let avatar_id: Option<Uuid> =
        kit_db::sqlx::query_scalar("SELECT avatar_media_id FROM auth.users WHERE id = $1")
            .bind(id)
            .fetch_one(auth.db().pool())
            .await
            .map_err(db_err)?;
    let avatar = match avatar_id {
        Some(a) => crate::me::avatar_urls(&auth, &[a]).await.remove(&a),
        None => None,
    };
    Ok(Json(AdminUser {
        avatar,
        blocked_reason,
        id: u.id,
        display_name: u.display_name,
        email: u.email,
        phone: u.phone,
        status: u.status,
        is_staff: u.is_staff,
        roles: u.roles,
        created_at: u.created_at,
        last_seen_at: u.last_seen_at,
        identities: ids
            .into_iter()
            .map(|(kind, value, verified_at, created_at)| IdentityView {
                value: matches!(kind.as_str(), "email" | "phone").then_some(value),
                kind,
                verified: verified_at.is_some(),
                verified_at,
                created_at,
            })
            .collect(),
    }))
}

/// The locked target of an action.
pub(super) struct Target {
    pub status: String,
    pub is_staff: bool,
}

/// Locks the user row; 404 when there is none.
pub(super) async fn lock_target(conn: &mut Conn, id: Uuid) -> Result<Target, ApiError> {
    let row: Option<(String, bool)> = kit_db::sqlx::query_as(
        "SELECT u.status, EXISTS (SELECT 1 FROM auth.staff_credentials c WHERE c.user_id = u.id)
           FROM auth.users u WHERE u.id = $1 FOR UPDATE OF u",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    row.map(|(status, is_staff)| Target { status, is_staff })
        .ok_or_else(ApiError::not_found)
}

/// Acting on a staff account needs `staff.manage` and every permission that account has.
pub(super) async fn guard_staff(
    auth: &Auth,
    conn: &mut Conn,
    caller: &Caller,
    target: Uuid,
    t: &Target,
) -> Result<(), ApiError> {
    if !t.is_staff {
        return Ok(());
    }
    if !caller.has(STAFF_MANAGE) {
        return Err(denied());
    }
    caller.must_hold(&permissions_of(auth, conn, target).await?)
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Change {
    Block,
    Unblock,
}

/// How one status edit runs.
pub(super) struct StatusEdit {
    pub change: Change,
    pub staff_endpoint: bool,
    /// Bulk: a staff account is never touched (403 `staff_account_protected`), whatever the caller holds.
    pub customers_only: bool,
    pub reason: Option<String>,
}

/// What a status edit did.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Outcome {
    Changed,
    Unchanged,
}

/// Block / unblock (customers) and disable / enable (staff): one code path, used by the single
/// routes and by the bulk route (decisions §114). Idempotent. Runs in the caller's transaction,
/// which the caller commits.
pub(super) async fn change_status_in_tx(
    auth: &Auth,
    tx: &mut Conn,
    caller: &Caller,
    id: Uuid,
    edit: &StatusEdit,
) -> Result<Outcome, ApiError> {
    if id == caller.user {
        return Err(self_denied());
    }
    let change = edit.change;
    lock_owner_roles(tx).await?;
    let t = lock_target(tx, id).await?;
    if edit.staff_endpoint && !t.is_staff {
        return Err(ApiError::not_found());
    }
    if edit.customers_only && t.is_staff {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "staff_account_protected",
            "Staff accounts cannot be changed in bulk",
        ));
    }
    guard_staff(auth, tx, caller, id, &t).await?;
    if t.status == "deleted" {
        return Err(conflict("invalid_state", "The account is deleted"));
    }
    let to = if change == Change::Block {
        "blocked"
    } else {
        "active"
    };
    if t.status == to {
        return Ok(Outcome::Unchanged);
    }
    if change == Change::Block && is_owner(tx, id).await? && other_active_owners(tx, id).await? == 0
    {
        return Err(last_owner());
    }
    kit_db::sqlx::query("UPDATE auth.users SET status = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(to)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    let mut detail = json!({"from": t.status, "to": to});
    if change == Change::Block {
        detail["sessions_revoked"] = json!(end_sessions(tx, id).await?);
        if let Some(r) = &edit.reason {
            detail["reason"] = json!(r);
        }
    } else if t.is_staff {
        kit_db::sqlx::query(
            "UPDATE auth.staff_credentials SET failed_count = 0, locked_until = NULL WHERE user_id = $1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    }
    let action = match (edit.staff_endpoint, change) {
        (true, Change::Block) => "staff.disable",
        (true, Change::Unblock) => "staff.enable",
        (false, Change::Block) => "user.block",
        (false, Change::Unblock) => "user.unblock",
    };
    let kind = if t.is_staff { "staff" } else { "user" };
    audit(tx, caller.user, action, kind, id, detail).await?;
    Ok(Outcome::Changed)
}

/// One status edit in its own transaction (the single routes).
pub(super) async fn change_status(
    auth: &Auth,
    caller: &Caller,
    raw_id: &str,
    change: Change,
    staff_endpoint: bool,
    reason: Option<String>,
) -> Result<Response, ApiError> {
    let id = parse_id(raw_id)?;
    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    let edit = StatusEdit {
        change,
        staff_endpoint,
        customers_only: false,
        reason,
    };
    change_status_in_tx(auth, &mut tx, caller, id, &edit).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The optional block body: no body (or only whitespace) means no reason; otherwise a JSON object
/// with an optional `reason` (trimmed, at most 500 characters, empty means none).
fn block_reason(body: &[u8]) -> Result<Option<String>, ApiError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let b: Option<BlockBody> = serde_json::from_slice(body)
        .map_err(|_| ApiError::validation().field("body", "field_invalid"))?;
    clean_reason(b.and_then(|b| b.reason))
}

/// A block reason: trimmed, at most 500 characters, empty means none. Shared with the bulk route.
pub(super) fn clean_reason(reason: Option<String>) -> Result<Option<String>, ApiError> {
    let reason = reason
        .map(|r| r.trim().to_owned())
        .filter(|r| !r.is_empty());
    if reason.as_ref().is_some_and(|r| r.chars().count() > 500) {
        return Err(ApiError::validation().field("reason", "field_too_long"));
    }
    Ok(reason)
}

pub(crate) async fn block<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let reason = block_reason(&body)?;
    change_status(
        &Auth::from_ref(&s),
        &caller,
        &id,
        Change::Block,
        false,
        reason,
    )
    .await
}

/// Live sessions of an account (no token material); a staff target also needs `staff.manage` and
/// the target's permissions, like every other action on staff accounts.
pub(crate) async fn sessions<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Json<AdminSessionList>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let id = parse_id(&id)?;
    let mut conn = auth.db().pool().acquire().await.map_err(db_err)?;
    let is_staff: Option<bool> = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.staff_credentials c WHERE c.user_id = u.id)
           FROM auth.users u WHERE u.id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let t = Target {
        status: String::new(),
        is_staff: is_staff.ok_or_else(ApiError::not_found)?,
    };
    guard_staff(&auth, &mut conn, &caller, id, &t).await?;
    let live = "user_id = $1 AND revoked_at IS NULL AND expires_at > now()";
    let rows: Vec<SessionRow> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT id, created_at, last_seen_at, expires_at, kind, left(user_agent, 200), ip_prefix
               FROM auth.sessions WHERE {live}
              ORDER BY created_at DESC, id DESC LIMIT 100"
    )))
    .bind(id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let count: i64 = kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM auth.sessions WHERE {live}"
    )))
    .bind(id)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(Json(AdminSessionList {
        results: rows
            .into_iter()
            .map(|r| AdminSession {
                id: r.0,
                created_at: r.1,
                last_seen_at: r.2,
                expires_at: r.3,
                staff: r.4 == "staff",
                device: crate::devices::device_label(r.5.as_deref()),
                user_agent: r.5,
                ip: r.6,
            })
            .collect(),
        count,
    }))
}

pub(crate) async fn unblock<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    change_status(
        &Auth::from_ref(&s),
        &caller,
        &id,
        Change::Unblock,
        false,
        None,
    )
    .await
}

pub(crate) async fn revoke_sessions<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Json<Revoked>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let id = parse_id(&id)?;
    if id == caller.user {
        return Err(self_denied());
    }
    let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
    let t = lock_target(&mut tx, id).await?;
    guard_staff(&auth, &mut tx, &caller, id, &t).await?;
    let revoked = end_sessions(&mut tx, id).await?;
    let kind = if t.is_staff { "staff" } else { "user" };
    audit(
        &mut tx,
        caller.user,
        "user.sessions_revoke",
        kind,
        id,
        json!({"sessions_revoked": revoked}),
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(Revoked { revoked }))
}
