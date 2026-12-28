//! What the deletion of an account and the export of its data mean for a person of the team.

use async_trait::async_trait;
use kit_db::Uuid;
use ports::PortError;
use ports::account::{AccountDataPort, EXPORT_MAX_ROWS, ExportSection, rows_section};
use sqlx::PgConnection;

use crate::Contacts;

#[async_trait]
impl AccountDataPort for Contacts {
    /// Forgets who wrote a note and who decided, also in what the history keeps for the undo of a merge. The notes and
    /// the history stay: they belong to the workspace.
    async fn anonymise(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        // The history, suggestions and notes, in the order in which merges and their undo lock them. The history by its
        // ids, for an undo holds several merges.
        sqlx::query(
            "SELECT FROM contacts.events
              WHERE actor_user_id = $1 OR (snapshot_names @> ARRAY[$1] AND snapshot_names <> '{}')
              ORDER BY id FOR UPDATE",
        )
        .bind(user)
        .execute(&mut *conn)
        .await?;
        sqlx::query("UPDATE contacts.events SET actor_user_id = NULL WHERE actor_user_id = $1")
            .bind(user)
            .execute(&mut *conn)
            .await?;
        self.forget_decisions(conn, user).await?;
        // Once more: a merge that held a suggestion until now has written it into the history, and a new one.
        self.forget_decisions(conn, user).await?;
        sqlx::query("UPDATE contacts.notes SET user_id = NULL WHERE user_id = $1")
            .bind(user)
            .execute(conn)
            .await?;
        Ok(())
    }

    /// Sections `contacts_notes`, what the person wrote, and `contacts_decisions`, what they did with contacts. Both
    /// without the names of the contacts.
    async fn export(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        let (notes, all_notes): (serde_json::Value, i64) = sqlx::query_as(
            "SELECT COALESCE((SELECT jsonb_agg(to_jsonb(x) ORDER BY x.id DESC)
                                FROM (SELECT id, contact_id, body, created_at FROM contacts.notes
                                       WHERE user_id = $1 ORDER BY id DESC LIMIT $2) x), '[]'),
                    (SELECT count(*) FROM contacts.notes WHERE user_id = $1)",
        )
        .bind(user)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(&mut *conn)
        .await?;
        let (decisions, all): (serde_json::Value, i64) = sqlx::query_as(
            "SELECT COALESCE((SELECT jsonb_agg(to_jsonb(x) ORDER BY x.id DESC)
                                FROM (SELECT id, kind, contact_id, other_contact_id, created_at FROM contacts.events
                                       WHERE actor_user_id = $1 ORDER BY id DESC LIMIT $2) x), '[]'),
                    (SELECT count(*) FROM contacts.events WHERE actor_user_id = $1)",
        )
        .bind(user)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(conn)
        .await?;
        Ok(vec![
            ExportSection {
                key: "contacts_notes",
                data: rows_section(notes, all_notes),
            },
            ExportSection {
                key: "contacts_decisions",
                data: rows_section(decisions, all),
            },
        ])
    }
}

impl Contacts {
    /// Takes a person out of the suggestions, and out of those that the history keeps.
    async fn forget_decisions(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"UPDATE contacts.events
                  SET snapshot = replace(snapshot::text, '"' || $1::text || '"', 'null')::jsonb,
                      snapshot_names = array_remove(snapshot_names, $1)
                WHERE snapshot_names @> ARRAY[$1] AND snapshot_names <> '{}'"#,
        )
        .bind(user)
        .execute(&mut *conn)
        .await?;
        sqlx::query("UPDATE contacts.suggestions SET decided_by = NULL WHERE decided_by = $1")
            .bind(user)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "UPDATE contacts.suggestions
                SET reasons = (SELECT jsonb_agg(CASE WHEN reason ->> 'userId' = $1
                                                     THEN reason - 'userId' - 'value' ELSE reason END ORDER BY nth)
                                 FROM jsonb_array_elements(reasons) WITH ORDINALITY each (reason, nth))
              WHERE jsonb_path_query_array(reasons, '$[*].userId') ? $1",
        )
        .bind(user.to_string())
        .execute(conn)
        .await?;
        Ok(())
    }
}
