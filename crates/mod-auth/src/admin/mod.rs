//! Admin API: customers, staff accounts and roles.
//!
//! Security rules, enforced here and nowhere else (tests in `tests/admin.rs`):
//! - Permissions are the caller's own, read per request (`Principal`); a role change applies to
//!   the next request.
//! - A caller can only give, change or take away what they hold themselves: a role's permissions
//!   must be a subset of the caller's. Callers holding every declared permission are the only
//!   ones who may edit built-in staff roles.
//! - Nobody changes their own roles, status or sessions here, nor edits a role they belong to
//!   (unless they hold every permission).
//! - The last active holder of an all-permissions role cannot be demoted, blocked or disabled.
//! - Staff accounts whose permissions the caller lacks cannot be disabled, re-enrolled or have
//!   their sessions ended or roles given or taken by that caller, nor lose permissions through an edit
//!   of a role they hold.
//! - Every change writes `auth.admin_audit` in the same transaction: ids, names, counts, masked
//!   contact values and the reason a staff member typed. The table is append-only (a trigger).

mod audit;
mod bulk;
mod contact;
mod deletion;
mod model;
mod roles;
mod staff;
mod tokens;
mod users;

use std::collections::BTreeSet;

use axum::{
    extract::{FromRef, FromRequestParts},
    http::{StatusCode, request::Parts},
    routing::{delete, get, patch, post},
};
use kit_api::{Access, ErrorSpec, Method, Principal, Route};
use kit_db::Uuid;
use kit_http::ApiError;
use serde_json::Value;

use crate::Auth;
use crate::devices::Revoked;
use crate::session::db_err;
pub use contact::{CONTACT_CHANGED_BY_STAFF, ContactNotices};
pub(crate) use deletion::{
    AdminDeletionPage, AdminDeletionRequest, DeletionDecision, DeletionQuery,
};
pub(crate) use model::*;

pub(crate) const USERS_VIEW: &str = "users.view";
pub(crate) const USERS_MANAGE: &str = "users.manage";
pub(crate) const STAFF_MANAGE: &str = "staff.manage";
pub(crate) const ROLES_MANAGE: &str = "roles.manage";
/// Either lets its holder read roles, permissions and the audit log of this module.
const ROLES_OR_STAFF: &[&str] = &[ROLES_MANAGE, STAFF_MANAGE];

/// What the panel's catalogue shows for this module's permissions.
pub(crate) const DESCRIPTIONS: &[(&str, &str)] = &[
    ("admin.access", "Open the admin panel"),
    (USERS_VIEW, "View customer accounts"),
    (
        USERS_MANAGE,
        "Block or unblock customers and end their sessions",
    ),
    (
        contact::CONTACT_MANAGE,
        "Replace a customer's phone or e-mail (can hand over the account: audited, notifies the old contact)",
    ),
    (
        deletion::DELETE_MANAGE,
        "Approve or reject customers' account deletion requests (erases the customer's personal data for good: audited, reason required)",
    ),
    (STAFF_MANAGE, "Create, disable and re-enrol staff accounts"),
    (
        ROLES_MANAGE,
        "Create and edit roles and give or take away roles",
    ),
];

// ---- errors ------------------------------------------------------------------------------

pub(crate) fn denied() -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "permission_denied", "Not allowed")
}

pub(crate) fn self_denied() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "self_action_denied",
        "You cannot do this to your own account",
    )
}

pub(crate) fn escalation() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "escalation_denied",
        "This needs permissions you do not hold",
    )
}

pub(crate) fn conflict(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code, message)
}

pub(crate) fn last_owner() -> ApiError {
    conflict(
        "last_all_permissions_holder",
        "The last holder of the all-permissions role cannot be changed",
    )
}

pub(crate) use kit_db::is_unique_violation;

/// A row that others still refer to, or that refers to one that is gone.
pub(crate) fn is_foreign_key_violation(e: &kit_db::sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.is_foreign_key_violation())
}

/// 422 for a text with a NUL character: valid JSON, but Postgres cannot store or compare it.
pub(crate) fn no_nul(field: &'static str, text: &str) -> Result<(), ApiError> {
    if text.contains('\0') {
        Err(ApiError::validation().field(field, "field_invalid"))
    } else {
        Ok(())
    }
}

/// A path id; anything that is not a UUID is a plain 404.
pub(crate) fn parse_id(s: &str) -> Result<Uuid, ApiError> {
    s.parse().map_err(|_| ApiError::not_found())
}

// ---- caller ------------------------------------------------------------------------------

/// The signed-in caller with the permissions the session layer resolved for this request.
pub(crate) struct Caller {
    pub user: Uuid,
    pub perms: BTreeSet<String>,
    credential: Option<Credential>,
}

/// What the request was signed in with.
#[derive(Clone, Copy)]
enum Credential {
    Session(Uuid),
    Token(Uuid),
}

impl Caller {
    pub(crate) fn has(&self, perm: &str) -> bool {
        self.perms.contains(perm)
    }

    /// 403 unless the caller holds at least one of `perms`.
    pub(crate) fn require_any(&self, perms: &[&str]) -> Result<(), ApiError> {
        if perms.iter().any(|p| self.has(p)) {
            Ok(())
        } else {
            Err(denied())
        }
    }

    /// The caller holds every declared permission (the `owner` role, or an equivalent).
    pub(crate) fn holds_all(&self, auth: &Auth) -> bool {
        let known = &auth.config().known_permissions;
        !known.is_empty() && known.iter().all(|p| self.perms.contains(p))
    }

    /// Starts the transaction of an admin write. The session layer looked at the caller before the
    /// body arrived, and an owner may have disabled or demoted them since: this locks the caller and
    /// looks again, so a change made here is one the caller may still make when it commits. Returns
    /// the caller with what is left of their permissions; use that one from here on.
    ///
    /// Admin writes run one after the other (the lock on the owner roles), and the caller and
    /// `target` are locked in the order of their ids, so two staff members acting on each other
    /// cannot deadlock.
    ///
    /// 401 when the account, session or token is no longer good, 403 without `needed`.
    pub(crate) async fn begin(
        &self,
        auth: &Auth,
        needed: &str,
        target: Option<Uuid>,
    ) -> Result<(Tx, Caller), ApiError> {
        let mut tx = auth.db().pool().begin().await.map_err(db_err)?;
        lock_owner_roles(&mut tx).await?;
        let ids: Vec<Uuid> = std::iter::once(self.user).chain(target).collect();
        let locked: Vec<(Uuid, String)> = kit_db::sqlx::query_as(
            "SELECT id, status FROM auth.users WHERE id = ANY($1) ORDER BY id FOR UPDATE",
        )
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        let active = locked
            .iter()
            .any(|(id, status)| *id == self.user && status == "active");
        let kind = match self.credential {
            Some(Credential::Session(id)) => {
                crate::session::open_kind(auth, &mut tx, self.user, id).await?
            }
            Some(Credential::Token(id)) => crate::api_tokens::is_live(&mut tx, self.user, id)
                .await?
                .then(|| "staff".to_owned()),
            None => None,
        };
        let Some(kind) = kind.filter(|_| active) else {
            return Err(crate::session::signed_out());
        };
        let (_, current) = crate::session::permissions_in(auth, &mut tx, self.user, &kind).await?;
        let caller = Caller {
            user: self.user,
            perms: self.perms.intersection(&current).cloned().collect(),
            credential: self.credential,
        };
        caller.require_any(&[needed])?;
        Ok((tx, caller))
    }

    /// 403 `escalation_denied` unless every permission in `needed` is the caller's.
    pub(crate) fn must_hold(&self, needed: &BTreeSet<String>) -> Result<(), ApiError> {
        if needed.is_subset(&self.perms) {
            Ok(())
        } else {
            Err(escalation())
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let p = parts.extensions.get::<Principal>();
        let user = p
            .and_then(|p| p.user_id.as_deref())
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "not_authenticated",
                    "Sign in required",
                )
            })?;
        Ok(Caller {
            user,
            perms: p.map(|p| p.permissions.clone()).unwrap_or_default(),
            credential: match (
                parts.extensions.get::<crate::TokenInfo>(),
                parts.extensions.get::<crate::SessionInfo>(),
            ) {
                (Some(t), _) => Some(Credential::Token(t.id)),
                (None, Some(s)) => Some(Credential::Session(s.id)),
                (None, None) => None,
            },
        })
    }
}

// ---- shared database helpers --------------------------------------------------------------

type Conn = kit_db::sqlx::PgConnection;
type Tx = kit_db::sqlx::Transaction<'static, kit_db::sqlx::Postgres>;

/// One audit row, written in the caller's transaction. `detail` holds names, counts, masked values
/// and the reason of the change: never a contact value or a secret. It cannot be erased later.
pub(crate) async fn audit(
    conn: &mut Conn,
    actor: Uuid,
    action: &str,
    target_kind: &str,
    target: Uuid,
    detail: Value,
) -> Result<(), ApiError> {
    kit_db::sqlx::query(
        "INSERT INTO auth.admin_audit (id, actor_id, action, target_kind, target_id, detail)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(kit_db::new_id())
    .bind(actor)
    .bind(action)
    .bind(target_kind)
    .bind(target)
    .bind(detail)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Serializes admin writes, above all the changes that can remove an all-permissions holder (row
/// locks on those roles). Always the first lock of a transaction.
pub(crate) async fn lock_owner_roles(conn: &mut Conn) -> Result<(), ApiError> {
    kit_db::sqlx::query("SELECT id FROM auth.roles WHERE all_perms FOR UPDATE")
        .fetch_all(&mut *conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Active holders of an all-permissions role other than `except`.
pub(crate) async fn other_active_owners(conn: &mut Conn, except: Uuid) -> Result<i64, ApiError> {
    kit_db::sqlx::query_scalar(
        "SELECT count(DISTINCT ur.user_id) FROM auth.user_roles ur
           JOIN auth.roles r ON r.id = ur.role_id JOIN auth.users u ON u.id = ur.user_id
          WHERE r.all_perms AND u.status = 'active' AND ur.user_id <> $1",
    )
    .bind(except)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)
}

/// Whether `user` holds an all-permissions role.
pub(crate) async fn is_owner(conn: &mut Conn, user: Uuid) -> Result<bool, ApiError> {
    kit_db::sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth.user_roles ur JOIN auth.roles r ON r.id = ur.role_id
                         WHERE ur.user_id = $1 AND r.all_perms)",
    )
    .bind(user)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)
}

/// Ends every live session, API token, pending staff sign-in and Telegram sign-in of `user`; returns how many
/// sessions (every caller: block, disable, TOTP reset and "sign out everywhere" ends the tokens too).
pub(crate) async fn end_sessions(conn: &mut Conn, user: Uuid) -> Result<u64, ApiError> {
    let n = kit_db::sqlx::query(
        "UPDATE auth.sessions SET revoked_at = now()
          WHERE user_id = $1 AND revoked_at IS NULL AND expires_at > now()",
    )
    .bind(user)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?
    .rows_affected();
    crate::api_tokens::revoke_all(conn, user).await?;
    for sql in [
        "DELETE FROM auth.staff_challenges WHERE user_id = $1",
        "DELETE FROM auth.webauthn_challenges WHERE user_id = $1",
        // One confirmed in the bot becomes a session as soon as the browser asks.
        crate::telegram::FORGET_LOGINS,
    ] {
        kit_db::sqlx::query(sql)
            .bind(user)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
    }
    Ok(n)
}

/// The declared permissions among `perms`; every one of them for an all-permissions role.
///
/// A role can still hold a permission that the app declared once and no longer does. It opens
/// nothing and nobody can hold it, so it must not make its role or its members untouchable.
pub(crate) fn declared(auth: &Auth, all: bool, perms: &[String]) -> BTreeSet<String> {
    let known = auth.config().known_permissions.iter();
    known
        .filter(|k| all || perms.contains(k))
        .cloned()
        .collect()
}

/// Permissions a user's roles give (an all-permissions role expands to every declared one).
pub(crate) async fn permissions_of(
    auth: &Auth,
    conn: &mut Conn,
    user: Uuid,
) -> Result<BTreeSet<String>, ApiError> {
    let rows: Vec<(bool, Vec<String>)> = kit_db::sqlx::query_as(
        "SELECT r.all_perms, r.perms FROM auth.user_roles ur
           JOIN auth.roles r ON r.id = ur.role_id WHERE ur.user_id = $1",
    )
    .bind(user)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let mut out = BTreeSet::new();
    for (all, perms) in rows {
        out.extend(declared(auth, all, &perms));
    }
    Ok(out)
}

// ---- routes ------------------------------------------------------------------------------

const ACTION_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "last_all_permissions_holder",
    },
    ErrorSpec {
        status: 409,
        code: "invalid_state",
    },
];
const BULK_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "permission_denied",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const BLOCK_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "last_all_permissions_holder",
    },
    ErrorSpec {
        status: 409,
        code: "invalid_state",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const CONTACT_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "identifier_in_use",
    },
    ErrorSpec {
        status: 409,
        code: "contact_unchanged",
    },
    ErrorSpec {
        status: 409,
        code: "not_customer_user",
    },
    ErrorSpec {
        status: 409,
        code: "invalid_state",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];
const DELETION_LIST_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const DELETION_APPROVE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "invalid_state",
    },
    ErrorSpec {
        status: 409,
        code: "not_customer_user",
    },
    ErrorSpec {
        status: 409,
        code: "deletion_open_orders",
    },
    ErrorSpec {
        status: 409,
        code: "deletion_unpaid_invoices",
    },
    ErrorSpec {
        status: 409,
        code: "deletion_wallet_balance",
    },
    ErrorSpec {
        status: 409,
        code: "deletion_reseller_debt",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
    ErrorSpec {
        status: 503,
        code: "deletion_unavailable",
    },
];
const DELETION_REJECT_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "invalid_state",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const SESSIONS_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "permission_denied",
    },
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
];
const LIST_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const NOT_FOUND: &[ErrorSpec] = &[ErrorSpec {
    status: 404,
    code: "not_found",
}];
const ANY_OF_ERRORS: &[ErrorSpec] = &[ErrorSpec {
    status: 403,
    code: "permission_denied",
}];
const ANY_OF_NOT_FOUND: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "permission_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
];
const AUDIT_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "permission_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 422,
        code: "validation_failed",
    },
];
const STAFF_CREATE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 409,
        code: "email_taken",
    },
    // Every place for a password hash is taken.
    ErrorSpec {
        status: 429,
        code: "rate_limited",
    },
];
const ROLE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "role_exists",
    },
    ErrorSpec {
        status: 409,
        code: "role_immutable",
    },
    ErrorSpec {
        status: 409,
        code: "role_in_use",
    },
];
const GRANT_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "role_immutable",
    },
    ErrorSpec {
        status: 409,
        code: "not_staff_user",
    },
    ErrorSpec {
        status: 409,
        code: "last_all_permissions_holder",
    },
];

const REVOKE_ERRORS: &[ErrorSpec] = &[
    ErrorSpec {
        status: 403,
        code: "escalation_denied",
    },
    ErrorSpec {
        status: 403,
        code: "self_action_denied",
    },
    ErrorSpec {
        status: 404,
        code: "not_found",
    },
    ErrorSpec {
        status: 409,
        code: "role_immutable",
    },
    ErrorSpec {
        status: 409,
        code: "last_all_permissions_holder",
    },
];

/// The admin routes. Everything that can hand out access (staff, roles, TOTP) stays out of the
/// MCP tool catalog.
pub(crate) fn routes<S>() -> Vec<Route<S>>
where
    Auth: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    vec![
        Route::new(Method::Get, "/api/v1/admin/users", "adminListUsers", Access::Perm(USERS_VIEW), get(users::list::<S>))
            .doc("admin-users", "Accounts: search by id, name, e-mail or phone; filter by status; paged")
            .query::<UserListQuery>()
            .returns::<AdminUserPage>(200, model::user_page_example)
            .errors(LIST_ERRORS),
        Route::new(Method::Get, "/api/v1/admin/users/{id}", "adminGetUser", Access::Perm(USERS_VIEW), get(users::detail::<S>))
            .doc("admin-users", "One account: identities, roles, status, last activity")
            .returns::<AdminUser>(200, model::user_example)
            .errors(NOT_FOUND),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/block", "adminBlockUser", Access::Perm(USERS_MANAGE), post(users::block::<S>))
            .doc("admin-users", "Block an account and end all its sessions; optional JSON body with a reason (staff accounts also need staff.manage)")
            .optional_body::<BlockBody>()
            .no_content()
            .errors(BLOCK_ERRORS)
            // Its sessions and API tokens do not come back with an unblock.
            .dangerous(true),
        Route::new(Method::Post, "/api/v1/admin/customers/bulk", "adminBulkCustomers", Access::Perm(USERS_MANAGE), post(bulk::bulk::<S>))
            .doc("admin-users", "Block or unblock 1 to 100 customers (distinct ids; a repeat is 422); `reason` only with block. Each account runs in its own transaction through the single routes' code (same checks, sessions ended on block, audit rows); the answer lists every id as ok, unchanged, not_found or invalid with a `code`. Staff accounts and the caller's own account are never changed")
            .body::<CustomerBulkRequest>()
            .returns::<CustomerBulkResult>(200, model::customer_bulk_example)
            .errors(BULK_ERRORS)
            .no_mcp()
            .dangerous(true),
        Route::new(Method::Get, "/api/v1/admin/users/{id}/sessions", "adminListUserSessions", Access::Perm(USERS_VIEW), get(users::sessions::<S>))
            .doc("admin-users", "Live sessions of an account, newest first, without any token (staff accounts also need staff.manage)")
            .returns::<AdminSessionList>(200, model::sessions_example)
            .errors(SESSIONS_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/unblock", "adminUnblockUser", Access::Perm(USERS_MANAGE), post(users::unblock::<S>))
            .doc("admin-users", "Unblock an account (staff accounts also need staff.manage)")
            .describe("Needs users.manage; a staff account also needs staff.manage and every permission it holds (403 escalation_denied), and its sign-in limits are lifted too. Your own account is 403 self_action_denied and a deleted account 409 invalid_state. An account already active answers 204 unchanged; a change is audited as user.unblock.")
            .no_content()
            .errors(ACTION_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/sessions/revoke", "adminRevokeUserSessions", Access::Perm(USERS_MANAGE), post(users::revoke_sessions::<S>))
            .doc("admin-users", "Sign the account out everywhere")
            .describe("Needs users.manage; a staff account also needs staff.manage and every permission it holds (403 escalation_denied). Your own account is 403 self_action_denied (use revokeMyOtherSessions). Ends every session, API token, pending staff sign-in and Telegram sign-in already claimed by the account and answers how many sessions there were. Audited as user.sessions_revoke.")
            .returns::<Revoked>(200, model::revoked_example)
            .errors(ACTION_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/sessions/revoke-all", "adminRevokeAllUserSessions", Access::Perm(USERS_MANAGE), post(users::revoke_sessions::<S>))
            .doc("admin-users", "Sign the account out everywhere, API tokens included (same as sessions/revoke); audited as user.sessions_revoke")
            .returns::<Revoked>(200, model::revoked_example)
            .errors(ACTION_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/contact", "adminChangeUserContact", Access::Perm(contact::CONTACT_MANAGE), post(contact::change::<S>))
            .doc("admin-users", "Replace a customer's phone or e-mail with a new verified one (also at KYC level 2): mandatory reason, 5 per hour per staff member, ends the customer's sessions, notifies the old contact; linked Google and Telegram accounts stay and can still sign in; audited with masked values")
            .body::<ContactChangeBody>()
            .returns::<ContactChanged>(200, model::contact_changed_example)
            .errors(CONTACT_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/admin/deletion-requests", "adminListDeletionRequests", Access::Perm(deletion::DELETE_MANAGE), get(deletion::list::<S>))
            .doc("admin-users", "Account deletion requests, oldest first; `status` defaults to pending")
            .query::<DeletionQuery>()
            .returns::<AdminDeletionPage>(200, deletion::page_example)
            .errors(DELETION_LIST_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/deletion-requests/{id}/approve", "adminApproveDeletionRequest", Access::Perm(deletion::DELETE_MANAGE), post(deletion::approve::<S>))
            .doc("admin-users", "Approve a deletion request: erases the customer's personal data in every module in one transaction and turns the account into a tombstone (orders, invoices and ledger rows stay). Needs a reason; refused with the same codes as the request while a blocker exists. Cannot be undone")
            .body::<DeletionDecision>()
            .returns::<AdminDeletionRequest>(200, deletion::request_example)
            .errors(DELETION_APPROVE_ERRORS)
            .dangerous(true)
            // Irreversible erasure of a person's data: a human operator only, never an MCP agent.
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/deletion-requests/{id}/reject", "adminRejectDeletionRequest", Access::Perm(deletion::DELETE_MANAGE), post(deletion::reject::<S>))
            .doc("admin-users", "Reject a deletion request with a reason (shown to the customer); the account stays as it is")
            .body::<DeletionDecision>()
            .returns::<AdminDeletionRequest>(200, deletion::request_example)
            .errors(DELETION_REJECT_ERRORS),
        Route::new(Method::Get, "/api/v1/admin/staff", "adminListStaff", Access::Perm(STAFF_MANAGE), get(staff::list::<S>))
            .doc("admin-staff", "Staff accounts with roles, status and last sign-in")
            .query::<StaffListQuery>()
            .describe("Needs staff.manage. Sorted by e-mail and paged (a page past the end is 404 not_found); each row has the roles, the status, whether sign-in is refused for now and the last staff sign-in.")
            .returns::<AdminStaffPage>(200, model::staff_page_example)
            .errors(LIST_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/staff", "adminCreateStaff", Access::Perm(STAFF_MANAGE), post(staff::create::<S>))
            .doc("admin-staff", "Create a staff account with an initial password; answers once with the authenticator enrolment URI")
            .body::<StaffCreate>()
            .returns::<StaffEnrolment>(201, model::enrolment_example)
            .errors(STAFF_CREATE_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/staff/{id}/disable", "adminDisableStaff", Access::Perm(STAFF_MANAGE), post(staff::disable::<S>))
            .doc("admin-staff", "Disable a staff account and end its sessions")
            .describe("Needs staff.manage, and the caller must hold every permission of the target (403 escalation_denied); yourself is 403 self_action_denied and a non-staff id is 404 not_found. Blocks the account and ends all its sessions; the last active holder of the all-permissions role is 409 last_all_permissions_holder and a deleted account 409 invalid_state. An account already disabled answers 204 unchanged; a change is audited as staff.disable.")
            .no_content()
            .errors(ACTION_ERRORS)
            .dangerous(true),
        Route::new(Method::Post, "/api/v1/admin/staff/{id}/enable", "adminEnableStaff", Access::Perm(STAFF_MANAGE), post(staff::enable::<S>))
            .doc("admin-staff", "Enable a staff account again and clear its sign-in lock")
            .describe("Needs staff.manage, and the caller must hold every permission of the target (403 escalation_denied); yourself is 403 self_action_denied and a non-staff id is 404 not_found. Sets the account active and lifts its sign-in limits (`locked`), also for an account that is active already; a deleted account is 409 invalid_state. Enabling is audited as staff.enable, lifting the limits of an active account as staff.unlock.")
            .no_content()
            .errors(ACTION_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/staff/{id}/totp/reset", "adminResetStaffTotp", Access::Perm(STAFF_MANAGE), post(staff::reset_totp::<S>))
            .doc("admin-staff", "Replace the authenticator secret, end the sessions; answers once with the new enrolment URI")
            .returns::<StaffEnrolment>(200, model::enrolment_example)
            .errors(ACTION_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/admin/users/{id}/api-tokens", "adminListUserApiTokens", Access::Perm(STAFF_MANAGE), get(tokens::list::<S>))
            .doc("admin-staff", "API tokens of a staff account: prefix, scopes, last use, never the secret")
            .returns::<crate::ApiTokenList>(200, crate::api_tokens::list_example)
            .errors(SESSIONS_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/api-tokens/{token_id}/revoke", "adminRevokeUserApiToken", Access::Perm(STAFF_MANAGE), post(tokens::revoke::<S>))
            .doc("admin-staff", "Revoke one API token of a staff account (idempotent; audited)")
            .no_content()
            .errors(ACTION_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/admin/roles", "adminListRoles", Access::AnyOf(ROLES_OR_STAFF), get(roles::list::<S>))
            .doc("admin-roles", "Roles with permissions and member counts (roles.manage or staff.manage)")
            .describe("Needs roles.manage or staff.manage (403 permission_denied otherwise). Built-in roles come first, then the rest by name. Read-only.")
            .returns::<RolePage>(200, model::role_page_example)
            .errors(ANY_OF_ERRORS),
        Route::new(Method::Get, "/api/v1/admin/roles/{id}", "adminGetRole", Access::AnyOf(ROLES_OR_STAFF), get(roles::detail::<S>))
            .doc("admin-roles", "One role (roles.manage or staff.manage)")
            .describe("Needs roles.manage or staff.manage (403 permission_denied otherwise); an unknown id is 404 not_found. Read-only.")
            .returns::<RoleView>(200, model::role_example)
            .errors(ANY_OF_NOT_FOUND),
        Route::new(Method::Get, "/api/v1/admin/permissions", "adminListPermissions", Access::AnyOf(ROLES_OR_STAFF), get(roles::permissions::<S>))
            .doc("admin-roles", "Every declared permission with its module (roles.manage or staff.manage)")
            .describe("Needs roles.manage or staff.manage (403 permission_denied otherwise). Read-only: the permissions the installed modules declare, for building role editors.")
            .returns::<PermissionPage>(200, model::permission_page_example)
            .errors(ANY_OF_ERRORS),
        Route::new(Method::Post, "/api/v1/admin/roles", "adminCreateRole", Access::Perm(ROLES_MANAGE), post(roles::create::<S>))
            .doc("admin-roles", "Create a custom staff role; its permissions must be a subset of the caller's")
            .body::<RoleCreate>()
            .returns::<RoleView>(201, model::role_example)
            .errors(ROLE_ERRORS)
            .no_mcp(),
        Route::new(Method::Patch, "/api/v1/admin/roles/{id}", "adminUpdateRole", Access::Perm(ROLES_MANAGE), patch(roles::update::<S>))
            .doc("admin-roles", "Rename, describe or change the permissions of a role (built-in roles: only by holders of every permission)")
            .body::<RolePatch>()
            .returns::<RoleView>(200, model::role_example)
            .errors(ROLE_ERRORS)
            .no_mcp(),
        Route::new(Method::Delete, "/api/v1/admin/roles/{id}", "adminDeleteRole", Access::Perm(ROLES_MANAGE), delete(roles::remove::<S>))
            .doc("admin-roles", "Delete a custom role that has no members")
            .describe("Needs roles.manage. Built-in roles, the all-permissions role and non-staff roles are 409 role_immutable; a role that still has members is 409 role_in_use, so revoke it from them first. Audited as role.delete with the role's name and permissions.")
            .no_content()
            .errors(ROLE_ERRORS)
            .no_mcp(),
        Route::new(Method::Post, "/api/v1/admin/users/{id}/roles", "adminGrantRole", Access::Perm(ROLES_MANAGE), post(roles::grant::<S>))
            .doc("admin-roles", "Give a staff account a staff role (idempotent)")
            .body::<RoleGrant>()
            .describe("Needs roles.manage. The target must be a staff account (409 not_staff_user) other than the caller (403 self_action_denied), and the caller must hold every permission of both the target and the role (403 escalation_denied). An unknown role name is 422 with role_unknown on `role` and a non-staff role is 409 role_immutable. A role already held changes nothing; a new grant is audited as user.role_grant.")
            .no_content()
            .errors(GRANT_ERRORS)
            .no_mcp(),
        Route::new(Method::Delete, "/api/v1/admin/users/{id}/roles/{role}", "adminRevokeRole", Access::Perm(ROLES_MANAGE), delete(roles::revoke::<S>))
            .doc("admin-roles", "Take a staff role away from a staff account (idempotent)")
            .describe("Needs roles.manage. Your own account is 403 self_action_denied, and the caller must hold every permission of both the target and the role (403 escalation_denied). An unknown role name is 404 not_found and a non-staff role 409 role_immutable. Taking the all-permissions role from its last active holder is 409 last_all_permissions_holder. A role the account does not hold changes nothing, for a customer account too; a revoke is audited as user.role_revoke.")
            .no_content()
            .errors(REVOKE_ERRORS)
            .no_mcp(),
        Route::new(Method::Get, "/api/v1/admin/audit/auth", "adminListAuthAudit", Access::AnyOf(ROLES_OR_STAFF), get(audit::list::<S>))
            .doc("admin-audit", "Changes made through the admin API, newest first (roles.manage or staff.manage)")
            .query::<AdminAuditQuery>()
            .describe("Needs roles.manage or staff.manage (403 permission_denied otherwise). Filters by `action`, `actor_id` and `target_id`; paged, and a page past the end is 404 not_found. Rows come from role, staff and account actions such as role.delete, user.block, staff.disable and user.sessions_revoke.")
            .returns::<AdminAuditPage>(200, model::audit_page_example)
            .errors(AUDIT_ERRORS),
    ]
}
