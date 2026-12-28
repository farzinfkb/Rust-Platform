//! The members of a workspace and who may change them.
//!
//! Every change takes the workspace's lock first and judges what everybody holds only then. Of two changes at once
//! the second sees the first: a manager who was just demoted changes nobody, and two managers who demote each
//! other do not both succeed.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_db::sqlx::{self, FromRow, PgConnection, Row as _, postgres::PgRow};
use ports::tenancy::ScopeId;
use serde_json::json;

use crate::core::{Access, CUSTOM, OWNER};
use crate::store::{events, held, lock_workspace, refuse_suspended};
use crate::{Tenancy, TenancyError};

/// A person in one workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// Who.
    pub user_id: Uuid,
    /// Their role.
    pub role: String,
    /// What they may do, in the order of the catalog.
    pub permissions: Vec<&'static str>,
    /// When they chose this workspace last; `None` if never.
    pub last_active_at: Option<DateTime<Utc>>,
    /// Since when they are a member.
    pub created_at: DateTime<Utc>,
}

/// What changes about a member. `None` leaves that part as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberPatch {
    /// The new role: a preset, or [`CUSTOM`].
    pub role: Option<String>,
    /// The new list, for a member who is or becomes [`CUSTOM`]. One who becomes it without a list holds nothing.
    pub permissions: Option<Vec<String>>,
}

struct Row {
    user_id: Uuid,
    role: String,
    stored: Vec<String>,
    last_active_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

impl FromRow<'_, PgRow> for Row {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            user_id: row.try_get("user_id")?,
            role: row.try_get("role")?,
            stored: row.try_get("permissions")?,
            last_active_at: row.try_get("last_active_at")?,
            created_at: row.try_get("created_at")?,
        })
    }
}

impl Tenancy {
    fn member_of(&self, row: Row) -> Member {
        Member {
            user_id: row.user_id,
            permissions: self
                .catalog
                .access(&row.role, &row.stored)
                .into_permissions(),
            role: row.role,
            last_active_at: row.last_active_at,
            created_at: row.created_at,
        }
    }

    /// The people of a workspace by user id: at most `limit` (1 to 500) after `after`. The next page starts after the last
    /// one. The caller has checked who asks.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn list_members(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        after: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<Member>, TenancyError> {
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT user_id, role, permissions, last_active_at, created_at FROM tenancy.members
              WHERE workspace_id = $1 AND user_id > $2 ORDER BY user_id LIMIT $3",
        )
        .bind(workspace.as_uuid())
        .bind(after.unwrap_or(Uuid::nil()))
        .bind(i64::from(limit.clamp(1, 500)))
        .fetch_all(conn)
        .await?;
        Ok(rows.into_iter().map(|row| self.member_of(row)).collect())
    }

    /// One member, or `None` when the person is none here.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn member(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        user: Uuid,
    ) -> Result<Option<Member>, TenancyError> {
        let row: Option<Row> = sqlx::query_as(
            "SELECT user_id, role, permissions, last_active_at, created_at FROM tenancy.members
              WHERE workspace_id = $1 AND user_id = $2",
        )
        .bind(workspace.as_uuid())
        .bind(user)
        .fetch_optional(conn)
        .await?;
        Ok(row.map(|row| self.member_of(row)))
    }

    /// Gives a member another role or another list. The invitations they sent end where they may no longer give what those
    /// offer.
    ///
    /// # Errors
    ///
    /// [`TenancyError`] says which rule refused it.
    pub async fn update_member(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        actor: Uuid,
        target: Uuid,
        patch: MemberPatch,
    ) -> Result<Member, TenancyError> {
        // Judged first: without the right nobody learns who is a member.
        let (giver, status) = self.lock_as_manager(conn, workspace, actor).await?;
        refuse_suspended(status)?;
        if actor == target {
            return Err(TenancyError::CannotChangeSelf);
        }
        let old = held(conn, workspace, target)
            .await?
            .ok_or(TenancyError::MemberNotFound)?;
        if old.0 == OWNER || patch.role.as_deref() == Some(OWNER) {
            return Err(TenancyError::CannotChangeOwner);
        }
        if !self.catalog.can_change(&giver, &self.access(&old)) {
            return Err(TenancyError::CannotManageMember);
        }
        let role = patch.role.unwrap_or_else(|| old.0.clone());
        let stored = if role == CUSTOM {
            match patch.permissions {
                Some(list) => list,
                // What the list means today: a name that left the catalog must not stand in the way.
                None if old.0 == CUSTOM => {
                    let held = self.access(&old).into_permissions();
                    held.into_iter().map(str::to_owned).collect()
                }
                None => Vec::new(),
            }
        } else if patch.permissions.is_some() {
            return Err(TenancyError::OnlyCustomHasList);
        } else {
            Vec::new()
        };
        if !self.catalog.can_give(&giver, &role, &stored) {
            return Err(TenancyError::CannotGrant);
        }
        let access = self.catalog.access(&role, &stored);
        // In the order of the catalog and without repetitions.
        let stored: &[&str] = if role == CUSTOM {
            access.permissions()
        } else {
            &[]
        };
        let changed = old.0 != role || old.1 != stored;
        let row: Row = sqlx::query_as(
            "UPDATE tenancy.members SET role = $3, permissions = $4
              WHERE workspace_id = $1 AND user_id = $2
             RETURNING user_id, role, permissions, last_active_at, created_at",
        )
        .bind(workspace.as_uuid())
        .bind(target)
        .bind(&role)
        .bind(stored)
        .fetch_one(&mut *conn)
        .await?;
        if changed {
            self.end_invitations(conn, workspace, target, &access)
                .await?;
            let payload = json!({"workspace": workspace, "user": target});
            self.emit(conn, events::MEMBER_CHANGED, payload).await?;
        }
        Ok(self.member_of(row))
    }

    /// Takes a member out, with the invitations they sent. Anybody but the owner may take themselves out. Returns the ids
    /// that the hook wants to announce after the commit.
    ///
    /// # Errors
    ///
    /// [`TenancyError`] says which rule refused it.
    pub async fn remove_member(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        actor: Uuid,
        target: Uuid,
    ) -> Result<Vec<Uuid>, TenancyError> {
        if actor == target {
            lock_workspace(conn, workspace)
                .await
                .map_err(|error| match error {
                    TenancyError::WorkspaceNotFound => TenancyError::MemberNotFound,
                    other => other,
                })?;
            let (role, _) = held(conn, workspace, target)
                .await?
                .ok_or(TenancyError::MemberNotFound)?;
            if role == OWNER {
                return Err(TenancyError::OwnerMustTransfer);
            }
        } else {
            let (giver, _) = self.lock_as_manager(conn, workspace, actor).await?;
            let found = held(conn, workspace, target)
                .await?
                .ok_or(TenancyError::MemberNotFound)?;
            if found.0 == OWNER {
                return Err(TenancyError::CannotChangeOwner);
            }
            if !self.catalog.can_change(&giver, &self.access(&found)) {
                return Err(TenancyError::CannotManageMember);
            }
        }
        let released = self.take_out(conn, workspace, target).await?;
        let payload = json!({"workspace": workspace, "user": target});
        self.emit(conn, events::MEMBER_REMOVED, payload).await?;
        Ok(released)
    }

    /// Removes the row of a member, after the hook. The caller holds the workspace's lock.
    pub(crate) async fn take_out(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        user: Uuid,
    ) -> Result<Vec<Uuid>, TenancyError> {
        let released = self
            .hooks
            .on_member_leaving(conn, user, &[workspace])
            .await?;
        sqlx::query("DELETE FROM tenancy.members WHERE workspace_id = $1 AND user_id = $2")
            .bind(workspace.as_uuid())
            .bind(user)
            .execute(&mut *conn)
            .await?;
        self.end_invitations(conn, workspace, user, &Access::default())
            .await?;
        Ok(released)
    }

    /// Revokes the open invitations of `inviter` that somebody with `access` could not send.
    pub(crate) async fn end_invitations(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        inviter: Uuid,
        access: &Access,
    ) -> Result<(), sqlx::Error> {
        // No more rows than the policy lets a workspace have open, besides expired ones.
        let open: Vec<(Uuid, String, Vec<String>)> = sqlx::query_as(
            "SELECT id, role, permissions FROM tenancy.invitations
              WHERE workspace_id = $1 AND invited_by = $2
                AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now()",
        )
        .bind(workspace.as_uuid())
        .bind(inviter)
        .fetch_all(&mut *conn)
        .await?;
        let ended: Vec<Uuid> = open
            .into_iter()
            .filter(|(_, role, stored)| !self.catalog.can_give(access, role, stored))
            .map(|(id, ..)| id)
            .collect();
        if !ended.is_empty() {
            sqlx::query("UPDATE tenancy.invitations SET revoked_at = now() WHERE id = ANY($1)")
                .bind(&ended)
                .execute(conn)
                .await?;
        }
        Ok(())
    }
}
