//! Stores what happened on a channel, once.

use chrono::{DateTime, Utc};
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use ports::contacts::{ContactHint, ContactResolution};
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::accounts::{MAX_EXTERNAL_ID, MAX_PROVIDER, field};
use crate::core::{
    AccountStatus, Attachment, Author, Direction, Failure, MAX_DRAFT_BYTES, MAX_TEXT_CHARS,
    MessageStatus, address, clean_json, name, preview, sender_lock_key, start,
};
use crate::event::{
    AccountRef, Arrival, Change, ChangedBy, DeleteEvent, EditEvent, Event, MessageEvent,
    Participant, StatusEvent,
};
use crate::{ConversationError, Conversations};

/// Most characters of what a platform says about a failure.
const MAX_FAILURE_TEXT: usize = 500;
/// Most attachments of a message.
const MAX_ATTACHMENTS: usize = 50;

#[derive(sqlx::FromRow)]
pub(crate) struct AccountRow {
    pub(crate) id: Uuid,
    pub(crate) channel: String,
    status: AccountStatus,
    paused_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
}

impl AccountRow {
    pub(crate) fn takes_in(&self, arrival: Arrival) -> bool {
        match (self.status, arrival) {
            (AccountStatus::Active, _) | (AccountStatus::Paused, Arrival::HandedOver) => true,
            (AccountStatus::Paused, Arrival::Told(at)) => self.paused_at.is_some_and(|p| at < p),
            _ => false,
        }
    }

    /// The clock of a platform can be wrong. A time ahead of ours would keep a conversation on top and its window open;
    /// one before 1970 no cursor can name.
    pub(crate) fn plausible(&self, at: DateTime<Utc>) -> DateTime<Utc> {
        at.clamp(DateTime::UNIX_EPOCH, self.now)
    }
}

/// A person as an account knows them.
pub(crate) struct Known {
    pub(crate) contact: Uuid,
    pub(crate) identity: Uuid,
}

#[derive(sqlx::FromRow)]
struct Stored {
    id: Uuid,
    conversation_id: Uuid,
    direction: Direction,
    status: MessageStatus,
}

impl Conversations {
    /// Stores an event and returns what is different now, for the application to announce after the commit. The list is
    /// empty when nothing was stored: the event was here before, the account is not of this workspace or takes nothing
    /// in, or somebody changed a message that is not theirs. A paused account still takes news of messages that are
    /// here.
    ///
    /// Give each event a transaction of its own. It locks the sender and the conversation until the end.
    ///
    /// # Errors
    ///
    /// [`ConversationError::NotReady`] when the event is about something that is not stored yet: roll back and apply it
    /// again later. [`ConversationError::InvalidField`] for an id that cannot be stored. Also errors of the port for
    /// contacts and of the database.
    pub async fn apply(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        event: &Event,
        arrival: Arrival,
    ) -> Result<Vec<Change>, ConversationError> {
        match event {
            Event::Message(event) => self.apply_message(conn, scope, event, arrival).await,
            Event::Status(event) => apply_status(conn, scope, event, arrival).await,
            Event::Edited(event) => apply_edit(conn, scope, event, arrival).await,
            Event::Deleted(event) => apply_delete(conn, scope, event, arrival).await,
            Event::Comment(event) => self.apply_comment(conn, scope, event, arrival).await,
        }
    }

    async fn apply_message(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        event: &MessageEvent,
        arrival: Arrival,
    ) -> Result<Vec<Change>, ConversationError> {
        field("conversation", &event.conversation, MAX_EXTERNAL_ID)?;
        field("external_id", &event.external_id, MAX_EXTERNAL_ID)?;
        let Some(account) = account(conn, scope, &event.account).await? else {
            return Ok(Vec::new());
        };
        if !account.takes_in(arrival) {
            return Ok(Vec::new());
        }
        let known = match &event.participant {
            Some(person) => Some(self.know(conn, scope, &account, person).await?),
            None => None,
        };
        let sent_at = account.plausible(event.sent_at);
        let news = match arrival {
            Arrival::History { news_after } => news_after.is_some_and(|after| sent_at > after),
            Arrival::Told(_) | Arrival::HandedOver => true,
        };
        let conversation = &event.conversation;
        let (id, contact) = match known {
            Some(known) => open(conn, scope, &account, conversation, &known, news).await?,
            // A copy that does not name the other side can only join what is there.
            None => existing(conn, &account, conversation)
                .await?
                .ok_or(ConversationError::NotReady("the conversation"))?,
        };
        let text = event
            .text
            .as_deref()
            .map(|text| start(text, MAX_TEXT_CHARS));
        let text = text.as_deref();
        if event.direction == Direction::Out && is_former(conn, id, &event.external_id).await? {
            return Ok(Vec::new());
        }
        let Some(message) = insert(conn, scope, id, event, text, sent_at).await? else {
            return Ok(Vec::new());
        };
        count(conn, id, event, text, sent_at, news).await?;
        self.contacts
            .touch_activity(conn, scope, contact, sent_at)
            .await?;
        Ok(vec![
            Change::MessageCreated(message),
            Change::ConversationUpdated(id),
        ])
    }

    /// The contact and the identity of somebody who wrote, made when they are new. Locks the person at this account, so
    /// that two first messages make one contact.
    pub(crate) async fn know(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        account: &AccountRow,
        person: &Participant,
    ) -> Result<Known, ConversationError> {
        field("participant", &person.external_id, MAX_EXTERNAL_ID)?;
        lock(conn, &sender_lock_key(account.id, &person.external_id)).await?;
        let mut hint = ContactHint::new(account.id, &account.channel, &person.external_id);
        hint.name = name(person.name.as_deref());
        hint.username = name(person.username.as_deref());
        hint.avatar_url = address(person.avatar_url.as_deref());
        hint.phone = name(person.phone.as_deref());
        let found: Option<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT id, contact_id FROM conversations.identities
              WHERE account_id = $1 AND external_id = $2",
        )
        .bind(account.id)
        .bind(&person.external_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((identity, contact)) = found {
            refresh(conn, identity, &hint).await?;
            return Ok(Known { contact, identity });
        }
        let resolved = self
            .contacts
            .resolve_for_identity(conn, scope, &hint)
            .await?;
        let contact = resolved.contact();
        let identity = new_id();
        sqlx::query(
            "INSERT INTO conversations.identities
                    (id, scope_id, account_id, external_id, contact_id, display_name, username, avatar_url)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(identity)
        .bind(scope.as_uuid())
        .bind(account.id)
        .bind(&hint.external_id)
        .bind(contact)
        .bind(&hint.name)
        .bind(&hint.username)
        .bind(&hint.avatar_url)
        .execute(&mut *conn)
        .await?;
        if let ContactResolution::Existing {
            matched_digits: Some(digits),
            ..
        } = &resolved
        {
            self.contacts
                .record_auto_link(conn, scope, contact, identity, digits)
                .await?;
        }
        Ok(Known { contact, identity })
    }
}

/// Holds an advisory lock until the end of the transaction.
pub(crate) async fn lock(conn: &mut PgConnection, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('conversations:' || $1, 0))")
        .bind(key)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) async fn account(
    conn: &mut PgConnection,
    scope: ScopeId,
    account: &AccountRef,
) -> Result<Option<AccountRow>, ConversationError> {
    if let AccountRef::External {
        provider,
        external_id,
    } = account
    {
        field("provider", provider, MAX_PROVIDER)?;
        field("account", external_id, MAX_EXTERNAL_ID)?;
    }
    let found = match account {
        AccountRef::Id(id) => sqlx::query_as(
            "SELECT id, channel, status, paused_at, now() AS now
               FROM conversations.channel_accounts WHERE scope_id = $1 AND id = $2",
        )
        .bind(scope.as_uuid())
        .bind(id),
        AccountRef::External {
            provider,
            external_id,
        } => sqlx::query_as(
            "SELECT id, channel, status, paused_at, now() AS now
               FROM conversations.channel_accounts
              WHERE scope_id = $1 AND provider = $2 AND external_id = $3",
        )
        .bind(scope.as_uuid())
        .bind(provider)
        .bind(external_id),
    };
    Ok(found.fetch_optional(conn).await?)
}

/// The latest name and picture of somebody who is known. What the platform leaves out stays.
async fn refresh(
    conn: &mut PgConnection,
    identity: Uuid,
    hint: &ContactHint,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE conversations.identities
            SET display_name = COALESCE($2, display_name), username = COALESCE($3, username),
                avatar_url = COALESCE($4, avatar_url)
          WHERE id = $1
            AND (display_name, username, avatar_url) IS DISTINCT FROM
                (COALESCE($2, display_name), COALESCE($3, username), COALESCE($4, avatar_url))",
    )
    .bind(identity)
    .bind(&hint.name)
    .bind(&hint.username)
    .bind(&hint.avatar_url)
    .execute(conn)
    .await?;
    Ok(())
}

/// The conversation, made when it is new, with its row locked. History comes in closed, so that an old inbox does not
/// flood the open one.
async fn open(
    conn: &mut PgConnection,
    scope: ScopeId,
    account: &AccountRow,
    external_id: &str,
    known: &Known,
    news: bool,
) -> Result<(Uuid, Uuid), sqlx::Error> {
    sqlx::query_as(
        "INSERT INTO conversations.conversations AS c
                (id, scope_id, account_id, external_id, contact_id, identity_id, status)
         VALUES ($1, $2, $3, $4, $5, $6, CASE WHEN $7 THEN 'open' ELSE 'closed' END)
         ON CONFLICT (account_id, external_id) DO UPDATE
            SET identity_id = COALESCE(c.identity_id,
                    CASE WHEN c.contact_id = EXCLUDED.contact_id THEN EXCLUDED.identity_id END)
         RETURNING id, contact_id",
    )
    .bind(new_id())
    .bind(scope.as_uuid())
    .bind(account.id)
    .bind(external_id)
    .bind(known.contact)
    .bind(known.identity)
    .bind(news)
    .fetch_one(conn)
    .await
}

async fn existing(
    conn: &mut PgConnection,
    account: &AccountRow,
    external_id: &str,
) -> Result<Option<(Uuid, Uuid)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, contact_id FROM conversations.conversations
          WHERE account_id = $1 AND external_id = $2 FOR UPDATE",
    )
    .bind(account.id)
    .bind(external_id)
    .fetch_optional(conn)
    .await
}

/// The id of the new message, or `None` when it was there.
async fn insert(
    conn: &mut PgConnection,
    scope: ScopeId,
    conversation: Uuid,
    event: &MessageEvent,
    text: Option<&str>,
    sent_at: DateTime<Utc>,
) -> Result<Option<Uuid>, ConversationError> {
    let author = match event.direction {
        Direction::In => Author::Contact,
        Direction::Out => Author::Person,
    };
    let reply_to = event.reply_to.as_deref();
    if let Some(reply_to) = reply_to {
        field("reply_to", reply_to, MAX_EXTERNAL_ID)?;
    }
    let id = sqlx::query_scalar(
        "INSERT INTO conversations.messages
                (id, scope_id, conversation_id, direction, author, text, attachments, external_id,
                 reply_to_external_id, status, sent_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'sent', $10)
         ON CONFLICT (conversation_id, external_id) DO NOTHING
         RETURNING id",
    )
    .bind(new_id())
    .bind(scope.as_uuid())
    .bind(conversation)
    .bind(event.direction)
    .bind(author)
    .bind(text)
    .bind(Json(storable(&event.attachments)))
    .bind(&event.external_id)
    .bind(reply_to)
    .bind(sent_at)
    .fetch_optional(conn)
    .await?;
    Ok(id)
}

/// The attachments that are kept: not more, and not larger, than a message of ours can have.
fn storable(attachments: &[Attachment]) -> Vec<serde_json::Value> {
    let mut room = MAX_DRAFT_BYTES;
    let kept = attachments.iter().filter_map(|attachment| {
        let value = clean_json(serde_json::to_value(attachment).ok()?);
        room = room.checked_sub(value.to_string().len())?;
        Some(value)
    });
    kept.take(MAX_ATTACHMENTS).collect()
}

/// Brings the conversation up to date with a message that was just stored.
async fn count(
    conn: &mut PgConnection,
    conversation: Uuid,
    event: &MessageEvent,
    text: Option<&str>,
    sent_at: DateTime<Utc>,
    news: bool,
) -> Result<(), sqlx::Error> {
    let inbound = event.direction == Direction::In;
    sqlx::query(
        "UPDATE conversations.conversations
            SET last_message_at = GREATEST(last_message_at, $2),
                last_message_preview =
                    CASE WHEN last_message_at > $2 THEN last_message_preview ELSE $3 END,
                last_message_direction =
                    CASE WHEN last_message_at > $2 THEN last_message_direction ELSE $4 END,
                last_inbound_at =
                    CASE WHEN $5 THEN GREATEST(last_inbound_at, $2) ELSE last_inbound_at END,
                unread_count = unread_count + CASE WHEN $6 THEN 1 ELSE 0 END,
                status = CASE WHEN $6 THEN 'open' ELSE status END,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(conversation)
    .bind(sent_at)
    .bind(preview(text, event.attachments.len()))
    .bind(event.direction)
    .bind(inbound)
    .bind(inbound && news)
    .execute(conn)
    .await?;
    Ok(())
}

/// The message that an event is about, with its conversation and itself locked. `None` when the account is not ours or
/// disconnected, for an earlier copy of a message that was sent anew, and for an account that is paused also when the message is not here and never will be.
async fn stored(
    conn: &mut PgConnection,
    scope: ScopeId,
    at: &AccountRef,
    (conversation, external_id): (&str, &str),
    arrival: Arrival,
) -> Result<Option<(AccountRow, Stored)>, ConversationError> {
    field("conversation", conversation, MAX_EXTERNAL_ID)?;
    field("external_id", external_id, MAX_EXTERNAL_ID)?;
    let Some(account) = account(conn, scope, at).await? else {
        return Ok(None);
    };
    if account.status == AccountStatus::Disconnected {
        return Ok(None);
    }
    let missing = |what| {
        if account.takes_in(arrival) {
            Err(ConversationError::NotReady(what))
        } else {
            Ok(None)
        }
    };
    let Some((conversation, _)) = existing(conn, &account, conversation).await? else {
        return missing("the conversation");
    };
    let message: Option<Stored> = sqlx::query_as(
        "SELECT id, conversation_id, direction, status FROM conversations.messages
          WHERE conversation_id = $1 AND external_id = $2 FOR UPDATE",
    )
    .bind(conversation)
    .bind(external_id)
    .fetch_optional(&mut *conn)
    .await?;
    match message {
        Some(message) => Ok(Some((account, message))),
        None if is_former(conn, conversation, external_id).await? => Ok(None),
        None => missing("the message"),
    }
}

/// Whether this was the id of a message that came back and was sent anew. Nothing counts that happens to that copy.
async fn is_former(
    conn: &mut PgConnection,
    conversation: Uuid,
    external_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM conversations.messages
                         WHERE conversation_id = $1 AND former_ids <> '{}' AND $2 = ANY (former_ids))",
    )
    .bind(conversation)
    .bind(external_id)
    .fetch_one(conn)
    .await
}

async fn apply_status(
    conn: &mut PgConnection,
    scope: ScopeId,
    event: &StatusEvent,
    arrival: Arrival,
) -> Result<Vec<Change>, ConversationError> {
    let found = stored(
        conn,
        scope,
        &event.account,
        (&event.conversation, &event.external_id),
        arrival,
    );
    let Some((_, message)) = found.await? else {
        return Ok(Vec::new());
    };
    let ours = message.direction == Direction::Out;
    if !ours || !message.status.yields_to(event.status) {
        return Ok(Vec::new());
    }
    let failed = event.status == MessageStatus::Failed;
    let text = event.error.as_deref().filter(|_| failed).map(shorten);
    sqlx::query(
        // Why an earlier change did not happen stays, unless there is worse to tell.
        "UPDATE conversations.messages
            SET status = $2, failure = COALESCE($3, failure),
                failure_text = CASE WHEN $3 IS NULL THEN failure_text ELSE $4 END
          WHERE id = $1",
    )
    .bind(message.id)
    .bind(event.status)
    .bind(failed.then_some(Failure::NotDelivered))
    .bind(text)
    .execute(conn)
    .await?;
    Ok(vec![Change::MessageUpdated(message.id)])
}

/// The words of a platform about a failure, as far as they are kept.
pub(crate) fn shorten(text: &str) -> String {
    start(text, MAX_FAILURE_TEXT)
}

fn may(by: ChangedBy, message: &Stored) -> bool {
    match by {
        ChangedBy::Author => true,
        ChangedBy::Us => message.direction == Direction::Out,
        ChangedBy::Contact => message.direction == Direction::In,
    }
}

async fn apply_edit(
    conn: &mut PgConnection,
    scope: ScopeId,
    event: &EditEvent,
    arrival: Arrival,
) -> Result<Vec<Change>, ConversationError> {
    let found = stored(
        conn,
        scope,
        &event.account,
        (&event.conversation, &event.external_id),
        arrival,
    );
    let Some((account, message)) = found.await? else {
        return Ok(Vec::new());
    };
    if !may(event.by, &message) {
        return Ok(Vec::new());
    }
    let text = event
        .text
        .as_deref()
        .map(|text| start(text, MAX_TEXT_CHARS));
    // Edits can come in the wrong order, twice, and after the message is gone.
    let done = sqlx::query(
        "UPDATE conversations.messages SET text = $2, edited_at = $3
          WHERE id = $1 AND deleted_at IS NULL AND (edited_at IS NULL OR edited_at < $3
                             OR (edited_at = $3 AND text IS DISTINCT FROM $2))",
    )
    .bind(message.id)
    .bind(&text)
    .bind(account.plausible(event.at))
    .execute(&mut *conn)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(Vec::new());
    }
    changed(conn, message.id, message.conversation_id).await
}

async fn apply_delete(
    conn: &mut PgConnection,
    scope: ScopeId,
    event: &DeleteEvent,
    arrival: Arrival,
) -> Result<Vec<Change>, ConversationError> {
    let found = stored(
        conn,
        scope,
        &event.account,
        (&event.conversation, &event.external_id),
        arrival,
    );
    let Some((account, message)) = found.await? else {
        return Ok(Vec::new());
    };
    if !may(event.by, &message) {
        return Ok(Vec::new());
    }
    let done = sqlx::query(
        "UPDATE conversations.messages SET deleted_at = $2 WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(message.id)
    .bind(account.plausible(event.at))
    .execute(&mut *conn)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(Vec::new());
    }
    changed(conn, message.id, message.conversation_id).await
}

#[derive(sqlx::FromRow)]
struct Last {
    sent_at: DateTime<Utc>,
    direction: Direction,
    text: Option<String>,
    files: i32,
    deleted: bool,
}

/// A message says something else now, or a copy of it is gone: so does the list, when that was the latest. The caller
/// holds the conversation.
pub(crate) async fn changed(
    conn: &mut PgConnection,
    message: Uuid,
    conversation: Uuid,
) -> Result<Vec<Change>, ConversationError> {
    let mut changes = vec![Change::MessageUpdated(message)];
    let last: Option<Last> = sqlx::query_as(
        "SELECT sent_at, direction, left(text, 1000) AS text, jsonb_array_length(attachments) AS files,
                deleted_at IS NOT NULL AS deleted
           FROM conversations.messages WHERE conversation_id = $1
          ORDER BY sent_at DESC, id DESC LIMIT 1",
    )
    .bind(conversation)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(last) = last else {
        return Ok(changes);
    };
    let files = usize::try_from(last.files).unwrap_or(0);
    let shown = preview(last.text.as_deref(), files).filter(|_| !last.deleted);
    let done = sqlx::query(
        "UPDATE conversations.conversations
            SET last_message_at = $2, last_message_direction = $3, last_message_preview = $4, updated_at = now()
          WHERE id = $1
            AND (last_message_at, last_message_direction, last_message_preview) IS DISTINCT FROM ($2, $3, $4)",
    )
    .bind(conversation)
    .bind(last.sent_at)
    .bind(last.direction)
    .bind(shown)
    .execute(conn)
    .await?;
    if done.rows_affected() > 0 {
        changes.push(Change::ConversationUpdated(conversation));
    }
    Ok(changes)
}
