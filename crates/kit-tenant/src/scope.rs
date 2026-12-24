//! Scope ids and the grant that proves a caller was let into one.

use std::fmt;

use kit_db::Uuid;
use serde::{Deserialize, Serialize};

/// Opaque tenant id, the value of the scope column.
///
/// Naming a scope gives no access to it; only a [`ScopeGrant`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ScopeId(Uuid);

impl ScopeId {
    /// Wraps a uuid.
    #[must_use]
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    /// The uuid.
    #[must_use]
    pub const fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl fmt::Display for ScopeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The right to issue [`ScopeGrant`]s.
///
/// The module that authenticates and authorises members (the guard) creates one at startup and
/// keeps it private. Rust cannot stop another crate of the same workspace from calling the
/// constructor, so [`crate::boundary::Check::GrantIssue`] must refuse it outside the guard.
#[derive(Debug)]
pub struct GrantIssuer(());

impl GrantIssuer {
    /// Creates the issuer. To be called by the guard only.
    #[must_use]
    pub const fn new_for_guard() -> Self {
        Self(())
    }
}

/// Proof that the caller was let into a scope, needed to open a tenant transaction.
///
/// A grant is borrowed by each transaction, so one request can open several. It cannot be
/// copied:
///
/// ```compile_fail
/// use kit_tenant::{GrantIssuer, ScopeGrant, ScopeId};
/// let issuer = GrantIssuer::new_for_guard();
/// let grant = ScopeGrant::issue(&issuer, ScopeId::from_uuid(Default::default()));
/// let copy: ScopeGrant = Clone::clone(&grant);
/// ```
///
/// nor built without an issuer:
///
/// ```compile_fail
/// use kit_tenant::{ScopeGrant, ScopeId};
/// let grant = ScopeGrant { scope: ScopeId::from_uuid(Default::default()) };
/// ```
#[derive(Debug)]
pub struct ScopeGrant {
    scope: ScopeId,
}

impl ScopeGrant {
    /// Grants access to `scope`. Every grant is audited with a `tracing` event at `INFO` level,
    /// target `kit::tenant::audit`, field `scope`.
    #[must_use]
    pub fn issue(_issuer: &GrantIssuer, scope: ScopeId) -> Self {
        tracing::info!(target: "kit::tenant::audit", %scope, "scope grant issued");
        Self { scope }
    }

    /// The granted scope.
    #[must_use]
    pub const fn scope(&self) -> ScopeId {
        self.scope
    }
}
