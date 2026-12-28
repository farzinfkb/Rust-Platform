//! `WorkspaceAccessPort`: what members may do, for modules that act in their name.

use std::collections::HashMap;

use async_trait::async_trait;
use kit_db::Uuid;
use kit_db::sqlx::{self, PgConnection};
use ports::PortError;
use ports::tenancy::{Holder, ScopeId, WorkspaceAccessPort, WorkspaceStatus};

use crate::store::{Held, held, lock_workspace, parse_status, port_error};
use crate::{Tenancy, TenancyError};

impl Tenancy {
    fn holder(&self, status: WorkspaceStatus, held: &Held) -> Holder {
        let permissions = self.access(held).into_permissions();
        Holder {
            status,
            permissions: permissions.into_iter().map(str::to_owned).collect(),
        }
    }
}

#[async_trait]
impl WorkspaceAccessPort for Tenancy {
    async fn holders(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        users: &[Uuid],
    ) -> Result<HashMap<Uuid, Holder>, PortError> {
        let rows: Vec<(Uuid, String, String, Vec<String>)> = sqlx::query_as(
            "SELECT m.user_id, w.status, m.role, m.permissions
               FROM tenancy.members m JOIN tenancy.workspaces w ON w.id = m.workspace_id
              WHERE m.workspace_id = $1 AND m.user_id = ANY($2)",
        )
        .bind(workspace.as_uuid())
        .bind(users)
        .fetch_all(&mut *conn)
        .await?;
        if rows.is_empty() {
            return Ok(HashMap::new());
        }
        let members: Vec<Uuid> = rows.iter().map(|row| row.0).collect();
        let accounts = self.users.summaries(conn, &members).await?;
        let mut found = HashMap::with_capacity(rows.len());
        for (user, status, role, stored) in rows {
            let active = |account: &ports::users::UserSummary| {
                account.id == user && account.status == "active"
            };
            if accounts.iter().any(active) {
                let holder = self.holder(parse_status(&status)?, &(role, stored));
                found.insert(user, holder);
            }
        }
        Ok(found)
    }

    async fn lock_holder(
        &self,
        conn: &mut PgConnection,
        workspace: ScopeId,
        user: Uuid,
    ) -> Result<Option<Holder>, PortError> {
        if !self.lock_account(conn, user).await? {
            return Ok(None);
        }
        let status = match lock_workspace(conn, workspace).await {
            Ok(status) => status,
            Err(TenancyError::WorkspaceNotFound) => return Ok(None),
            Err(error) => return Err(port_error(error)),
        };
        let held = held(conn, workspace, user).await?;
        Ok(held.map(|held| self.holder(status, &held)))
    }
}
