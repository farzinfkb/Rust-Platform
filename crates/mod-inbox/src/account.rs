//! `AccountDataPort` for the inbox: a deleted account keeps no notifications.
//! Their params and staff messages can hold personal data, and nobody else's records point at them.

use async_trait::async_trait;
use ports::account::{AccountDataPort, EXPORT_MAX_ROWS, ExportSection, rows_section};
use ports::{PgConnection, PortError, Uuid};

/// Erases a deleted account's inbox: its notifications (staff messages included) and which
/// broadcasts it read. It also remembers the user's id, so that an event handled later (a retried
/// job) stores nothing for the account. An account erased without this port is not remembered;
/// calling `anonymise` for it again is harmless and makes up for it.
///
/// Stateless: works inside the caller's connection. The app registers it with the account deletion,
/// next to the other modules' ports.
///
/// A broadcast's `read_count` keeps counting the erased reader: it is a total, not personal data.
#[derive(Debug, Clone, Copy, Default)]
pub struct AccountDataService;

#[async_trait]
impl AccountDataPort for AccountDataService {
    async fn anonymise(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        crate::erased::mark(&mut *conn, user).await?;
        for sql in [
            "DELETE FROM inbox.notifications WHERE user_id = $1",
            "DELETE FROM inbox.broadcast_reads WHERE user_id = $1",
        ] {
            sqlx::query(sql).bind(user).execute(&mut *conn).await?;
        }
        Ok(())
    }

    /// Section `notifications`: the user's own notifications as stored, newest first. Broadcasts are
    /// not about the user and are left out.
    async fn export(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        let (rows, total): (serde_json::Value, i64) = sqlx::query_as(
            "SELECT COALESCE((SELECT jsonb_agg(to_jsonb(n) ORDER BY n.created_at DESC, n.id DESC)
                                FROM (SELECT id, kind, params, link, created_at, read_at
                                        FROM inbox.notifications WHERE user_id = $1
                                       ORDER BY created_at DESC, id DESC LIMIT $2) n), '[]'),
                    (SELECT count(*) FROM inbox.notifications WHERE user_id = $1)",
        )
        .bind(user)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(conn)
        .await?;
        Ok(vec![ExportSection {
            key: "notifications",
            data: rows_section(rows, total),
        }])
    }
}
