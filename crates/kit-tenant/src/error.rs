//! The crate's error type, separate from [`kit_db::Error`].

use kit_db::sqlx;

/// The SQLSTATE of a database error, if `error` is one.
pub(crate) fn sqlstate(error: &sqlx::Error) -> Option<String> {
    let code = error.as_database_error()?.code()?;
    Some(code.into_owned())
}

/// Errors from installing or using tenant transactions.
///
/// The text and the `Debug` output contain the database's own message, which can quote a value:
/// log it through [`kit_db::describe`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TenantError {
    /// The role name is not a plain lowercase identifier, or is reserved by Postgres.
    #[error("invalid tenant role name {0:?}")]
    InvalidRole(String),
    /// The role exists but has attributes or memberships that would let it pass RLS or log in.
    #[error("tenant role {role:?} is unsafe: {reason}")]
    UnsafeRole {
        /// The configured role.
        role: String,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// The connecting user is not allowed to switch to the role and cannot grant it to itself.
    #[error(
        "cannot grant tenant role {role:?} to the connecting user (an operator must grant it): {source}"
    )]
    RoleNotGrantable {
        /// The configured role.
        role: String,
        /// The refused `GRANT`.
        #[source]
        source: sqlx::Error,
    },
    /// This database was installed with another role; its policies name that role.
    #[error("database is installed for tenant role {installed:?}, not {requested:?}")]
    RoleMismatch {
        /// The role `kit.tenant_role()` returns.
        installed: String,
        /// The role this call asked for.
        requested: String,
    },
    /// The role does not exist or cannot be assumed: run the install first.
    #[error("tenant role {role:?} is not usable (run the tenant install first)")]
    NotInstalled {
        /// The configured role.
        role: String,
        /// The database's refusal, if there was one.
        #[source]
        source: Option<sqlx::Error>,
    },
    /// The login meant for work across tenants is subject to RLS, so it would see no rows.
    #[error("maintenance login {0:?} has no BYPASSRLS: it would see no rows of tenant tables")]
    MaintenanceBound(String),
    /// Any other database error.
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
}
