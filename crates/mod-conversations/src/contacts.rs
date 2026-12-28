//! What the module that keeps contacts needs of the channels: who can be reached where, and moving it.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_tenant::ScopeId;
use ports::PortError;
use ports::contacts::{
    ChannelIdentity, ContactChannels, ContactMessage, FollowTable, FollowsContact, RESTORE_CHUNK,
    SplitMove, SplitMoved,
};
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::core::{Attachment, sender_lock_key};
use crate::{ConversationError, Conversations};

/// A shared fault keeps its redacted text.
impl From<ConversationError> for PortError {
    fn from(error: ConversationError) -> Self {
        Self(error.to_string())
    }
}

#[derive(sqlx::FromRow)]
struct IdentityRow {
    id: Uuid,
    contact_id: Uuid,
    account_id: Uuid,
    channel: String,
    provider: String,
    external_id: String,
    display_name: Option<String>,
    username: Option<String>,
    avatar_url: Option<String>,
}

macro_rules! identity_rows {
    ($where:literal) => {
        concat!(
            "SELECT i.id, i.contact_id, i.account_id, a.channel, a.provider, i.external_id, i.display_name, i.username,
                    i.avatar_url
               FROM conversations.identities i JOIN conversations.channel_accounts a ON a.id = i.account_id
              WHERE i.scope_id = $1 AND ",
            $where
        )
    };
}

#[derive(sqlx::FromRow)]
struct MessageRow {
    conversation_id: Uuid,
    contact_id: Uuid,
    text: Option<String>,
    attachments: Json<Vec<Attachment>>,
    identity_since: Option<DateTime<Utc>>,
}

impl Conversations {
    fn identity_of(&self, row: IdentityRow) -> ChannelIdentity {
        let key = sender_lock_key(row.account_id, &row.external_id);
        let number = row
            .external_id
            .strip_prefix('+')
            .unwrap_or(&row.external_id);
        let is_number = self.has_numbers(&row.channel, &row.provider)
            && !number.is_empty()
            && number.bytes().all(|digit| digit.is_ascii_digit());
        let phone = is_number.then(|| number.to_owned());
        let mut identity = ChannelIdentity::new(
            row.id,
            row.contact_id,
            row.account_id,
            row.channel,
            row.external_id,
            key,
        );
        identity.name = row.display_name;
        identity.username = row.username;
        identity.avatar_url = row.avatar_url;
        identity.phone = phone;
        identity
    }
}

#[async_trait]
impl ContactChannels for Conversations {
    fn followers(&self) -> Vec<Arc<dyn FollowsContact>> {
        let conversations = FollowTable::new("conversations", "conversations.conversations");
        let comments = FollowTable::new("comments", "conversations.comments");
        vec![
            FollowTable::new("identities", "conversations.identities").shared(),
            conversations
                .touch("updated_at")
                .identity("identity_id")
                .shared(),
            comments.identity("identity_id").shared(),
        ]
    }

    async fn identities(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
    ) -> Result<Vec<ChannelIdentity>, PortError> {
        let rows: Vec<IdentityRow> =
            sqlx::query_as(identity_rows!("i.contact_id = $2 ORDER BY i.id"))
                .bind(scope.as_uuid())
                .bind(contact)
                .fetch_all(conn)
                .await?;
        Ok(rows.into_iter().map(|row| self.identity_of(row)).collect())
    }

    async fn identity(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        identity: Uuid,
    ) -> Result<Option<ChannelIdentity>, PortError> {
        let row: Option<IdentityRow> = sqlx::query_as(identity_rows!("i.id = $2"))
            .bind(scope.as_uuid())
            .bind(identity)
            .fetch_optional(conn)
            .await?;
        Ok(row.map(|row| self.identity_of(row)))
    }

    async fn lock(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        keys: &[String],
        contact: Uuid,
    ) -> Result<(), PortError> {
        // The locks of `sender_lock_key`, in their order.
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('conversations:' || key, 0))
               FROM (SELECT DISTINCT key COLLATE \"C\" AS key FROM unnest($1::text[]) key ORDER BY 1) keys",
        )
        .bind(keys)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "SELECT FROM conversations.conversations WHERE scope_id = $1 AND contact_id = $2
              ORDER BY id FOR UPDATE",
        )
        .bind(scope.as_uuid())
        .bind(contact)
        .execute(conn)
        .await?;
        Ok(())
    }

    async fn with_number(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        digits: &str,
        except: Uuid,
        limit: i64,
    ) -> Result<Vec<Uuid>, PortError> {
        let (channels, providers) = self.numbered();
        if channels.is_empty() {
            return Ok(Vec::new());
        }
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT i.contact_id
               FROM conversations.channel_accounts a
               JOIN conversations.identities i ON i.account_id = a.id AND i.external_id = ANY ($2)
              WHERE a.scope_id = $1 AND i.contact_id <> $3
                AND (a.channel, a.provider) IN (SELECT * FROM unnest($4::text[], $5::text[]))
              LIMIT $6",
        )
        .bind(scope.as_uuid())
        .bind([digits.to_owned(), format!("+{digits}")])
        .bind(except)
        .bind(channels)
        .bind(providers)
        .bind(limit)
        .fetch_all(conn)
        .await?)
    }

    async fn split(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        split: &SplitMove<'_>,
    ) -> Result<Option<SplitMoved>, PortError> {
        let mut picked = split.conversations.to_vec();
        picked.sort_unstable();
        picked.dedup();
        let fitting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM conversations.conversations c
               JOIN conversations.identities i ON i.id = $3 AND i.account_id = c.account_id
              WHERE c.id = ANY ($4) AND c.scope_id = $1 AND c.contact_id = $2
                AND (c.identity_id IS NULL OR c.identity_id = $3)",
        )
        .bind(scope.as_uuid())
        .bind(split.from)
        .bind(split.identity)
        .bind(&picked)
        .fetch_one(&mut *conn)
        .await?;
        if usize::try_from(fitting) != Ok(picked.len()) {
            return Ok(None);
        }
        sqlx::query(
            "UPDATE conversations.identities SET contact_id = $3
              WHERE id = $4 AND scope_id = $1 AND contact_id = $2",
        )
        .bind(scope.as_uuid())
        .bind(split.from)
        .bind(split.to)
        .bind(split.identity)
        .execute(&mut *conn)
        .await?;
        let conversations = sqlx::query_scalar(
            "UPDATE conversations.conversations SET contact_id = $3, identity_id = $4, updated_at = now()
              WHERE scope_id = $1 AND contact_id = $2 AND (identity_id = $4 OR id = ANY ($5))
             RETURNING id",
        )
        .bind(scope.as_uuid())
        .bind(split.from)
        .bind(split.to)
        .bind(split.identity)
        .bind(&picked)
        .fetch_all(&mut *conn)
        .await?;
        let comments = split_comments(conn, scope, split).await?;
        Ok(Some(SplitMoved {
            conversations,
            comments,
        }))
    }

    async fn last_activity(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
    ) -> Result<Option<DateTime<Utc>>, PortError> {
        Ok(sqlx::query_scalar(
            "SELECT GREATEST(
                        (SELECT max(last_message_at) FROM conversations.conversations
                          WHERE scope_id = $1 AND contact_id = $2),
                        (SELECT max(commented_at) FROM conversations.comments
                          WHERE scope_id = $1 AND contact_id = $2 AND direction = 'in'))",
        )
        .bind(scope.as_uuid())
        .bind(contact)
        .fetch_one(conn)
        .await?)
    }

    async fn message(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        message: Uuid,
    ) -> Result<Option<ContactMessage>, PortError> {
        let row: Option<MessageRow> = sqlx::query_as(
            "SELECT m.conversation_id, c.contact_id, m.text, m.attachments, i.created_at AS identity_since
               FROM conversations.messages m
               JOIN conversations.conversations c ON c.id = m.conversation_id
               LEFT JOIN conversations.identities i ON i.id = c.identity_id
              WHERE m.id = $2 AND m.scope_id = $1 AND m.direction = 'in' AND m.author = 'contact'
                AND m.deleted_at IS NULL",
        )
        .bind(scope.as_uuid())
        .bind(message)
        .fetch_optional(conn)
        .await?;
        Ok(row.map(|row| {
            let mut found = ContactMessage::new(message, row.conversation_id, row.contact_id);
            found.text = row.text;
            found.own_phones = row
                .attachments
                .iter()
                .filter_map(Attachment::own_phone)
                .map(str::to_owned)
                .collect();
            found.identity_since = row.identity_since;
            found
        }))
    }

    async fn forget(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        contact: Uuid,
    ) -> Result<(), PortError> {
        Ok(self.delete_contact(conn, scope, contact).await?)
    }
}

/// The comments of an identity, and our answers below them of which nobody noted whom they answer.
async fn split_comments(
    conn: &mut PgConnection,
    scope: ScopeId,
    split: &SplitMove<'_>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let rows: Vec<(Uuid, bool)> = sqlx::query_as(
        "UPDATE conversations.comments SET contact_id = $3
          WHERE scope_id = $1 AND contact_id = $2 AND identity_id = $4
         RETURNING id, thread_id IS NULL AND direction = 'in'",
    )
    .bind(scope.as_uuid())
    .bind(split.from)
    .bind(split.to)
    .bind(split.identity)
    .fetch_all(&mut *conn)
    .await?;
    let roots: Vec<Uuid> = rows
        .iter()
        .filter(|(_, root)| *root)
        .map(|(id, _)| *id)
        .collect();
    let mut moved: Vec<Uuid> = rows.into_iter().map(|(id, _)| id).collect();
    for roots in roots.chunks(RESTORE_CHUNK) {
        let answers: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE conversations.comments SET contact_id = $3, identity_id = $4
              WHERE thread_id = ANY ($5) AND scope_id = $1 AND contact_id = $2 AND direction = 'out'
                AND identity_id IS NULL
             RETURNING id",
        )
        .bind(scope.as_uuid())
        .bind(split.from)
        .bind(split.to)
        .bind(split.identity)
        .bind(roots)
        .fetch_all(&mut *conn)
        .await?;
        moved.extend(answers);
    }
    Ok(moved)
}
