//! The database handle for work across tenants.

use kit_db::{Db, sqlx};

use crate::TenantError;

/// A pool whose login passes RLS, for sweeps, retention and backfills across tenants.
///
/// Give it a login of its own, with `BYPASSRLS` and only the table privileges that work needs, and
/// a small pool. The type keeps it apart from the application's [`Db`], and
/// [`crate::boundary::Check::RootAccess`] refuses to see it named in module code.
#[derive(Debug, Clone)]
pub struct MaintenanceDb(Db);

impl MaintenanceDb {
    /// Checks that the login of `db` has `BYPASSRLS` or is a superuser. Call it at startup: without the attribute a
    /// sweep would find no rows and look successful.
    ///
    /// # Errors
    ///
    /// [`TenantError::MaintenanceBound`] if the attribute is missing, [`TenantError::Sqlx`] if the
    /// catalog cannot be read.
    pub async fn new(db: Db) -> Result<Self, TenantError> {
        let (login, bypasses): (String, bool) = sqlx::query_as(
            "SELECT rolname::text, rolbypassrls OR rolsuper FROM pg_catalog.pg_roles WHERE rolname = current_user",
        )
        .fetch_one(db.pool())
        .await?;
        if bypasses {
            Ok(Self(db))
        } else {
            Err(TenantError::MaintenanceBound(login))
        }
    }

    /// The pool. Its statements see every tenant's rows.
    #[must_use]
    pub const fn db(&self) -> &Db {
        &self.0
    }
}
