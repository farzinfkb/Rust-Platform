//! `AccountDataPort`: what the deletion of an account and the export of its data mean for keys.

use async_trait::async_trait;
use kit_db::Uuid;
use kit_db::sqlx::{self, PgConnection};
use ports::PortError;
use ports::account::{AccountDataPort, EXPORT_MAX_ROWS, ExportSection, rows_section};

use crate::AccessKeys;

#[async_trait]
impl AccountDataPort for AccessKeys {
    /// Ends the keys the person made, and forgets their names and from where they and their programs called. The lines
    /// stay for the workspace, until they are old, and later ones have no address either.
    async fn anonymise(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        sqlx::query(
            "UPDATE access_keys.keys
                SET revoked_at = COALESCE(revoked_at, now()), name = '-', last_used_ip = NULL,
                    creator_gone = true
              WHERE created_by = $1",
        )
        .bind(user)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE access_keys.calls SET ip = NULL WHERE actor_id = $1 AND ip IS NOT NULL",
        )
        .bind(user)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Section `access_keys`: the keys the person made, without anything of the token.
    async fn export(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        let (rows, total): (serde_json::Value, i64) = sqlx::query_as(
            "SELECT COALESCE((SELECT jsonb_agg(to_jsonb(x) ORDER BY x.id DESC)
                                FROM (SELECT id, workspace_id, name, permissions, surfaces, created_at,
                                             expires_at, revoked_at, last_used_at, last_used_ip
                                        FROM access_keys.keys WHERE created_by = $1
                                       ORDER BY id DESC LIMIT $2) x), '[]'),
                    (SELECT count(*) FROM access_keys.keys WHERE created_by = $1)",
        )
        .bind(user)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(conn)
        .await?;
        Ok(vec![ExportSection {
            key: "access_keys",
            data: rows_section(rows, total),
        }])
    }
}
