//! Handing a workspace over.

use kit_db::Uuid;
use kit_db::sqlx::{self, PgConnection};
use ports::tenancy::ScopeId;
use serde_json::json;

use crate::core::OWNER;
use crate::store::{events, held, lock_or_forbid, refuse_suspended};
use crate::{Tenancy, TenancyError};

/// What a hand-over did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Handover {
    /// The people whose access changed: the owner before, if there was one, and the new one. Their live
    /// connections go by what they could do before. Empty when nothing changed.
    pub changed: Vec<Uuid>,
    /// Ids that the hook wants to announce after the commit, when the owner before left.
    pub released: Vec<Uuid>,
}

impl Tenancy {
    /// Hands the workspace to a member with a confirmed address. The owner until now leaves, or stays with the role
    /// [`previous_owner`](crate::core::PermissionCatalog::previous_owner) if `keep_previous_owner`. Open invitations to
    /// own the workspace end.
    ///
    /// # Errors
    ///
    /// [`TenancyError::Forbidden`] unless `actor` is the owner, [`TenancyError::CannotChangeOwner`] when they are the
    /// same, [`TenancyError::MemberNotFound`], [`TenancyError::AccountInactive`], [`TenancyError::IdentityUnconfirmed`],
    /// [`TenancyError::WorkspaceSuspended`], or a failure.
    pub async fn transfer_ownership(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        actor: Uuid,
        heir: Uuid,
        keep_previous_owner: bool,
    ) -> Result<Handover, TenancyError> {
        // The account first, as its deletion does it. What is wrong with it is told only to the owner.
        let active = self.lock_account(conn, heir).await?;
        let status = lock_or_forbid(conn, workspace).await?;
        if !held(conn, workspace, actor)
            .await?
            .is_some_and(|(role, _)| role == OWNER)
        {
            return Err(TenancyError::Forbidden);
        }
        refuse_suspended(status)?;
        if actor == heir {
            return Err(TenancyError::CannotChangeOwner);
        }
        if held(conn, workspace, heir).await?.is_none() {
            return Err(TenancyError::MemberNotFound);
        }
        if !active {
            return Err(TenancyError::AccountInactive);
        }
        if self.address(conn, heir).await?.is_none() {
            return Err(TenancyError::IdentityUnconfirmed);
        }
        self.change_owner(conn, workspace, heir, keep_previous_owner)
            .await
    }

    /// Makes `heir` the owner. The caller holds the workspace's lock and has checked everything. The old owner goes first: the
    /// index that allows one owner is checked per statement.
    pub(crate) async fn change_owner(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        heir: Uuid,
        keep: bool,
    ) -> Result<Handover, TenancyError> {
        let previous: Option<Uuid> = sqlx::query_scalar(
            "SELECT user_id FROM tenancy.members WHERE workspace_id = $1 AND role = 'owner'",
        )
        .bind(workspace.as_uuid())
        .fetch_optional(&mut *conn)
        .await?;
        if previous == Some(heir) {
            return Ok(Handover::default());
        }
        let mut released = Vec::new();
        if let Some(previous) = previous {
            if keep {
                let role = self.catalog.previous_owner;
                sqlx::query(
                    "UPDATE tenancy.members SET role = $3
                      WHERE workspace_id = $1 AND user_id = $2",
                )
                .bind(workspace.as_uuid())
                .bind(previous)
                .bind(role)
                .execute(&mut *conn)
                .await?;
                let access = self.catalog.access(role, &[]);
                self.end_invitations(conn, workspace, previous, &access)
                    .await?;
            } else {
                released = self.take_out(conn, workspace, previous).await?;
            }
        }
        sqlx::query(
            "INSERT INTO tenancy.members (workspace_id, user_id, role, last_active_at, created_by)
             VALUES ($1, $2, 'owner', now(), $3)
             ON CONFLICT (workspace_id, user_id) DO UPDATE SET role = 'owner', permissions = '{}'",
        )
        .bind(workspace.as_uuid())
        .bind(heir)
        .bind(previous)
        .execute(&mut *conn)
        .await?;
        // The clock, not the start of the transaction: this may have waited for the lock while the owner before worked on.
        sqlx::query(
            "UPDATE tenancy.workspaces SET ownership_changed_at = clock_timestamp(), updated_at = now()
              WHERE id = $1",
        )
        .bind(workspace.as_uuid())
        .execute(&mut *conn)
        .await?;
        self.hooks
            .on_ownership_changed(conn, workspace, previous, heir)
            .await?;
        let payload = json!({"workspace": workspace, "previous": previous, "heir": heir});
        self.emit(conn, events::OWNERSHIP_TRANSFERRED, payload)
            .await?;
        Ok(Handover {
            changed: previous.into_iter().chain([heir]).collect(),
            released,
        })
    }
}
