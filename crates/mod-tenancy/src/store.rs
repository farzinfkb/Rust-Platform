//! The service itself and what its parts share: locks, reading a member, events.

use std::sync::Arc;

use kit_db::sqlx::{self, PgConnection};
use kit_db::{Redacted, Uuid};
use ports::PortError;
use ports::tenancy::{MembershipHooks, NoHooks, ScopeId, WorkspaceStatus};
use ports::users::UserDirectoryPort;
use serde_json::Value;

use crate::TenancyError;
use crate::core::{Access, CatalogError, PermissionCatalog};

/// Kinds of the jobs that [`Tenancy::with_events`] enqueues. Payloads hold ids only.
pub mod events {
    /// `{workspace}`
    pub const WORKSPACE_CREATED: &str = "tenancy.workspace_created";
    /// `{workspace, status}`
    pub const WORKSPACE_STATUS_CHANGED: &str = "tenancy.workspace_status_changed";
    /// `{workspace}`
    pub const WORKSPACE_DELETED: &str = "tenancy.workspace_deleted";
    /// `{workspace, user}`
    pub const MEMBER_ADDED: &str = "tenancy.member_added";
    /// `{workspace, user}`: another role or list.
    pub const MEMBER_CHANGED: &str = "tenancy.member_changed";
    /// `{workspace, user}`: removed, or left. A deleted account sends none.
    pub const MEMBER_REMOVED: &str = "tenancy.member_removed";
    /// `{workspace, previous, heir}`: stands for the changes of both people.
    pub const OWNERSHIP_TRANSFERRED: &str = "tenancy.ownership_transferred";
    /// `{workspace, invitation}`: a new one. Sending it again and revoking it send none.
    pub const INVITATION_CREATED: &str = "tenancy.invitation_created";
    /// Every kind, for an application that gives all of them to one handler.
    pub const ALL: &[&str] = &[
        WORKSPACE_CREATED,
        WORKSPACE_STATUS_CHANGED,
        WORKSPACE_DELETED,
        MEMBER_ADDED,
        MEMBER_CHANGED,
        MEMBER_REMOVED,
        OWNERSHIP_TRANSFERRED,
        INVITATION_CREATED,
    ];
}

/// The limits of an application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspacePolicy {
    /// Workspaces on the whole server; `None`: no limit.
    pub max_total: Option<u32>,
    /// Workspaces made by one person, those they handed over included; `None`: no limit.
    pub max_per_creator: Option<u32>,
    /// Only somebody who owns an active workspace makes another one. Suspension would else be a
    /// way to start afresh.
    pub creator_must_own_active: bool,
    /// Open invitations of one workspace, at most 1000.
    pub max_open_invitations: u32,
    /// Days an invitation works, 1 to 90.
    pub invitation_days: u8,
}

/// 20 workspaces per person, who must own an active one, no limit for the server, 100 open
/// invitations per workspace, 7 days.
impl Default for WorkspacePolicy {
    fn default() -> Self {
        Self {
            max_total: None,
            max_per_creator: Some(20),
            creator_must_own_active: true,
            max_open_invitations: 100,
            invitation_days: 7,
        }
    }
}

/// Workspaces, members and invitations; cheap to clone.
#[derive(Clone)]
pub struct Tenancy {
    pub(crate) catalog: PermissionCatalog,
    pub(crate) policy: WorkspacePolicy,
    pub(crate) users: Arc<dyn UserDirectoryPort>,
    pub(crate) hooks: Arc<dyn MembershipHooks>,
    events: bool,
}

impl std::fmt::Debug for Tenancy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tenancy")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

/// A row of `members`: role and stored list.
pub(crate) type Held = (String, Vec<String>);

impl Tenancy {
    /// The service. `users` knows the accounts; its `lock_status` must take a lock, and invitations need its
    /// verified addresses and `find_by_email`. A limit of `policy` outside its range counts as the nearest allowed one.
    ///
    /// # Errors
    ///
    /// The catalog has a mistake.
    pub fn new(
        catalog: PermissionCatalog,
        policy: WorkspacePolicy,
        users: Arc<dyn UserDirectoryPort>,
    ) -> Result<Self, CatalogError> {
        catalog.check()?;
        Ok(Self {
            catalog,
            policy: WorkspacePolicy {
                max_open_invitations: policy.max_open_invitations.min(1_000),
                invitation_days: policy.invitation_days.clamp(1, 90),
                ..policy
            },
            users,
            hooks: Arc::new(NoHooks),
            events: false,
        })
    }

    /// Calls `hooks` in the transactions that take somebody out of a workspace or change its owner.
    #[must_use]
    pub fn with_hooks(mut self, hooks: Arc<dyn MembershipHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Enqueues a job of [`events`] with each change that has a kind there, in the same transaction. The application registers a handler for
    /// every kind: a job without one waits for ever.
    #[must_use]
    pub fn with_events(mut self) -> Self {
        self.events = true;
        self
    }

    /// The permissions and roles this was made with.
    #[must_use]
    pub fn catalog(&self) -> &PermissionCatalog {
        &self.catalog
    }

    pub(crate) async fn emit(
        &self,
        conn: &mut PgConnection,
        kind: &'static str,
        payload: Value,
    ) -> Result<(), TenancyError> {
        if self.events {
            kit_jobs::enqueue(conn, kit_jobs::Job::new(kind, payload)).await?;
        }
        Ok(())
    }

    pub(crate) fn access(&self, held: &Held) -> Access {
        self.catalog.access(&held.0, &held.1)
    }

    /// Takes the workspace's lock and reads what somebody who manages members holds then, and the status. Everybody else
    /// gets the same answer whether or not there is such a workspace.
    pub(crate) async fn lock_as_manager(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        actor: Uuid,
    ) -> Result<(Access, WorkspaceStatus), TenancyError> {
        let status = lock_or_forbid(conn, workspace).await?;
        let access = held(conn, workspace, actor)
            .await?
            .map(|found| self.access(&found))
            .filter(|access| self.catalog.manages(access))
            .ok_or(TenancyError::Forbidden)?;
        Ok((access, status))
    }

    /// Locks the account until the transaction ends: it is not deleted meanwhile. `false` unless it is active.
    pub(crate) async fn lock_account(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<bool, PortError> {
        let status = self.users.lock_status(conn, user).await?;
        Ok(status.as_deref() == Some("active"))
    }

    /// Whether an account is active, without a lock.
    pub(crate) async fn is_active(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<bool, PortError> {
        let found = self.users.summaries(conn, &[user]).await?;
        Ok(found
            .iter()
            .any(|summary| summary.id == user && summary.status == "active"))
    }

    /// The confirmed address of an account.
    pub(crate) async fn address(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Option<String>, PortError> {
        let found = self.users.summaries(conn, &[user]).await?;
        Ok(found
            .into_iter()
            .find(|summary| summary.id == user)
            .and_then(|summary| summary.verified_email))
    }
}

/// Role and list of a member.
pub(crate) async fn held(
    conn: &mut PgConnection,
    workspace: ScopeId,
    user: Uuid,
) -> Result<Option<Held>, sqlx::Error> {
    sqlx::query_as(
        "SELECT role, permissions FROM tenancy.members WHERE workspace_id = $1 AND user_id = $2",
    )
    .bind(workspace.as_uuid())
    .bind(user)
    .fetch_optional(conn)
    .await
}

/// Takes the lock under which a team changes, until the transaction ends, and reads the status. Statements after it
/// see what the holder before committed.
pub(crate) async fn lock_workspace(
    conn: &mut PgConnection,
    workspace: ScopeId,
) -> Result<WorkspaceStatus, TenancyError> {
    // NO KEY: a row that only refers to the workspace need not wait.
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM tenancy.workspaces WHERE id = $1 FOR NO KEY UPDATE")
            .bind(workspace.as_uuid())
            .fetch_optional(conn)
            .await?;
    let status = status.ok_or(TenancyError::WorkspaceNotFound)?;
    Ok(parse_status(&status)?)
}

/// [`lock_workspace`] for changes that a suspended workspace refuses.
pub(crate) async fn lock_active(
    conn: &mut PgConnection,
    workspace: ScopeId,
) -> Result<(), TenancyError> {
    refuse_suspended(lock_workspace(conn, workspace).await?)
}

/// [`lock_workspace`] for somebody whose rights are not known yet: that there is no such workspace is not told.
pub(crate) async fn lock_or_forbid(
    conn: &mut PgConnection,
    workspace: ScopeId,
) -> Result<WorkspaceStatus, TenancyError> {
    lock_workspace(conn, workspace)
        .await
        .map_err(|error| match error {
            TenancyError::WorkspaceNotFound => TenancyError::Forbidden,
            other => other,
        })
}

pub(crate) const fn refuse_suspended(status: WorkspaceStatus) -> Result<(), TenancyError> {
    match status {
        WorkspaceStatus::Active => Ok(()),
        WorkspaceStatus::Suspended => Err(TenancyError::WorkspaceSuspended),
    }
}

pub(crate) fn parse_status(stored: &str) -> Result<WorkspaceStatus, sqlx::Error> {
    [WorkspaceStatus::Active, WorkspaceStatus::Suspended]
        .into_iter()
        .find(|status| status.as_str() == stored)
        .ok_or_else(|| sqlx::Error::Decode("unknown status of a workspace".into()))
}

/// For the ports, whose errors are text.
pub(crate) fn port_error(error: TenancyError) -> PortError {
    match error {
        TenancyError::Port(error) => error,
        TenancyError::Db(error) => PortError(Redacted(&error).to_string()),
        other => PortError(other.to_string()),
    }
}

/// Ids as the database takes them.
pub(crate) fn uuids(workspaces: &[ScopeId]) -> Vec<Uuid> {
    workspaces.iter().map(ScopeId::as_uuid).collect()
}
