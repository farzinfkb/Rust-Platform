//! What the deletion of an account and the export of its data mean for whoever set up a webhook.

use async_trait::async_trait;
use kit_db::Uuid;
use ports::PortError;
use ports::account::{AccountDataPort, EXPORT_MAX_ROWS, ExportSection, rows_section};
use sqlx::PgConnection;

use crate::WebhooksOut;

#[async_trait]
impl AccountDataPort for WebhooksOut {
    /// Forgets who made an endpoint. It stays: it belongs to the workspace.
    async fn anonymise(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        sqlx::query("UPDATE webhooks_out.endpoints SET created_by = NULL WHERE created_by = $1")
            .bind(user)
            .execute(conn)
            .await?;
        Ok(())
    }

    /// Section `webhook_endpoints`: those that the person made, without the address, which can hold a token of the
    /// workspace.
    async fn export(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        let (rows, all): (serde_json::Value, i64) = sqlx::query_as(
            "SELECT COALESCE((SELECT jsonb_agg(to_jsonb(x) ORDER BY x.id DESC)
                                FROM (SELECT id, description, kinds, created_at FROM webhooks_out.endpoints
                                       WHERE created_by = $1 ORDER BY id DESC LIMIT $2) x), '[]'),
                    (SELECT count(*) FROM webhooks_out.endpoints WHERE created_by = $1)",
        )
        .bind(user)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(conn)
        .await?;
        Ok(vec![ExportSection {
            key: "webhook_endpoints",
            data: rows_section(rows, all),
        }])
    }
}
