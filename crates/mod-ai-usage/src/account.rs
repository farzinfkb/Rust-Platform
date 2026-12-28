//! What the deletion of an account and the export of its data mean for whoever stored a key.

use async_trait::async_trait;
use kit_db::Uuid;
use ports::PortError;
use ports::account::{AccountDataPort, EXPORT_MAX_ROWS, ExportSection, rows_section};
use sqlx::PgConnection;

use crate::AiUsage;

#[async_trait]
impl AccountDataPort for AiUsage {
    /// Forgets who stored a key. It stays: it belongs to the workspace.
    async fn anonymise(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        sqlx::query("UPDATE ai_usage.provider_keys SET added_by = NULL WHERE added_by = $1")
            .bind(user)
            .execute(conn)
            .await?;
        Ok(())
    }

    /// Section `ai_keys`: for which providers the person stored a key, and when.
    async fn export(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        let (rows, all): (serde_json::Value, i64) = sqlx::query_as(
            "SELECT COALESCE((SELECT jsonb_agg(to_jsonb(x) ORDER BY x.added_at DESC)
                                FROM (SELECT provider, added_at FROM ai_usage.provider_keys
                                       WHERE added_by = $1 ORDER BY added_at DESC LIMIT $2) x), '[]'),
                    (SELECT count(*) FROM ai_usage.provider_keys WHERE added_by = $1)",
        )
        .bind(user)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(conn)
        .await?;
        Ok(vec![ExportSection {
            key: "ai_keys",
            data: rows_section(rows, all),
        }])
    }
}
