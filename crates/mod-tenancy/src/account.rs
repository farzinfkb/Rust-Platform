//! `AccountDataPort`: what the deletion of an account and the export of its data mean for workspaces.

use async_trait::async_trait;
use kit_db::Uuid;
use kit_db::sqlx::{self, PgConnection};
use ports::PortError;
use ports::account::{
    AccountDataPort, DeletionBlocker, EXPORT_MAX_ROWS, ExportSection, rows_section,
};
use ports::tenancy::ScopeId;

use crate::Tenancy;
use crate::store::uuids;

const OWNS: &str =
    "SELECT EXISTS (SELECT 1 FROM tenancy.members WHERE user_id = $1 AND role = 'owner')";

#[async_trait]
impl AccountDataPort for Tenancy {
    /// The owner of a workspace is not deleted. Nobody becomes one meanwhile: that locks the account first.
    async fn deletion_blocker(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Option<DeletionBlocker>, PortError> {
        let owns: bool = sqlx::query_scalar(OWNS).bind(user).fetch_one(conn).await?;
        Ok(owns.then_some(DeletionBlocker::OwnsWorkspace))
    }

    /// Takes the person out of every workspace, after one call of the hook for all of them, ends the invitations they
    /// sent and deletes those they accepted, which hold their address. One that was never accepted keeps its address
    /// until [`prune_invitations`](crate::prune_invitations) deletes it. Nothing takes the ids that the hook returns
    /// here. Fails for an owner.
    async fn anonymise(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        // In the order of the ids, so that two deletions do not wait for each other.
        let locked: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM tenancy.workspaces
              WHERE id IN (SELECT workspace_id FROM tenancy.members WHERE user_id = $1)
              ORDER BY id FOR NO KEY UPDATE",
        )
        .bind(user)
        .fetch_all(&mut *conn)
        .await?;
        // Again under the locks: somebody may have removed the person while this waited.
        let joined: Vec<Uuid> = sqlx::query_scalar(
            "SELECT workspace_id FROM tenancy.members
              WHERE user_id = $1 AND workspace_id = ANY($2) ORDER BY workspace_id",
        )
        .bind(user)
        .bind(&locked)
        .fetch_all(&mut *conn)
        .await?;
        let owns: bool = sqlx::query_scalar(OWNS)
            .bind(user)
            .fetch_one(&mut *conn)
            .await?;
        if owns {
            return Err(PortError("the account owns a workspace".into()));
        }
        let workspaces: Vec<ScopeId> = joined.into_iter().map(ScopeId::from_uuid).collect();
        if !workspaces.is_empty() {
            self.hooks
                .on_member_leaving(conn, user, &workspaces)
                .await?;
            sqlx::query(
                "DELETE FROM tenancy.members WHERE user_id = $1 AND workspace_id = ANY($2)",
            )
            .bind(user)
            .bind(uuids(&workspaces))
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "UPDATE tenancy.invitations SET revoked_at = now()
                  WHERE workspace_id = ANY($2) AND invited_by = $1
                    AND accepted_at IS NULL AND revoked_at IS NULL",
            )
            .bind(user)
            .bind(uuids(&workspaces))
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query("DELETE FROM tenancy.invitations WHERE accepted_by = $1")
            .bind(user)
            .execute(conn)
            .await?;
        Ok(())
    }

    /// Section `workspaces`: where the person is a member, and as what.
    async fn export(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        let (rows, total): (serde_json::Value, i64) = sqlx::query_as(
            "SELECT COALESCE((SELECT jsonb_agg(to_jsonb(x) ORDER BY x.created_at, x.workspace_id)
                                FROM (SELECT m.workspace_id, w.name, m.role, m.permissions, m.created_at
                                        FROM tenancy.members m
                                        JOIN tenancy.workspaces w ON w.id = m.workspace_id
                                       WHERE m.user_id = $1
                                       ORDER BY m.created_at, m.workspace_id LIMIT $2) x), '[]'),
                    (SELECT count(*) FROM tenancy.members WHERE user_id = $1)",
        )
        .bind(user)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(conn)
        .await?;
        Ok(vec![ExportSection {
            key: "workspaces",
            data: rows_section(rows, total),
        }])
    }
}
