//! Customers: search, detail, block / unblock, end sessions. Staff accounts show up here too,
//! but changing one also needs `staff.manage` and permissions at least equal to theirs.

use axum::{
    Json,
    body::Bytes,
    extract::{FromRef, State, rejection::BytesRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_api::PageQuery;
use kit_db::Uuid;
use kit_http::{ApiError, Path, Query};
use serde_json::json;

use super::{
    AdminSession, AdminSessionList, AdminUser, AdminUserPage, AdminUserSummary, BlockBody, Caller,
    Conn, IdentityView, STAFF_MANAGE, USERS_MANAGE, UserListQuery, audit, conflict, denied,
    end_sessions, is_owner, last_owner, no_nul, other_active_owners, parse_id, permissions_of,
    self_denied,
};
use crate::devices::Revoked;
use crate::search::{MATCHES, PhoneNeedle};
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

/// The condition for the status in `$6`. Every filter has a text of its own, so that each can use its
/// index; one text for all cases (`$6 IS NULL OR ...`) reads every account.
fn status_filter(status: Option<&str>) -> &'static str {
    match status {
        None => "$6::text IS NULL",
        Some("active") => "u.status = $6::text",
        // The second half is what lets the partial index `users_not_active` serve.
        Some(_) => "(u.status = $6::text AND u.status <> 'active')",
    }
}

/// The condition for the `staff` filter in `$7`.
fn staff_filter(staff: Option<bool>) -> &'static str {
    match staff {
        None => "$7::bool IS NULL",
        Some(true) => "($7::bool AND u.id IN (SELECT user_id FROM auth.staff_credentials))",
        Some(false) => {
            "(NOT $7::bool AND NOT EXISTS (SELECT 1 FROM auth.staff_credentials c WHERE c.user_id = u.id))"
        }
    }
}

pub(crate) async fn list<S>(
    State(s): State<S>,
    Query(q): Query<UserListQuery>,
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
    no_nul("search", term.unwrap_or_default())?;
    let id: Option<Uuid> = term.and_then(|t| t.parse().ok());
    let phone = term.and_then(PhoneNeedle::parse);
    let international = phone.as_ref().and_then(|p| p.international.as_ref());
    let national = phone.as_ref().and_then(|p| p.national.as_ref());
    let ending = phone.as_ref().and_then(|p| p.ending.as_ref());
    // Two texts instead of `$1 IS NULL OR ...`: that form would read every account.
    let matches = if term.is_some() {
        format!("u.id IN ({MATCHES} UNION SELECT $5::uuid)")
    } else {
        // Always true here; it gives the unused parameters their types.
        "num_nonnulls($1::text, $2::text, $3::text, $4::text, $5::uuid) = 0".to_owned()
    };
    let filter = format!(
        "{matches} AND {} AND {}",
        status_filter(q.status.as_deref()),
        staff_filter(q.staff)
    );
    let count: i64 = kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM auth.users u WHERE {filter}"
    )))
    .bind(term)
    .bind(international)
    .bind(national)
    .bind(ending)
    .bind(id)
    .bind(&q.status)
    .bind(q.staff)
    .fetch_one(auth.db().pool())
    .await
    .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<Row> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM auth.users u WHERE {filter}
         ORDER BY u.created_at DESC, u.id DESC LIMIT $8 OFFSET $9"
    )))
    .bind(term)
    .bind(international)
    .bind(national)
    .bind(ending)
    .bind(id)
    .bind(&q.status)
    .bind(q.staff)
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
    let row = row.ok_or_else(ApiError::not_found)?;
    let avatar_id = row.9;
    let u = summary(row);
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
    // Public URL of the profile picture, when there is one and storage is on.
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
/// routes and by the bulk route. Idempotent. Runs in the transaction of [`Caller::begin`], which
/// the caller commits.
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
    // Also for an active account: the limits come from failed sign-ins, not from the status.
    let unlocked =
        change == Change::Unblock && t.is_staff && crate::staff::unlock(auth, tx, id).await?;
    if t.status == to {
        if unlocked {
            audit(tx, caller.user, "staff.unlock", "staff", id, json!({})).await?;
            return Ok(Outcome::Changed);
        }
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
    let needed = if staff_endpoint {
        STAFF_MANAGE
    } else {
        USERS_MANAGE
    };
    let (mut tx, caller) = caller.begin(auth, needed, Some(id)).await?;
    let edit = StatusEdit {
        change,
        staff_endpoint,
        customers_only: false,
        reason,
    };
    change_status_in_tx(auth, &mut tx, &caller, id, &edit).await?;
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
    no_nul("reason", reason.as_deref().unwrap_or_default())?;
    Ok(reason)
}

pub(crate) async fn block<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let body = body.map_err(|e| match e.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "The request body is too large",
        ),
        _ => ApiError::validation().field("body", "field_invalid"),
    })?;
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
    let live = format!("s.user_id = $1 AND {}", crate::session::live(&auth));
    let rows: Vec<SessionRow> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT id, created_at, last_seen_at, expires_at, kind, left(user_agent, 200), ip_prefix
               FROM auth.sessions s WHERE {live}
              ORDER BY created_at DESC, id DESC LIMIT 100"
    )))
    .bind(id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let count: i64 = kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM auth.sessions s WHERE {live}"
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
    let (mut tx, caller) = caller.begin(&auth, USERS_MANAGE, Some(id)).await?;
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

#[cfg(test)]
mod tests {
    use kit_db::sqlx::{self, AssertSqlSafe};

    /// Reads the plans of the lookups a large customer base would slow down.
    #[tokio::test]
    async fn rare_accounts_and_role_members_are_found_by_index() {
        let db = kit_db::testing::TestDb::new(&[&crate::MIGRATIONS]).await;
        let mut tx = db.db().pool().begin().await.expect("tx");
        sqlx::raw_sql(
            "INSERT INTO auth.users (id, display_name, status)
             SELECT gen_random_uuid(), 'n' || n, CASE WHEN n % 1000 = 0 THEN 'blocked' ELSE 'active' END
               FROM generate_series(1, 20000) n;
             INSERT INTO auth.user_roles (user_id, role_id)
             SELECT u.id, r.id FROM auth.users u, auth.roles r WHERE r.name = 'customer';
             INSERT INTO auth.staff_credentials (user_id, email, password_hash, totp_sealed)
             SELECT id, id || '@example.test', 'x', 'x' FROM auth.users ORDER BY id LIMIT 5;
             ANALYZE auth.users;
             ANALYZE auth.user_roles;
             ANALYZE auth.staff_credentials;",
        )
        .execute(&mut *tx)
        .await
        .expect("rows");
        let page = |filter: &str| {
            format!(
                "SELECT u.id FROM auth.users u WHERE {filter}
                  ORDER BY u.created_at DESC, u.id DESC LIMIT 20"
            )
        };
        let blocked = super::status_filter(Some("blocked")).replace("$6", "'blocked'");
        let staff = super::staff_filter(Some(true)).replace("$7", "true");
        for (sql, index) in [
            (page(&blocked), "users_not_active"),
            (page(&staff), "users_pkey"),
            (
                "SELECT 1 FROM auth.user_roles WHERE role_id = '00000000-0000-0000-0000-000000000001'"
                    .to_owned(),
                "user_roles_role",
            ),
        ] {
            let plan: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!("EXPLAIN {sql}")))
                .fetch_all(&mut *tx)
                .await
                .expect("plan");
            let plan = plan.join("\n");
            assert!(plan.contains(index), "{index}:\n{plan}");
            assert!(!plan.contains("Seq Scan on users"), "{plan}");
        }
        drop(tx);
        db.cleanup().await;
    }
}
