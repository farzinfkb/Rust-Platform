//! Staff accounts: list, create, disable / enable, re-enrol the authenticator. `staff_edit` changes one.
//!
//! Creating an account shares `crate::staff::insert_staff` with the `staff-create` CLI, so the
//! password rule exists once. The creator supplies the initial password (it is hashed at once,
//! never returned and never logged); the answer carries the authenticator enrolment URI exactly
//! once, with `Cache-Control: no-store`. There is no e-mail invitation yet.

use std::collections::BTreeSet;

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_api::PageQuery;
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody, Path, Query};
use serde_json::json;

use super::users::{Change, change_status, guard_staff, lock_target};
use super::{
    AdminStaff, AdminStaffPage, Caller, STAFF_MANAGE, StaffCreate, StaffEnrolment, StaffListQuery,
    audit, conflict, end_sessions, parse_id, roles, self_denied,
};
use crate::staff::{
    CreateError, clear_throttle, hash_in_slot, insert_staff, new_totp, password_acceptable,
};
use crate::{Auth, normalize_email, session::db_err};

type Row = (
    Uuid,
    String,
    Option<String>,
    String,
    DateTime<Utc>,
    bool,
    Vec<String>,
    Option<DateTime<Utc>>,
);

macro_rules! select_staff {
    () => {
        "SELECT u.id, c.email, u.display_name, u.status, u.created_at,
                COALESCE(c.locked_until > now(), false),
                COALESCE((SELECT array_agg(r.name ORDER BY r.name) FROM auth.user_roles ur
                           JOIN auth.roles r ON r.id = ur.role_id WHERE ur.user_id = u.id), '{}'),
                (SELECT max(s.created_at) FROM auth.sessions s WHERE s.user_id = u.id AND s.kind = 'staff')
           FROM auth.staff_credentials c JOIN auth.users u ON u.id = c.user_id"
    };
}

async fn views(auth: &Auth, rows: Vec<Row>) -> Result<Vec<AdminStaff>, ApiError> {
    let emails: Vec<(Uuid, &str)> = rows.iter().map(|r| (r.0, r.1.as_str())).collect();
    let refused = crate::staff::refused(auth, &emails).await?;
    let view =
        |(id, email, display_name, status, created_at, locked, roles, last_login_at): Row| {
            AdminStaff {
                id,
                email,
                display_name,
                roles,
                totp_enabled: true,
                status,
                locked: locked || refused.contains(&id),
                created_at,
                last_login_at,
            }
        };
    Ok(rows.into_iter().map(view).collect())
}

/// One staff account as [`list`] shows it.
pub(super) async fn view(auth: &Auth, id: Uuid) -> Result<AdminStaff, ApiError> {
    let row: Vec<Row> = kit_db::sqlx::query_as(concat!(select_staff!(), " WHERE u.id = $1"))
        .bind(id)
        .fetch_all(auth.db().pool())
        .await
        .map_err(db_err)?;
    let found = views(auth, row).await?.pop();
    found.ok_or_else(ApiError::not_found)
}

/// The name of a staff account, trimmed; `None` for no name or a blank one.
pub(super) fn staff_name(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(name) = raw.map(str::trim).filter(|n| !crate::me::is_blank(n)) else {
        return Ok(None);
    };
    if name.chars().count() > 100 || name.chars().any(crate::me::unwanted_in_name) {
        return Err(ApiError::validation().field("display_name", "field_invalid"));
    }
    Ok(Some(name.to_owned()))
}

pub(crate) async fn list<S>(
    State(s): State<S>,
    Query(q): Query<StaffListQuery>,
) -> Result<Json<AdminStaffPage>, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let page = PageQuery {
        page: q.page,
        page_size: q.page_size,
    };
    let count: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM auth.staff_credentials")
        .fetch_one(auth.db().pool())
        .await
        .map_err(db_err)?;
    if page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let rows: Vec<Row> = kit_db::sqlx::query_as(concat!(
        select_staff!(),
        " ORDER BY c.email, u.id LIMIT $1 OFFSET $2"
    ))
    .bind(page.limit())
    .bind(page.offset())
    .fetch_all(auth.db().pool())
    .await
    .map_err(db_err)?;
    let results = views(&auth, rows).await?;
    Ok(Json(AdminStaffPage { results, count }))
}

/// A secret-bearing answer: shown once, never cached.
fn once(status: StatusCode, body: &StaffEnrolment) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(body),
    )
        .into_response()
}

pub(crate) async fn create<S>(
    State(s): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<StaffCreate>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let auth = Auth::from_ref(&s);
    let email = normalize_email(&body.email)
        .ok_or_else(|| ApiError::validation().field("email", "email_invalid"))?;
    if !password_acceptable(&body.password) {
        return Err(ApiError::validation().field("password", "password_too_short"));
    }
    let name = staff_name(body.display_name.as_deref())?;
    let names: BTreeSet<String> = body.roles.iter().map(|r| r.trim().to_owned()).collect();
    if names.len() > 20 {
        return Err(ApiError::validation().field("roles", "field_invalid"));
    }

    // Before the transaction: it takes a while, and other admin writes wait for this one.
    let hash = hash_in_slot(&body.password).await?;
    let (mut tx, caller) = caller.begin(&auth, STAFF_MANAGE, None).await?;
    let found = roles::by_names(&mut tx, &names).await?;
    if found.len() != names.len() || found.iter().any(|r| !r.staff) {
        return Err(ApiError::validation().field("roles", "role_unknown"));
    }
    for r in &found {
        caller.must_hold(&roles::effective(&auth, r))?;
    }
    let list: Vec<&str> = names.iter().map(String::as_str).collect();
    let created = insert_staff(&auth, &mut tx, &email, name.as_deref(), &hash, &list)
        .await
        .map_err(|e| match e {
            CreateError::EmailTaken => conflict("email_taken", "This e-mail is already in use"),
            CreateError::Email => ApiError::validation().field("email", "email_invalid"),
            CreateError::Password => ApiError::validation().field("password", "password_too_short"),
            CreateError::UnknownRole(_) => ApiError::validation().field("roles", "role_unknown"),
            // The database text can repeat the e-mail address: do not log it.
            CreateError::Db(_) => {
                tracing::error!("staff account insert failed");
                ApiError::internal()
            }
        })?;
    audit(
        &mut tx,
        caller.user,
        "staff.create",
        "staff",
        created.user_id,
        json!({"roles": names}),
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    Ok(once(
        StatusCode::CREATED,
        &StaffEnrolment {
            id: created.user_id,
            otpauth_uri: created.otpauth_uri,
        },
    ))
}

pub(crate) async fn disable<S>(
    State(s): State<S>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Response, ApiError>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    change_status(&Auth::from_ref(&s), &caller, &id, Change::Block, true, None).await
}

pub(crate) async fn enable<S>(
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
        true,
        None,
    )
    .await
}

pub(crate) async fn reset_totp<S>(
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
    if id == caller.user {
        return Err(self_denied());
    }
    let (mut tx, caller) = caller.begin(&auth, STAFF_MANAGE, Some(id)).await?;
    let t = lock_target(&mut tx, id).await?;
    if !t.is_staff {
        return Err(ApiError::not_found());
    }
    guard_staff(&auth, &mut tx, &caller, id, &t).await?;
    let email: String =
        kit_db::sqlx::query_scalar("SELECT email FROM auth.staff_credentials WHERE user_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
    let (sealed, otpauth_uri) = new_totp(&auth, id, &email).map_err(|e| {
        tracing::error!(error = %e, "cannot seal a TOTP secret");
        ApiError::internal()
    })?;
    kit_db::sqlx::query(
        "UPDATE auth.staff_credentials SET totp_sealed = $2, totp_last_step = 0,
                failed_count = 0, locked_until = NULL, updated_at = now() WHERE user_id = $1",
    )
    .bind(id)
    .bind(sealed)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    let revoked = end_sessions(&auth, &mut tx, id).await?;
    let passkeys = crate::webauthn::remove_all(&mut tx, id).await?;
    clear_throttle(&auth, &mut tx, id, &email)
        .await
        .map_err(db_err)?;
    audit(
        &mut tx,
        caller.user,
        "staff.totp_reset",
        "staff",
        id,
        json!({"sessions_revoked": revoked, "passkeys_removed": passkeys}),
    )
    .await?;
    tx.commit().await.map_err(db_err)?;
    Ok(once(StatusCode::OK, &StaffEnrolment { id, otpauth_uri }))
}
