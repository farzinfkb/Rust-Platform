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
//! - Staff accounts whose permissions the caller lacks cannot be edited, disabled, re-enrolled or have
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
mod routes;
mod staff;
mod staff_edit;
mod tokens;
mod users;

use std::collections::BTreeSet;

use axum::{
    extract::FromRequestParts,
    http::{StatusCode, request::Parts},
};
use kit_api::Principal;
use kit_db::Uuid;
use kit_http::ApiError;
use serde_json::Value;

use crate::Auth;
use crate::session::db_err;
pub use contact::{CONTACT_CHANGED_BY_STAFF, ContactNotices};
pub(crate) use deletion::{
    AdminDeletionPage, AdminDeletionRequest, DeletionDecision, DeletionQuery,
};
pub(crate) use model::*;
pub(crate) use routes::routes;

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
    (
        STAFF_MANAGE,
        "Create, edit, disable and re-enrol staff accounts",
    ),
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

/// Ends every live session, API token, pending staff sign-in, password reset and Telegram sign-in of `user`;
/// returns how many sessions (every caller: block, disable, TOTP reset and "sign out everywhere" ends the
/// tokens too).
pub(crate) async fn end_sessions(
    auth: &Auth,
    conn: &mut Conn,
    user: Uuid,
) -> Result<u64, ApiError> {
    let n = crate::session::end(auth, conn, user, None).await?;
    crate::api_tokens::revoke_all(conn, user).await?;
    crate::staff_password::end_open(conn, user).await?;
    for sql in [
        "DELETE FROM auth.staff_challenges WHERE user_id = $1",
        "DELETE FROM auth.webauthn_challenges WHERE user_id = $1",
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
