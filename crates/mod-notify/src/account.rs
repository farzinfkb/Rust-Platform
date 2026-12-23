//! `AccountDataPort` for notifications: a deleted account keeps no preferences and no trace of the
//! campaigns it was in.

use async_trait::async_trait;
use ports::account::{AccountDataPort, EXPORT_MAX_ROWS, ExportSection, rows_section};
use ports::{PgConnection, PortError, Uuid};

/// Erases a deleted account's notification choices, the marketing consent included, and takes its id off
/// the campaigns it was a recipient of. The recipient rows stay, under a random id, so that the totals of
/// a campaign do not change; a mail that was not sent yet is not sent.
///
/// Stateless: works inside the caller's connection. The app registers it with the account deletion,
/// next to the other modules' ports.
#[derive(Debug, Clone, Copy, Default)]
pub struct AccountDataService;

/// Key of the advisory lock between an erasure and the freeze of an audience ("noti", "aud").
const LOCK: i64 = 0x6e6f_7469_0061_7564;

/// Holds erasures up until the caller's transaction ends, after those in progress have ended. A
/// freeze of an audience needs it before it commits: the ids it stored may have been erased since it
/// read them, and an erasure cannot see them until then. Every account deletion waits meanwhile, so
/// take it as late as possible.
pub(crate) async fn hold_erasures(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(LOCK)
        .execute(conn)
        .await
        .map(|_| ())
}

#[async_trait]
impl AccountDataPort for AccountDataService {
    async fn anonymise(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(LOCK)
            .execute(&mut *conn)
            .await?;
        for sql in [
            "DELETE FROM notify.notification_preferences WHERE user_id = $1",
            "UPDATE notify.campaign_recipients
                SET user_id = gen_random_uuid(), claimed_at = NULL, claim_run = NULL, refused_by = NULL,
                    status = CASE WHEN status IN ('pending', 'claimed') THEN 'skipped' ELSE status END
              WHERE user_id = $1",
        ] {
            sqlx::query(sql).bind(user).execute(&mut *conn).await?;
        }
        Ok(())
    }

    /// Sections `notification_preferences` (the choices the user made; what they left alone has the
    /// default) and `campaigns` (the marketing mails the user was sent, newest first).
    async fn export(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        let choices: serde_json::Value = sqlx::query_scalar(
            "SELECT COALESCE(jsonb_agg(to_jsonb(p) ORDER BY p.category, p.channel), '[]')
               FROM (SELECT category, channel, enabled, updated_at
                       FROM notify.notification_preferences WHERE user_id = $1) p",
        )
        .bind(user)
        .fetch_one(&mut *conn)
        .await?;
        let (mails, total): (serde_json::Value, i64) = sqlx::query_as(
            "WITH own AS (
                 SELECT c.id AS campaign_id, c.subject, r.updated_at AS sent_at, r.unsubscribed_at
                   FROM notify.campaign_recipients r JOIN notify.campaigns c ON c.id = r.campaign_id
                  WHERE r.user_id = $1 AND r.status = 'sent')
             SELECT COALESCE((SELECT jsonb_agg(to_jsonb(o) ORDER BY o.sent_at DESC, o.campaign_id)
                                FROM (SELECT * FROM own ORDER BY sent_at DESC, campaign_id LIMIT $2) o), '[]'),
                    (SELECT count(*) FROM own)",
        )
        .bind(user)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(conn)
        .await?;
        Ok(vec![
            ExportSection {
                key: "notification_preferences",
                data: rows_section(choices, 0),
            },
            ExportSection {
                key: "campaigns",
                data: rows_section(mails, total),
            },
        ])
    }
}
