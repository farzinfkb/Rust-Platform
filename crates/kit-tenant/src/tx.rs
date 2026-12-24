//! The tenant handle and its transaction.

use kit_db::Db;
use kit_db::sqlx::{self, PgConnection, Postgres, Transaction};

use crate::error::sqlstate;
use crate::role::{DEFAULT_ROLE, RoleName};
use crate::{ScopeGrant, ScopeId, TenantError, install};

/// Opens tenant transactions. It gives no access to the pool it wraps, so code that holds only
/// this handle cannot run a statement outside a tenant transaction.
#[derive(Debug, Clone)]
pub struct Tenant {
    pub(crate) db: Db,
    pub(crate) role: RoleName,
}

impl Tenant {
    /// [`Tenant::install_with_role`] with [`DEFAULT_ROLE`].
    ///
    /// # Errors
    ///
    /// As [`Tenant::install_with_role`].
    pub async fn install(db: &Db) -> Result<Self, TenantError> {
        Self::install_with_role(db, DEFAULT_ROLE).await
    }

    /// Creates the role `role` (`NOLOGIN`) if it is missing, lets the connecting user switch to
    /// it, and creates the `kit` helper functions. Safe to repeat and to run concurrently.
    ///
    /// Use a role of your own when several applications share a cluster. Run it before
    /// [`kit_db::migrate`], as the user that runs the migrations and serves tenant requests.
    ///
    /// # Errors
    ///
    /// - [`TenantError::InvalidRole`] for a name outside `^[a-z_][a-z0-9_]{0,62}$` or a
    ///   reserved one;
    /// - [`TenantError::UnsafeRole`] if the existing role could pass RLS or log in;
    /// - [`TenantError::RoleNotGrantable`] if the connecting user may not grant it to itself;
    /// - [`TenantError::RoleMismatch`] if the database was installed for another role;
    /// - [`TenantError::Sqlx`] for any other database error, such as a missing `CREATEROLE`.
    pub async fn install_with_role(db: &Db, role: &str) -> Result<Self, TenantError> {
        let tenant = Self::with_role(db, role)?;
        install::run(db, &tenant.role).await?;
        Ok(tenant)
    }

    /// A handle for [`DEFAULT_ROLE`] on an already installed database. Runs no SQL.
    #[must_use]
    pub fn new(db: &Db) -> Self {
        Self {
            db: db.clone(),
            role: RoleName::default(),
        }
    }

    /// A handle for `role` on an already installed database. Runs no SQL.
    ///
    /// # Errors
    ///
    /// [`TenantError::InvalidRole`] for a name [`Tenant::install_with_role`] would refuse.
    pub fn with_role(db: &Db, role: &str) -> Result<Self, TenantError> {
        Ok(Self {
            db: db.clone(),
            role: RoleName::new(role)?,
        })
    }

    /// The tenant role's name.
    #[must_use]
    pub fn role(&self) -> &str {
        self.role.as_str()
    }

    /// Opens a transaction pinned to the granted scope, running as the tenant role.
    ///
    /// The first statement sets `app.scope_id` and the role, both local to the transaction, so
    /// neither stays on the pooled connection afterwards. What the statements themselves leave there
    /// does: see [temporary tables](crate#threat-model).
    ///
    /// # Errors
    ///
    /// [`TenantError::NotInstalled`] if the role is missing or may not be assumed,
    /// [`TenantError::Sqlx`] otherwise.
    pub async fn begin(&self, grant: &ScopeGrant) -> Result<TenantTx, TenantError> {
        let scope = grant.scope();
        let mut tx = self.db.pool().begin().await?;
        sqlx::query(
            "SELECT pg_catalog.set_config('app.scope_id', $1, true),
                    pg_catalog.set_config('role', $2, true)",
        )
        .bind(scope.to_string())
        .bind(self.role())
        .execute(&mut *tx)
        .await
        .map_err(|e| self.begin_error(e))?;
        tracing::debug!(target: "kit::tenant::audit", %scope, role = self.role(), "tenant transaction opened");
        Ok(TenantTx { tx, scope })
    }

    /// `invalid_parameter_value` (no such role) and `insufficient_privilege` mean "not installed".
    fn begin_error(&self, error: sqlx::Error) -> TenantError {
        let not_installed = matches!(sqlstate(&error).as_deref(), Some("22023" | "42501"));
        if not_installed {
            TenantError::NotInstalled {
                role: self.role().to_owned(),
                source: Some(error),
            }
        } else {
            TenantError::Sqlx(error)
        }
    }
}

/// A transaction pinned to one scope. Dropping it without [`TenantTx::commit`] rolls it back.
///
/// Statements run under RLS as the tenant role, unless the SQL itself leaves the role or
/// changes the scope; see the [crate documentation](crate#threat-model).
#[derive(Debug)]
pub struct TenantTx {
    tx: Transaction<'static, Postgres>,
    scope: ScopeId,
}

impl TenantTx {
    /// The scope this transaction is pinned to.
    #[must_use]
    pub const fn scope(&self) -> ScopeId {
        self.scope
    }

    /// The connection, for `sqlx` queries.
    #[must_use]
    pub fn conn(&mut self) -> &mut PgConnection {
        &mut self.tx
    }

    /// Takes `pg_advisory_xact_lock(hashtext(key))`, held until the transaction ends.
    ///
    /// The key space is shared by all scopes: build keys from ids that are unique across them.
    ///
    /// # Errors
    ///
    /// [`TenantError::Sqlx`] if the statement fails, for example on a lock timeout.
    pub async fn lock(&mut self, key: &str) -> Result<(), TenantError> {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(key)
            .execute(self.conn())
            .await?;
        Ok(())
    }

    /// Commits.
    ///
    /// After a statement that failed, Postgres rolls back instead and does not call that an error, so
    /// this returns `Ok` as well. Return the error of a statement; do not go on to commit.
    ///
    /// # Errors
    ///
    /// [`TenantError::Sqlx`] if the commit fails.
    pub async fn commit(self) -> Result<(), TenantError> {
        Ok(self.tx.commit().await?)
    }

    /// Rolls back.
    ///
    /// # Errors
    ///
    /// [`TenantError::Sqlx`] if the rollback cannot be sent.
    pub async fn rollback(self) -> Result<(), TenantError> {
        Ok(self.tx.rollback().await?)
    }
}
