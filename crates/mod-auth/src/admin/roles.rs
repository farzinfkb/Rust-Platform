//! Roles and permissions, and giving roles to staff accounts.
//!
//! API-made roles are always staff roles, so their permissions only ever apply in sessions
//! opened with password + TOTP. Roles that are not staff roles (`customer`, `reseller`) belong to
//! the modules that grant them (`RolePort`) and are never changed here. The `owner` role (all
//! permissions) is fixed. Built-in staff roles (`support`, `hr_manager`) cannot be renamed or
//! deleted, and their permissions change only at the hand of a caller holding every permission.

use std::collections::{BTreeSet, HashMap};

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody, Path};
use serde_json::json;

use super::users::lock_target;
use super::{
    Caller, Conn, PermissionPage, PermissionView, ROLES_MANAGE, RoleCreate, RoleGrant, RolePage,
    RolePatch, RoleView, STAFF_MANAGE, audit, conflict, declared, is_foreign_key_violation,
    is_unique_violation, last_owner, other_active_owners, parse_id, permissions_of, self_denied,
};
use crate::{Auth, session::db_err};

pub(super) struct RoleRow {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub staff: bool,
    pub all_perms: bool,
    pub perms: Vec<String>,
    pub built_in: bool,
    pub created_at: DateTime<Utc>,
}

type Tuple = (
    Uuid,
    String,
    Option<String>,
    bool,
    bool,
    Vec<String>,
    bool,
    DateTime<Utc>,
);

const SELECT: &str =
    "SELECT r.id, r.name, r.description, r.staff, r.all_perms, r.perms, r.built_in, r.created_at
    FROM auth.roles r";

fn row(t: Tuple) -> RoleRow {
    RoleRow {
        id: t.0,
        name: t.1,
        description: t.2,
        staff: t.3,
        all_perms: t.4,
        perms: t.5,
        built_in: t.6,
        created_at: t.7,
    }
}

/// Roles by name (unknown names are simply missing from the answer).
pub(super) async fn by_names(
    conn: &mut Conn,
    names: &BTreeSet<String>,
) -> Result<Vec<RoleRow>, ApiError> {
    // No role has a NUL in its name, and Postgres refuses a text with one.
    let names: Vec<String> = names
        .iter()
        .filter(|n| !n.contains('\0'))
        .cloned()
        .collect();
    let rows: Vec<Tuple> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "{SELECT} WHERE r.name = ANY($1)"
    )))
    .bind(names)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(rows.into_iter().map(row).collect())
}

async fn by_id(conn: &mut Conn, id: Uuid, lock: bool) -> Result<RoleRow, ApiError> {
    let suffix = if lock { " FOR UPDATE OF r" } else { "" };
    let t: Option<Tuple> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "{SELECT} WHERE r.id = $1{suffix}"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    t.map(row).ok_or_else(ApiError::not_found)
}

/// What holding this role gives (an all-permissions role is every declared permission).
pub(super) fn effective(auth: &Auth, r: &RoleRow) -> BTreeSet<String> {
    declared(auth, r.all_perms, &r.perms)
}

/// How many accounts hold each of `roles`. Only for answers that show it: every customer counts for
/// the customer role.
async fn members(conn: &mut Conn, roles: &[Uuid]) -> Result<HashMap<Uuid, i64>, ApiError> {
    let counts: Vec<(Uuid, i64)> = kit_db::sqlx::query_as(
        "SELECT r.id, (SELECT count(*) FROM auth.user_roles ur WHERE ur.role_id = r.id)
           FROM unnest($1::uuid[]) r (id)",
    )
    .bind(roles)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(counts.into_iter().collect())
}

/// The role as the API shows it, read back on `conn`.
async fn load_view(auth: &Auth, conn: &mut Conn, id: Uuid) -> Result<RoleView, ApiError> {
    let r = by_id(conn, id, false).await?;
    let count = members(conn, &[id]).await?;
    Ok(view(auth, &r, count.get(&id).copied().unwrap_or(0)))
}

fn view(auth: &Auth, r: &RoleRow, member_count: i64) -> RoleView {
    RoleView {
        id: r.id,
        name: r.name.clone(),
        description: r.description.clone(),
        permissions: effective(auth, r).into_iter().collect(),
        all_permissions: r.all_perms,
        staff: r.staff,
        built_in: r.built_in,
        member_count,
        created_at: r.created_at,
    }
}

fn immutable() -> ApiError {
    conflict(
        "role_immutable",
        "This role cannot be changed through the admin API",
    )
}

/// 2..=40 characters, `a-z0-9_`, starting with a letter.
fn valid_name(n: &str) -> bool {
    let len = n.chars().count();
    (2..=40).contains(&len)
        && n.starts_with(|c: char| c.is_ascii_lowercase())
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn check_name(n: &str) -> Result<String, ApiError> {
    let n = n.trim();
    if valid_name(n) {
        Ok(n.to_owned())
    } else {
        Err(ApiError::validation().field("name", "field_invalid"))
    }
}

fn check_description(d: Option<&str>) -> Result<Option<String>, ApiError> {
    let d = d.map(str::trim).filter(|d| !d.is_empty());
    match d {
        Some(d) if d.chars().count() > 200 || d.chars().any(char::is_control) => {
            Err(ApiError::validation().field("description", "field_invalid"))
        }
        _ => Ok(d.map(str::to_owned)),
    }
}

/// Every name must be a declared permission (422 `permission_unknown` otherwise).
fn check_permissions(auth: &Auth, names: &[String]) -> Result<BTreeSet<String>, ApiError> {
    let known = &auth.config().known_permissions;
    let mut out = BTreeSet::new();
    for n in names {
        let n = n.trim();
        if !known.iter().any(|k| k == n) {
            return Err(ApiError::validation().field("permissions", "permission_unknown"));
        }
        out.insert(n.to_owned());
    }
    Ok(out)
}

/// Refuses (403 `escalation_denied`) unless the caller holds every permission of every member of the
/// role: taking permissions out of it demotes them all, and only somebody at least as strong may
/// demote.
async fn guard_members(
    auth: &Auth,
    conn: &mut Conn,
    caller: &Caller,
    role: Uuid,
) -> Result<(), ApiError> {
    let held: Vec<(bool, Vec<String>)> = kit_db::sqlx::query_as(
        "SELECT r.all_perms, r.perms FROM auth.roles r
          WHERE r.id IN (SELECT o.role_id FROM auth.user_roles m
                           JOIN auth.user_roles o ON o.user_id = m.user_id WHERE m.role_id = $1)",
    )
    .bind(role)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    for (all, perms) in held {
        caller.must_hold(&declared(auth, all, &perms))?;
    }
    Ok(())
}

/// Holders of this role other than the caller are fine; the caller being one is not (a role you
/// belong to is not yours to widen, rename or delete) unless they hold every permission.
async fn guard_own_role(
    auth: &Auth,
    conn: &mut Conn,
    caller: &Caller,
    role: &RoleRow,
) -> Result<(), ApiError> {
    if caller.holds_all(auth) {
        return Ok(());
    }
    let member: bool = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.user_roles WHERE user_id = $1 AND role_id = $2)",
    )
    .bind(caller.user)
    .bind(role.id)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    if member {
        return Err(self_denied());
    }
    // A role stronger than the caller is not theirs to edit either.
    caller.must_hold(&effective(auth, role))
}

pub(crate) async fn list<S>(State(s): State<S>, caller: Caller) -> Result<Json<RolePage>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    caller.require_any(&[ROLES_MANAGE, STAFF_MANAGE])?;
    let auth = Auth::from_ref(&s);
    let mut conn = auth.db().pool().acquire().await.map_err(db_err)?;
    let rows: Vec<Tuple> = kit_db::sqlx::query_as(kit_db::sqlx::AssertSqlSafe(format!(
        "{SELECT} ORDER BY r.built_in DESC, r.name"
    )))
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let rows: Vec<RoleRow> = rows.into_iter().map(row).collect();
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let counts = members(&mut conn, &ids).await?;
    let results: Vec<RoleView> = rows
        .iter()
        .map(|r| view(&auth, r, counts.get(&r.id).copied().unwrap_or(0)))
        .collect();
    let count = i64::try_from(results.len()).unwrap_or(i64::MAX);
    Ok(Json(RolePage { results, count }))
}

pub(crate) async fn detail<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Json<RoleView>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    caller.require_any(&[ROLES_MANAGE, STAFF_MANAGE])?;
    let auth = Auth::from_ref(&s);
    let mut conn = auth.db().pool().acquire().await.map_err(db_err)?;
    let id = parse_id(&id)?;
    load_view(&auth, &mut conn, id).await.map(Json)
}

pub(crate) async fn permissions<S>(
    State(s): State<S>,
    caller: Caller,
) -> Result<Json<PermissionPage>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    caller.require_any(&[ROLES_MANAGE, STAFF_MANAGE])?;
    let auth = Auth::from_ref(&s);
    let names: BTreeSet<&String> = auth.config().known_permissions.iter().collect();
    let results: Vec<PermissionView> = names
        .into_iter()
        .map(|n| PermissionView {
            module: n.split('.').next().unwrap_or_default().to_owned(),
            description: auth.permission_description(n).map(str::to_owned),
            name: n.clone(),
        })
        .collect();
    let count = i64::try_from(results.len()).unwrap_or(i64::MAX);
    Ok(Json(PermissionPage { results, count }))
}

pub(crate) async fn create<S>(
    State(s): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<RoleCreate>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let name = check_name(&body.name)?;
    let description = check_description(body.description.as_deref())?;
    let perms = check_permissions(&auth, &body.permissions)?;
    let list: Vec<String> = perms.iter().cloned().collect();
    let id = kit_db::new_id();
    let (mut tx, caller) = caller.begin(&auth, ROLES_MANAGE, None).await?;
    caller.must_hold(&perms)?;
    kit_db::sqlx::query(
        "INSERT INTO auth.roles (id, name, staff, perms, description) VALUES ($1, $2, true, $3, $4)",
    )
    .bind(id)
    .bind(&name)
    .bind(&list)
    .bind(&description)
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        if is_unique_violation(&e) {
            conflict("role_exists", "A role with this name exists")
        } else {
            db_err(e)
        }
    })?;
    audit(
        &mut tx,
        caller.user,
        "role.create",
        "role",
        id,
        json!({"name": name, "permissions": list}),
    )
    .await?;
    let created = load_view(&auth, &mut tx, id).await?;
    tx.commit().await.map_err(db_err)?;
    let mut resp = (StatusCode::CREATED, Json(created)).into_response();
    if let Ok(v) = HeaderValue::from_str(&format!("/api/v1/admin/roles/{id}")) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    Ok(resp)
}

pub(crate) async fn update<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<RolePatch>,
) -> Result<Json<RoleView>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let id = parse_id(&id)?;
    let name = body.name.as_deref().map(check_name).transpose()?;
    let description = body
        .description
        .as_ref()
        .map(|d| check_description(d.as_deref()))
        .transpose()?;
    let perms = body
        .permissions
        .as_deref()
        .map(|p| check_permissions(&auth, p))
        .transpose()?;

    let (mut tx, caller) = caller.begin(&auth, ROLES_MANAGE, None).await?;
    let role = by_id(&mut tx, id, true).await?;
    if role.all_perms || !role.staff {
        return Err(immutable());
    }
    if role.built_in {
        if name.as_ref().is_some_and(|n| *n != role.name) {
            return Err(immutable());
        }
        if !caller.holds_all(&auth) {
            return Err(super::escalation());
        }
    }
    guard_own_role(&auth, &mut tx, &caller, &role).await?;
    if let Some(p) = &perms {
        caller.must_hold(p)?;
    }

    let new_name = name.unwrap_or_else(|| role.name.clone());
    let new_description = description.unwrap_or_else(|| role.description.clone());
    let before: BTreeSet<String> = role.perms.iter().cloned().collect();
    let new_perms = perms.unwrap_or_else(|| before.clone());
    if !before.is_subset(&new_perms) {
        guard_members(&auth, &mut tx, &caller, id).await?;
    }
    let mut detail = serde_json::Map::new();
    if new_name != role.name {
        detail.insert("name_before".into(), json!(role.name));
        detail.insert("name_after".into(), json!(new_name));
    }
    if new_perms != before {
        detail.insert("permissions_before".into(), json!(before));
        detail.insert("permissions_after".into(), json!(new_perms));
    }
    if new_description != role.description {
        detail.insert("description_changed".into(), json!(true));
    }
    if !detail.is_empty() {
        kit_db::sqlx::query(
            "UPDATE auth.roles SET name = $2, description = $3, perms = $4 WHERE id = $1",
        )
        .bind(id)
        .bind(&new_name)
        .bind(&new_description)
        .bind(new_perms.iter().cloned().collect::<Vec<String>>())
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            if is_unique_violation(&e) {
                conflict("role_exists", "A role with this name exists")
            } else {
                db_err(e)
            }
        })?;
        audit(
            &mut tx,
            caller.user,
            "role.update",
            "role",
            id,
            detail.into(),
        )
        .await?;
    }
    let updated = load_view(&auth, &mut tx, id).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(Json(updated))
}

pub(crate) async fn remove<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let id = parse_id(&id)?;
    let (mut tx, caller) = caller.begin(&auth, ROLES_MANAGE, None).await?;
    let role = by_id(&mut tx, id, true).await?;
    if role.built_in || role.all_perms || !role.staff {
        return Err(immutable());
    }
    guard_own_role(&auth, &mut tx, &caller, &role).await?;
    let in_use = || conflict("role_in_use", "The role still has members");
    let held: bool = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.user_roles WHERE role_id = $1)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    if held {
        return Err(in_use());
    }
    kit_db::sqlx::query("DELETE FROM auth.roles WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            // A grant of the role committed after the look at its members.
            if is_foreign_key_violation(&e) {
                in_use()
            } else {
                db_err(e)
            }
        })?;
    audit(
        &mut tx,
        caller.user,
        "role.delete",
        "role",
        id,
        json!({"name": role.name, "permissions": effective(&auth, &role)}),
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The staff role to give or take: it must exist and be a staff role the caller fully holds.
async fn assignable(
    auth: &Auth,
    conn: &mut Conn,
    caller: &Caller,
    name: &str,
) -> Result<Option<RoleRow>, ApiError> {
    let found = by_names(conn, &BTreeSet::from([name.to_owned()])).await?;
    let Some(role) = found.into_iter().next() else {
        return Ok(None);
    };
    if !role.staff {
        return Err(immutable());
    }
    caller.must_hold(&effective(auth, &role))?;
    Ok(Some(role))
}

pub(crate) async fn grant<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<RoleGrant>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let id = parse_id(&id)?;
    if id == caller.user {
        return Err(self_denied());
    }
    let (mut tx, caller) = caller.begin(&auth, ROLES_MANAGE, Some(id)).await?;
    let t = lock_target(&mut tx, id).await?;
    if !t.is_staff {
        return Err(conflict(
            "not_staff_user",
            "Only staff accounts get staff roles",
        ));
    }
    // A staff account stronger than the caller is not theirs to change.
    caller.must_hold(&permissions_of(&auth, &mut tx, id).await?)?;
    let role = assignable(&auth, &mut tx, &caller, body.role.trim())
        .await?
        .ok_or_else(|| ApiError::validation().field("role", "role_unknown"))?;
    let done = kit_db::sqlx::query(
        "INSERT INTO auth.user_roles (user_id, role_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(role.id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    if done.rows_affected() == 1 {
        audit(
            &mut tx,
            caller.user,
            "user.role_grant",
            "staff",
            id,
            json!({"role": role.name}),
        )
        .await?;
    }
    tx.commit().await.map_err(db_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(crate) async fn revoke<S>(
    State(s): State<S>,
    caller: Caller,
    Path((id, role_name)): Path<(String, String)>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let id = parse_id(&id)?;
    if id == caller.user {
        return Err(self_denied());
    }
    let (mut tx, caller) = caller.begin(&auth, ROLES_MANAGE, Some(id)).await?;
    lock_target(&mut tx, id).await?;
    // Taking a role from someone stronger than the caller would let a junior admin demote them.
    caller.must_hold(&permissions_of(&auth, &mut tx, id).await?)?;
    let role = assignable(&auth, &mut tx, &caller, &role_name)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let held: bool = kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.user_roles WHERE user_id = $1 AND role_id = $2)",
    )
    .bind(id)
    .bind(role.id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    if held {
        if role.all_perms && other_active_owners(&mut tx, id).await? == 0 {
            return Err(last_owner());
        }
        kit_db::sqlx::query("DELETE FROM auth.user_roles WHERE user_id = $1 AND role_id = $2")
            .bind(id)
            .bind(role.id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        audit(
            &mut tx,
            caller.user,
            "user.role_revoke",
            "staff",
            id,
            json!({"role": role.name}),
        )
        .await?;
    }
    tx.commit().await.map_err(db_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
