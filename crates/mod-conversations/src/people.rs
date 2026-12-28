//! What it means here that somebody goes: a contact, or a member of the team.

use async_trait::async_trait;
use kit_db::Uuid;
use kit_tenant::ScopeId;
use ports::PortError;
use ports::account::{AccountDataPort, EXPORT_MAX_ROWS, ExportSection, rows_section};
use sqlx::PgConnection;

use crate::{ConversationError, Conversations};

impl Conversations {
    /// Deletes everything of a contact: conversations, comments with what stands under them, and how the channels know
    /// them. When they write again they are somebody new.
    ///
    /// Until the row of the contact itself is locked or gone, one more channel can join it. So the module that deletes
    /// the contact locks that row after this and calls this once more.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn delete_contact(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
    ) -> Result<(), ConversationError> {
        // The locks of `sender_lock_key`, in their order.
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('conversations:' || key, 0))
               FROM (SELECT account_id || ':' || external_id AS key FROM conversations.identities
                      WHERE scope_id = $1 AND contact_id = $2 
                      ORDER BY (account_id || ':' || external_id) COLLATE \"C\") keys",
        )
        .bind(scope.as_uuid())
        .bind(contact)
        .execute(&mut *conn)
        .await?;
        for delete in [
            "DELETE FROM conversations.conversations WHERE scope_id = $1 AND contact_id = $2",
            "DELETE FROM conversations.comments WHERE scope_id = $1 AND contact_id = $2",
            "DELETE FROM conversations.identities WHERE scope_id = $1 AND contact_id = $2",
        ] {
            sqlx::query(delete)
                .bind(scope.as_uuid())
                .bind(contact)
                .execute(&mut *conn)
                .await?;
        }
        Ok(())
    }
}

#[async_trait]
impl AccountDataPort for Conversations {
    /// Forgets who wrote and who looks after what. The messages stay: they belong to the workspace and the contact.
    async fn anonymise(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        sqlx::query(
            "UPDATE conversations.conversations SET assigned_to = NULL WHERE assigned_to = $1",
        )
        .bind(user)
        .execute(&mut *conn)
        .await?;
        sqlx::query("UPDATE conversations.messages SET author_id = NULL WHERE author_id = $1")
            .bind(user)
            .execute(conn)
            .await?;
        Ok(())
    }

    /// Sections `conversations_messages`, what the person wrote, and `conversations_assigned`, what they look after. Both
    /// without the contacts.
    async fn export(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        let (rows, total): (serde_json::Value, i64) = sqlx::query_as(
            "SELECT COALESCE((SELECT jsonb_agg(to_jsonb(x) ORDER BY x.id DESC)
                                FROM (SELECT id, conversation_id, text, attachments, template, buttons, action_text,
                                             reply_to_external_id, status, sent_at, edited_at, deleted_at
                                        FROM conversations.messages WHERE author_id = $1
                                       ORDER BY id DESC LIMIT $2) x), '[]'),
                    (SELECT count(*) FROM conversations.messages WHERE author_id = $1)",
        )
        .bind(user)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(&mut *conn)
        .await?;
        let (assigned, all): (serde_json::Value, i64) = sqlx::query_as(
            "SELECT COALESCE((SELECT jsonb_agg(to_jsonb(x) ORDER BY x.id DESC)
                                FROM (SELECT id, status, priority, created_at
                                        FROM conversations.conversations WHERE assigned_to = $1
                                       ORDER BY id DESC LIMIT $2) x), '[]'),
                    (SELECT count(*) FROM conversations.conversations WHERE assigned_to = $1)",
        )
        .bind(user)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(conn)
        .await?;
        Ok(vec![
            ExportSection {
                key: "conversations_messages",
                data: rows_section(rows, total),
            },
            ExportSection {
                key: "conversations_assigned",
                data: rows_section(assigned, all),
            },
        ])
    }
}
