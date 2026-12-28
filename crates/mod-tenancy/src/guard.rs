//! From a signed-in person to the grant of a tenant transaction.

use kit_db::Uuid;
use kit_db::sqlx::PgConnection;
use kit_tenant::{GrantIssuer, ScopeGrant};
use ports::tenancy::{ScopeId, WorkspaceStatus};

use crate::workspace::Membership;
use crate::{Tenancy, TenancyError};

/// The only place of an application that issues grants for people. Make one at the start and keep it in the
/// middleware.
#[derive(Debug)]
pub struct ScopeGuard {
    tenancy: Tenancy,
    issuer: GrantIssuer,
}

/// Somebody who was let into a workspace.
#[derive(Debug)]
#[non_exhaustive]
pub struct Entered {
    /// Where, and what they may do there.
    pub membership: Membership,
    /// The session stores another workspace, in which the person is no longer a member, or none. The application stores
    /// this one, and tells the client.
    pub moved: bool,
    /// Opens tenant transactions of that workspace.
    pub grant: ScopeGrant,
}

impl Entered {
    /// Passes only somebody who holds the permission.
    ///
    /// # Errors
    ///
    /// [`TenancyError::Forbidden`].
    pub fn require(&self, permission: &str) -> Result<(), TenancyError> {
        if self.membership.permissions.contains(&permission) {
            Ok(())
        } else {
            Err(TenancyError::Forbidden)
        }
    }
}

impl ScopeGuard {
    /// A guard over these workspaces.
    #[must_use]
    pub const fn new(tenancy: Tenancy) -> Self {
        Self {
            tenancy,
            issuer: GrantIssuer::new_for_guard(),
        }
    }

    /// The service behind the guard.
    #[must_use]
    pub const fn tenancy(&self) -> &Tenancy {
        &self.tenancy
    }

    /// Lets a signed-in person into the workspace their session works in ([`Tenancy::active`]). `current` is what the
    /// session stores. `shown` is the workspace the client believes it is in, if it says so: a second window that
    /// still shows another one is refused and changes nothing there. The caller has checked the session and that the
    /// account is active.
    ///
    /// Somebody who was taken out of `current` is let into another workspace of theirs, and [`Entered::moved`] says so.
    /// A request that writes must therefore bring `shown`, or be refused when `moved` is set: it was meant for the
    /// workspace before.
    ///
    /// # Errors
    ///
    /// [`TenancyError::NoWorkspace`], then [`TenancyError::ScopeChanged`], then [`TenancyError::WorkspaceSuspended`],
    /// or a failure.
    pub async fn enter(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        current: Option<ScopeId>,
        shown: Option<ScopeId>,
    ) -> Result<Entered, TenancyError> {
        let membership = self
            .tenancy
            .active(conn, user, current)
            .await?
            .ok_or(TenancyError::NoWorkspace)?;
        if shown.is_some_and(|shown| shown != membership.workspace) {
            return Err(TenancyError::ScopeChanged);
        }
        if membership.status == WorkspaceStatus::Suspended {
            return Err(TenancyError::WorkspaceSuspended);
        }
        let grant = ScopeGrant::issue(&self.issuer, membership.workspace);
        Ok(Entered {
            moved: current != Some(membership.workspace),
            membership,
            grant,
        })
    }
}
