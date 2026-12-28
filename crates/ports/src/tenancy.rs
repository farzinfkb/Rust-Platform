//! Workspaces: what other modules may ask about them, and what the app does when somebody leaves one
//! (implemented by the tenancy module and by the app).

use async_trait::async_trait;

pub use kit_tenant::ScopeId;

use crate::{PgConnection, PortError, Uuid};

/// Whether a workspace is in use.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceStatus {
    /// Works normally.
    Active,
    /// Closed by the operator: nobody enters it, and its rows stay.
    Suspended,
}

impl WorkspaceStatus {
    /// The stored name, `active` or `suspended`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended => "suspended",
        }
    }
}

/// Read-only facts about workspaces.
#[async_trait]
pub trait WorkspaceReadPort: Send + Sync {
    /// The status of a workspace, or `None` when there is none by that id.
    async fn status(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
    ) -> Result<Option<WorkspaceStatus>, PortError>;

    /// The role of `user` in a workspace, active or not; `None` when they are no member.
    async fn role_of(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        user: Uuid,
    ) -> Result<Option<String>, PortError>;
}

/// What the app does in the transaction that changes a team. Every method has a default that does
/// nothing. An error ends the change.
#[async_trait]
pub trait MembershipHooks: Send + Sync {
    /// `user` loses their place in `workspaces`, each at most once per call: they left, were removed, handed
    /// the workspace over or their account is deleted. The app takes back what was assigned to them there and returns the ids
    /// it wants to announce after the commit. The deletion of an account has nobody to give them to: a hook that must
    /// announce those too enqueues a job on `conn` instead.
    async fn on_member_leaving(
        &self,
        _conn: &mut PgConnection,
        _user: Uuid,
        _workspaces: &[ScopeId],
    ) -> Result<Vec<Uuid>, PortError> {
        Ok(Vec::new())
    }

    /// `heir` owns the workspace from now on, and `previous` no longer does.
    async fn on_ownership_changed(
        &self,
        _conn: &mut PgConnection,
        _workspace: ScopeId,
        _previous: Option<Uuid>,
        _heir: Uuid,
    ) -> Result<(), PortError> {
        Ok(())
    }
}

/// Hooks that do nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHooks;

impl MembershipHooks for NoHooks {}
