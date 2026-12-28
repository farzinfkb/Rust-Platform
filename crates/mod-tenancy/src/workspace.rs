//! Workspaces themselves, and the memberships of one person.

use chrono::{DateTime, Utc};
use kit_db::sqlx::{self, AssertSqlSafe, FromRow, PgConnection, Row as _, postgres::PgRow};
use kit_db::{Uuid, new_id};
use ports::PortError;
use ports::tenancy::{ScopeId, WorkspaceReadPort, WorkspaceStatus};
use serde_json::json;

use crate::core::{OWNER, workspace_name};
use crate::store::{events, held, lock_workspace, parse_status, port_error};
use crate::{Tenancy, TenancyError};

/// Memberships of one person that [`Tenancy::me`] reads at most.
const MAX_MEMBERSHIPS: i64 = 200;

/// Id, name and status of the workspace, role and list of the member.
type MembershipRow = (Uuid, String, String, String, Vec<String>);

const COLUMNS: &str = "id, name, status, created_by, ownership_changed_at, created_at, updated_at";

/// A workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    /// Its id, the scope of its rows.
    pub id: ScopeId,
    /// Its name.
    pub name: String,
    /// Whether it is in use.
    pub status: WorkspaceStatus,
    /// Who made it, which need not be its owner any more.
    pub created_by: Uuid,
    /// When its owner changed last; `None` while it has its first one. Secrets that are older were known to somebody
    /// else.
    pub ownership_changed_at: Option<DateTime<Utc>>,
    /// When it was made.
    pub created_at: DateTime<Utc>,
    /// When its name, status or owner changed last.
    pub updated_at: DateTime<Utc>,
}

impl FromRow<'_, PgRow> for Workspace {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: ScopeId::from_uuid(row.try_get("id")?),
            name: row.try_get("name")?,
            status: parse_status(row.try_get("status")?)?,
            created_by: row.try_get("created_by")?,
            ownership_changed_at: row.try_get("ownership_changed_at")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

/// A person's place in one workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Membership {
    /// The workspace.
    pub workspace: ScopeId,
    /// Its name.
    pub workspace_name: String,
    /// Its status. The guard lets nobody into a suspended one.
    pub status: WorkspaceStatus,
    /// The person's role there.
    pub role: String,
    /// What they may do there, in the order of the catalog.
    pub permissions: Vec<&'static str>,
}

/// What a client shows of a person's workspaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Me {
    /// Their memberships, at most 200, the one they work in first and then by last use.
    pub memberships: Vec<Membership>,
    /// Whether [`Tenancy::create_workspace`] would let them make another one now.
    pub can_create_workspace: bool,
}

impl Tenancy {
    /// Makes a workspace that `creator` owns, if the policy allows them another one.
    ///
    /// # Errors
    ///
    /// [`TenancyError::InvalidName`], [`TenancyError::AccountInactive`], [`TenancyError::OwnerRequired`],
    /// [`TenancyError::WorkspaceLimit`], or a failure.
    pub async fn create_workspace(
        &self,
        conn: &mut PgConnection,
        creator: Uuid,
        name: &str,
    ) -> Result<Workspace, TenancyError> {
        let name = workspace_name(name).ok_or(TenancyError::InvalidName)?;
        if !self.lock_account(conn, creator).await? {
            return Err(TenancyError::AccountInactive);
        }
        if self.policy.max_total.is_some() || self.policy.max_per_creator.is_some() {
            // Two at the limit must not both pass the count. A statement of its own: the count is taken after it.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('tenancy.workspaces', 0))")
                .execute(&mut *conn)
                .await?;
        }
        let (owns, below) = self.may_create(conn, creator).await?;
        if !owns {
            return Err(TenancyError::OwnerRequired);
        }
        if !below {
            return Err(TenancyError::WorkspaceLimit);
        }
        self.insert(conn, creator, name).await
    }

    /// Makes a workspace without asking the policy: for signing up, for the set-up of a server and for the
    /// operator. The caller decides who may do that.
    ///
    /// # Errors
    ///
    /// [`TenancyError::InvalidName`], [`TenancyError::AccountInactive`], or a failure.
    pub async fn found_workspace(
        &self,
        conn: &mut PgConnection,
        owner: Uuid,
        name: &str,
    ) -> Result<Workspace, TenancyError> {
        let name = workspace_name(name).ok_or(TenancyError::InvalidName)?;
        if !self.lock_account(conn, owner).await? {
            return Err(TenancyError::AccountInactive);
        }
        self.insert(conn, owner, name).await
    }

    async fn insert(
        &self,
        conn: &mut PgConnection,
        owner: Uuid,
        name: &str,
    ) -> Result<Workspace, TenancyError> {
        let workspace: Workspace = sqlx::query_as(AssertSqlSafe(format!(
            "INSERT INTO tenancy.workspaces (id, name, created_by) VALUES ($1, $2, $3)
             RETURNING {COLUMNS}"
        )))
        .bind(new_id())
        .bind(name)
        .bind(owner)
        .fetch_one(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO tenancy.members (workspace_id, user_id, role, created_by)
             VALUES ($1, $2, $3, $2)",
        )
        .bind(workspace.id.as_uuid())
        .bind(owner)
        .bind(OWNER)
        .execute(&mut *conn)
        .await?;
        let payload = json!({"workspace": workspace.id});
        self.emit(conn, events::WORKSPACE_CREATED, payload).await?;
        Ok(workspace)
    }

    /// Whether they own what the policy asks for, and whether both limits leave room.
    async fn may_create(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<(bool, bool), sqlx::Error> {
        let (mine, total) = (self.policy.max_per_creator, self.policy.max_total);
        // Counts no further than the limit. Without one it counts nothing.
        let (owns, made, all): (bool, i64, i64) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM tenancy.members m
                              JOIN tenancy.workspaces w ON w.id = m.workspace_id
                             WHERE m.user_id = $1 AND m.role = 'owner' AND w.status = 'active'),
                    (SELECT count(*) FROM (SELECT 1 FROM tenancy.workspaces
                                            WHERE created_by = $1 LIMIT $2) mine),
                    (SELECT count(*) FROM (SELECT 1 FROM tenancy.workspaces LIMIT $3) total)",
        )
        .bind(user)
        .bind(i64::from(mine.unwrap_or(0)))
        .bind(i64::from(total.unwrap_or(0)))
        .fetch_one(conn)
        .await?;
        let below = |count: i64, max: Option<u32>| max.is_none_or(|max| count < i64::from(max));
        Ok((
            owns || !self.policy.creator_must_own_active,
            below(made, mine) && below(all, total),
        ))
    }

    /// Takes the right to set a new server up, until the transaction ends: `true` while there is no
    /// workspace. A second caller waits for the first and then gets `false`.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn claim_setup(&self, conn: &mut PgConnection) -> Result<bool, TenancyError> {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('tenancy.setup', 0))")
            .execute(&mut *conn)
            .await?;
        // A statement of its own: its snapshot is taken after the lock, so it sees the winner.
        let free = sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM tenancy.workspaces)")
            .fetch_one(conn)
            .await?;
        Ok(free)
    }

    /// A workspace, or `None` when there is none by that id.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn workspace(
        &self,
        conn: &mut PgConnection,
        id: ScopeId,
    ) -> Result<Option<Workspace>, TenancyError> {
        let found = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM tenancy.workspaces WHERE id = $1"
        )))
        .bind(id.as_uuid())
        .fetch_optional(conn)
        .await?;
        Ok(found)
    }

    /// Ids of active workspaces in ascending order, for work that goes through all of them: at most `limit` (1 to 1000)
    /// after `after`. The next page starts after the last one.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn active_workspaces(
        &self,
        conn: &mut PgConnection,
        after: Option<ScopeId>,
        limit: u32,
    ) -> Result<Vec<ScopeId>, TenancyError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM tenancy.workspaces
              WHERE status = 'active' AND id > $1 ORDER BY id LIMIT $2",
        )
        .bind(after.map_or(Uuid::nil(), |id| id.as_uuid()))
        .bind(i64::from(limit.clamp(1, 1_000)))
        .fetch_all(conn)
        .await?;
        Ok(ids.into_iter().map(ScopeId::from_uuid).collect())
    }

    /// Gives a workspace another name. The caller has checked who asks.
    ///
    /// # Errors
    ///
    /// [`TenancyError::InvalidName`], [`TenancyError::WorkspaceNotFound`], or a failure.
    pub async fn rename(
        &self,
        conn: &mut PgConnection,
        id: ScopeId,
        name: &str,
    ) -> Result<Workspace, TenancyError> {
        let name = workspace_name(name).ok_or(TenancyError::InvalidName)?;
        sqlx::query_as(AssertSqlSafe(format!(
            "UPDATE tenancy.workspaces SET name = $2, updated_at = now() WHERE id = $1
             RETURNING {COLUMNS}"
        )))
        .bind(id.as_uuid())
        .bind(name)
        .fetch_optional(conn)
        .await?
        .ok_or(TenancyError::WorkspaceNotFound)
    }

    /// Suspends a workspace or opens it again: for the operator. `false` when it had that status already. After a
    /// suspension the application closes the live connections of its members.
    ///
    /// # Errors
    ///
    /// [`TenancyError::WorkspaceNotFound`], or a failure.
    pub async fn set_status(
        &self,
        conn: &mut PgConnection,
        id: ScopeId,
        status: WorkspaceStatus,
    ) -> Result<bool, TenancyError> {
        if lock_workspace(conn, id).await? == status {
            return Ok(false);
        }
        sqlx::query("UPDATE tenancy.workspaces SET status = $2, updated_at = now() WHERE id = $1")
            .bind(id.as_uuid())
            .bind(status.as_str())
            .execute(&mut *conn)
            .await?;
        let payload = json!({"workspace": id, "status": status});
        self.emit(conn, events::WORKSPACE_STATUS_CHANGED, payload)
            .await?;
        Ok(true)
    }

    /// Deletes a workspace with its members and invitations, and returns who was a member. The caller has checked who asks,
    /// and deletes its own rows of the workspace in the same transaction. No hook is called.
    ///
    /// # Errors
    ///
    /// [`TenancyError::WorkspaceNotFound`], or a failure.
    pub async fn delete_workspace(
        &self,
        conn: &mut PgConnection,
        id: ScopeId,
    ) -> Result<Vec<Uuid>, TenancyError> {
        lock_workspace(conn, id).await?;
        let members = sqlx::query_scalar(
            "DELETE FROM tenancy.members WHERE workspace_id = $1 RETURNING user_id",
        )
        .bind(id.as_uuid())
        .fetch_all(&mut *conn)
        .await?;
        sqlx::query("DELETE FROM tenancy.workspaces WHERE id = $1")
            .bind(id.as_uuid())
            .execute(&mut *conn)
            .await?;
        self.emit(conn, events::WORKSPACE_DELETED, json!({"workspace": id}))
            .await?;
        Ok(members)
    }

    /// The membership a session works in: `current`, the workspace it chose, while the person is still a member there;
    /// else the one they used last, else the oldest. `None` without any.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn active(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        current: Option<ScopeId>,
    ) -> Result<Option<Membership>, TenancyError> {
        // Every request asks this, so the workspace of the session is looked up alone.
        if let Some(current) = current {
            let row: Option<MembershipRow> = sqlx::query_as(
                "SELECT w.id, w.name, w.status, m.role, m.permissions
                   FROM tenancy.members m JOIN tenancy.workspaces w ON w.id = m.workspace_id
                  WHERE m.workspace_id = $1 AND m.user_id = $2",
            )
            .bind(current.as_uuid())
            .bind(user)
            .fetch_optional(&mut *conn)
            .await?;
            if let Some(row) = row {
                return Ok(Some(self.membership_of(row)?));
            }
        }
        Ok(self.memberships(conn, user, None, 1).await?.pop())
    }

    /// Notes that a person works in a workspace now, when they choose it. `false`: they are no member there, and the
    /// session stays where it is.
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn set_active(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        workspace: ScopeId,
    ) -> Result<bool, TenancyError> {
        let done = sqlx::query(
            "UPDATE tenancy.members SET last_active_at = now()
              WHERE workspace_id = $1 AND user_id = $2",
        )
        .bind(workspace.as_uuid())
        .bind(user)
        .execute(conn)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// A person's workspaces, and whether they can make another one. The first membership is that of
    /// [`Tenancy::active`].
    ///
    /// # Errors
    ///
    /// The database failed.
    pub async fn me(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        current: Option<ScopeId>,
    ) -> Result<Me, TenancyError> {
        let memberships = self
            .memberships(conn, user, current, MAX_MEMBERSHIPS)
            .await?;
        let (owns, below) = self.may_create(conn, user).await?;
        Ok(Me {
            memberships,
            can_create_workspace: owns && below,
        })
    }

    async fn memberships(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        current: Option<ScopeId>,
        limit: i64,
    ) -> Result<Vec<Membership>, sqlx::Error> {
        let rows: Vec<MembershipRow> = sqlx::query_as(
            "SELECT w.id, w.name, w.status, m.role, m.permissions
               FROM tenancy.members m JOIN tenancy.workspaces w ON w.id = m.workspace_id
              WHERE m.user_id = $1
              ORDER BY (w.id = $2) DESC NULLS LAST, m.last_active_at DESC NULLS LAST,
                       m.created_at, w.id
              LIMIT $3",
        )
        .bind(user)
        .bind(current.map(|id| id.as_uuid()))
        .bind(limit)
        .fetch_all(conn)
        .await?;
        rows.into_iter()
            .map(|row| self.membership_of(row))
            .collect()
    }

    fn membership_of(
        &self,
        (id, workspace_name, status, role, stored): MembershipRow,
    ) -> Result<Membership, sqlx::Error> {
        Ok(Membership {
            workspace: ScopeId::from_uuid(id),
            workspace_name,
            status: parse_status(&status)?,
            permissions: self.catalog.access(&role, &stored).into_permissions(),
            role,
        })
    }
}

#[async_trait::async_trait]
impl WorkspaceReadPort for Tenancy {
    async fn status(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
    ) -> Result<Option<WorkspaceStatus>, PortError> {
        let found = self.workspace(conn, workspace).await.map_err(port_error)?;
        Ok(found.map(|workspace| workspace.status))
    }

    async fn role_of(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        user: Uuid,
    ) -> Result<Option<String>, PortError> {
        Ok(held(conn, workspace, user).await?.map(|(role, _)| role))
    }
}
