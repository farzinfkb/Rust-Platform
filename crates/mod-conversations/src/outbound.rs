//! Writing messages, and changing what was sent. Nothing here talks to a platform: the row says what is to be done, and
//! a job of [`Conversations::deliver`] does it.

use std::fmt;
use std::time::Duration;

use chrono::{DateTime, Utc};
use kit_db::{Uuid, new_id};
use kit_jobs::{Job, enqueue};
use kit_tenant::ScopeId;
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::accounts::field;
use crate::core::{
    AccountStatus, Action, AfterUnclear, Author, Direction, Draft, Failure, MessageStatus, Sent,
    TextLimits, action_refusal, clean_json, preview, refusal,
};
use crate::event::Change;
use crate::provider::{Channel, ChannelProvider};
use crate::queries::Message;
use crate::record::{arrived, settle};
use crate::{ConversationError, Conversations};

/// The kind of the job that sends a message or a change of it.
pub const DELIVER_JOB: &str = "conversations.deliver";
/// Most characters of an idempotency key.
const MAX_KEY: usize = 200;
/// Most bytes of a note of the application, as JSON.
const MAX_ORIGIN_BYTES: usize = 16 << 10;

/// Who writes a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writer {
    /// This person.
    Person(Uuid),
    /// A program, alone.
    Ai,
}

/// A message to send.
#[derive(Clone)]
#[non_exhaustive]
pub struct NewMessage {
    /// What it says.
    pub draft: Draft,
    /// Who writes it.
    pub writer: Writer,
    /// The message it answers, by its id here.
    pub reply_to: Option<Uuid>,
    /// Chosen by the client, once per message: a repeated request with the same key sends nothing more.
    pub key: String,
    /// What the application wants to find on the message later, such as the key of a program; 16 KiB at most.
    pub origin: Option<serde_json::Value>,
}

impl NewMessage {
    /// One that answers no message in particular.
    #[must_use]
    pub fn new(draft: Draft, writer: Writer, key: impl Into<String>) -> Self {
        Self {
            draft,
            writer,
            reply_to: None,
            key: key.into(),
            origin: None,
        }
    }

    /// An answer to this message.
    #[must_use]
    pub fn reply_to(mut self, message: Uuid) -> Self {
        self.reply_to = Some(message);
        self
    }

    /// With this note of the application.
    #[must_use]
    pub fn origin(mut self, origin: serde_json::Value) -> Self {
        self.origin = Some(origin);
        self
    }
}

/// Without the texts.
impl fmt::Debug for NewMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewMessage")
            .field("draft", &self.draft)
            .field("writer", &self.writer)
            .field("reply_to", &self.reply_to)
            .finish_non_exhaustive()
    }
}

/// A conversation that is locked, with what decides whether something may be sent.
#[derive(sqlx::FromRow)]
struct Held {
    id: Uuid,
    contact_id: Uuid,
    last_inbound_at: Option<DateTime<Utc>>,
    channel: String,
    provider: String,
    account_status: AccountStatus,
    now: DateTime<Utc>,
}

/// A message that is locked.
#[derive(sqlx::FromRow)]
struct Own {
    direction: Direction,
    author: Author,
    status: MessageStatus,
    text: Option<String>,
    files: i32,
    template: bool,
    linked: bool,
    written_here: bool,
    deleted: bool,
    action: Option<Action>,
    unclear: bool,
    sent_at: DateTime<Utc>,
}

impl Conversations {
    /// Writes a message and has it sent soon, after those that wait in the conversation. The same key again returns the
    /// message that is there, without changes. The conversation then counts as read, also when a program answered.
    ///
    /// # Errors
    ///
    /// * [`ConversationNotFound`](ConversationError::ConversationNotFound)
    /// * [`KeyReused`](ConversationError::KeyReused) when the key belongs to another message
    /// * [`CannotSend`](ConversationError::CannotSend) when the account does not work or the platform keeps such a
    ///   message back now; [`refresh_window`](Self::refresh_window) may help
    /// * [`InvalidDraft`](ConversationError::InvalidDraft) and [`InvalidField`](ConversationError::InvalidField)
    /// * [`ReplyTargetNotFound`](ConversationError::ReplyTargetNotFound) and
    ///   [`ReplyNotAllowed`](ConversationError::ReplyNotAllowed)
    /// * errors of the port for contacts and of the database
    pub async fn send(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        conversation: Uuid,
        new: &NewMessage,
    ) -> Result<(Message, Vec<Change>), ConversationError> {
        field("key", &new.key, MAX_KEY)?;
        let origin = new.origin.clone().map(clean_json);
        let size = origin.as_ref().map_or(0, |note| note.to_string().len());
        if size > MAX_ORIGIN_BYTES {
            return Err(ConversationError::InvalidField("origin"));
        }
        let held = hold(conn, scope, conversation).await?;
        let hash = new.draft.fingerprint(new.reply_to);
        let earlier: Option<(Uuid, Vec<u8>)> = sqlx::query_as(
            "SELECT id, request_hash FROM conversations.messages
              WHERE conversation_id = $1 AND idempotency_key = $2",
        )
        .bind(conversation)
        .bind(&new.key)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((id, earlier)) = earlier {
            if earlier != hash {
                return Err(ConversationError::KeyReused);
            }
            return Ok((self.message(conn, scope, id).await?, Vec::new()));
        }
        let (channel, _) = self.working(&held)?;
        new.draft
            .check(channel.limits)
            .map_err(ConversationError::InvalidDraft)?;
        let (author, author_id) = match new.writer {
            Writer::Person(person) => (Author::Person, Some(person)),
            Writer::Ai => (Author::Ai, None),
        };
        may_write(channel, &held, author, new.draft.template().is_some())?;
        let reply_to = match new.reply_to {
            Some(message) => Some(quotable(conn, conversation, message).await?),
            None => None,
        };
        let id = new_id();
        let files: Vec<_> = new.draft.file().into_iter().collect();
        let shown = preview(new.draft.words(), files.len());
        sqlx::query(
            "INSERT INTO conversations.messages
                    (id, scope_id, conversation_id, direction, author, author_id, text, attachments, template,
                     buttons, reply_to_external_id, status, sent_at, origin, idempotency_key, request_hash,
                     send_key, due_at, remind_at, waiting_since, queued_at)
             VALUES ($1, $2, $3, 'out', $4, $5, $6, $7, $8, $9, $10, 'pending', $11, $12, $13, $14, $15,
                     $11, $11 + interval '1 minute', $11, $11)",
        )
        .bind(id)
        .bind(scope.as_uuid())
        .bind(conversation)
        .bind(author)
        .bind(author_id)
        .bind(new.draft.words())
        .bind(Json(&files))
        .bind(new.draft.template().map(Json))
        .bind(Json(new.draft.buttons()))
        .bind(reply_to)
        .bind(held.now)
        .bind(origin)
        .bind(&new.key)
        .bind(hash.as_slice())
        .bind(new_id())
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE conversations.conversations
                SET last_message_at = GREATEST(last_message_at, $2), last_message_preview = $3,
                    last_message_direction = 'out', unread_count = 0, updated_at = now()
              WHERE id = $1",
        )
        .bind(conversation)
        .bind(held.now)
        .bind(shown)
        .execute(&mut *conn)
        .await?;
        self.contacts
            .touch_activity(conn, scope, held.contact_id, held.now)
            .await?;
        enqueue(&mut *conn, deliver_job(id)).await?;
        let changes = vec![
            Change::MessageCreated(id),
            Change::ConversationUpdated(conversation),
        ];
        Ok((self.message(conn, scope, id).await?, changes))
    }

    /// Sends a message that failed once more. One that failed as [`Failure::Unconfirmed`] counts as sent when an event
    /// told of a message with the same words and kinds of files, from the time of the attempts. No copy is recognised of
    /// a message without words, or while another one with the same words is on its way. So if the provider can neither
    /// look for a message nor drop a second copy, this one can arrive twice: somebody should look at the chat before.
    ///
    /// # Errors
    ///
    /// [`ConversationError::MessageNotFound`], [`ConversationError::NotRetryable`], [`ConversationError::CannotSend`]
    /// or a database error.
    pub async fn retry(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        message: Uuid,
    ) -> Result<(Message, Vec<Change>), ConversationError> {
        let (held, own) = hold_message(conn, scope, message).await?;
        let failed = own.status == MessageStatus::Failed && own.action.is_none();
        if !failed || !own.written_here || own.deleted {
            return Err(ConversationError::NotRetryable);
        }
        let (channel, adapter) = self.working(&held)?;
        let doubtful = own.unclear && !own.linked;
        // A provider that can look for it knows better than a comparison of words.
        let compare = doubtful && adapter.after_unclear() != AfterUnclear::LookUp;
        if compare && let Some(copy) = arrived(conn, message).await? {
            let changes = settle(conn, held.id, message, Some(&copy)).await?;
            return Ok((self.message(conn, scope, message).await?, changes));
        }
        // With the old key the platform is asked for the earlier copy, or drops this one. For a message that certainly
        // did not arrive the old key could bring back the old answer.
        let doubtful = doubtful && adapter.after_unclear() != AfterUnclear::GiveUp;
        // To look for it is always allowed. What follows from that is decided then.
        if !doubtful || adapter.after_unclear() != AfterUnclear::LookUp {
            may_write(channel, &held, own.author, own.template)?;
        }
        sqlx::query(
            "UPDATE conversations.messages
                SET status = 'pending', failure = NULL, failure_text = NULL, attempts = 0, unclear = $2,
                    send_key = CASE WHEN $2 THEN send_key ELSE $3 END,
                    queued_at = CASE WHEN $2 THEN queued_at ELSE $4 END,
                    former_ids = CASE WHEN $2 OR external_id IS NULL THEN former_ids
                                      ELSE array_append(former_ids, external_id) END,
                    external_id = CASE WHEN $2 THEN external_id END, waiting_since = $4,
                    due_at = $4, remind_at = $4 + interval '1 minute'
              WHERE id = $1",
        )
        .bind(message)
        .bind(doubtful)
        .bind(new_id())
        .bind(held.now)
        .execute(&mut *conn)
        .await?;
        self.queued(conn, scope, message).await
    }

    /// Changes the text of a sent message, or the words under its file. The message keeps the old ones until the
    /// platform has the new ones.
    ///
    /// # Errors
    ///
    /// [`ConversationError::MessageNotFound`], [`ConversationError::EditNotAllowed`],
    /// [`ConversationError::InvalidDraft`], [`ConversationError::CannotSend`] or a database error.
    pub async fn edit(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        message: Uuid,
        text: &str,
    ) -> Result<(Message, Vec<Change>), ConversationError> {
        let (held, own) = hold_message(conn, scope, message).await?;
        let (channel, adapter) = self.working(&held)?;
        let rules = adapter.action_rules();
        if let Some(why) = action_refusal(Action::Edit, rules, own.sent(held.now)) {
            return Err(ConversationError::EditNotAllowed(why));
        }
        let TextLimits {
            text: long,
            caption,
        } = channel.limits;
        let limits = TextLimits {
            text: if own.files > 0 { caption } else { long },
            caption,
        };
        Draft::text(text)
            .check(limits)
            .map_err(ConversationError::InvalidDraft)?;
        if own.text.as_deref() == Some(text) {
            return Ok((self.message(conn, scope, message).await?, Vec::new()));
        }
        self.act(conn, scope, message, Action::Edit, Some(text), held.now)
            .await
    }

    /// Takes a sent message back.
    ///
    /// # Errors
    ///
    /// [`ConversationError::MessageNotFound`], [`ConversationError::DeleteNotAllowed`],
    /// [`ConversationError::CannotSend`] or a database error.
    pub async fn delete(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        message: Uuid,
    ) -> Result<(Message, Vec<Change>), ConversationError> {
        let (held, own) = hold_message(conn, scope, message).await?;
        let (_, adapter) = self.working(&held)?;
        let rules = adapter.action_rules();
        if let Some(why) = action_refusal(Action::Delete, rules, own.sent(held.now)) {
            return Err(ConversationError::DeleteNotAllowed(why));
        }
        self.act(conn, scope, message, Action::Delete, None, held.now)
            .await
    }

    async fn act(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        message: Uuid,
        action: Action,
        text: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<(Message, Vec<Change>), ConversationError> {
        sqlx::query(
            "UPDATE conversations.messages
                SET action = $2, action_text = $3, failure = NULL, failure_text = NULL, attempts = 0,
                    waiting_since = $4, due_at = $4, remind_at = $4 + interval '1 minute'
              WHERE id = $1",
        )
        .bind(message)
        .bind(action)
        .bind(text)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        self.queued(conn, scope, message).await
    }

    async fn queued(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        message: Uuid,
    ) -> Result<(Message, Vec<Change>), ConversationError> {
        enqueue(&mut *conn, deliver_job(message)).await?;
        let changes = vec![Change::MessageUpdated(message)];
        Ok((self.message(conn, scope, message).await?, changes))
    }

    /// The channel of an account and its adapter, while the account works.
    fn working(&self, held: &Held) -> Result<(&Channel, &dyn ChannelProvider), ConversationError> {
        if held.account_status != AccountStatus::Active {
            return Err(ConversationError::CannotSend(Failure::AccountDisconnected));
        }
        self.sender(&held.channel, &held.provider)
            .ok_or(ConversationError::CannotSend(Failure::ChannelNotConfigured))
    }
}

impl Own {
    fn sent(&self, now: DateTime<Utc>) -> Sent {
        Sent {
            direction: self.direction,
            status: self.status,
            linked: self.linked,
            deleted: self.deleted,
            template: self.template,
            busy: self.action.is_some(),
            // Less than nothing when the clock of the platform is ahead.
            age: (now - self.sent_at).to_std().unwrap_or(Duration::ZERO),
        }
    }
}

/// A job that looks what is to be done for a message.
pub(crate) fn deliver_job(message: Uuid) -> Job {
    Job::new(DELIVER_JOB, message.to_string().into()).coalesce(format!("{DELIVER_JOB}:{message}"))
}

fn may_write(
    channel: &Channel,
    held: &Held,
    author: Author,
    template: bool,
) -> Result<(), ConversationError> {
    let window = channel.window.at(held.last_inbound_at, held.now);
    match refusal(window.state, author == Author::Person, template) {
        Some(why) => Err(ConversationError::CannotSend(why)),
        None => Ok(()),
    }
}

/// Locks a conversation. Whoever changes messages does this first.
async fn hold(
    conn: &mut PgConnection,
    scope: ScopeId,
    conversation: Uuid,
) -> Result<Held, ConversationError> {
    sqlx::query_as(
        "SELECT c.id, c.contact_id, c.last_inbound_at, a.channel, a.provider, a.status AS account_status,
                clock_timestamp() AS now
           FROM conversations.conversations c
           JOIN conversations.channel_accounts a ON a.id = c.account_id
          WHERE c.id = $1 AND c.scope_id = $2 FOR UPDATE OF c",
    )
    .bind(conversation)
    .bind(scope.as_uuid())
    .fetch_optional(conn)
    .await?
    .ok_or(ConversationError::ConversationNotFound)
}

async fn hold_message(
    conn: &mut PgConnection,
    scope: ScopeId,
    message: Uuid,
) -> Result<(Held, Own), ConversationError> {
    let conversation = sqlx::query_scalar(
        "SELECT conversation_id FROM conversations.messages WHERE id = $1 AND scope_id = $2",
    )
    .bind(message)
    .bind(scope.as_uuid())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(ConversationError::MessageNotFound)?;
    let held = hold(conn, scope, conversation).await?;
    let own = sqlx::query_as(
        "SELECT direction, author, status, text, jsonb_array_length(attachments) AS files,
                template IS NOT NULL AS template, external_id IS NOT NULL AS linked,
                idempotency_key IS NOT NULL AS written_here, deleted_at IS NOT NULL AS deleted, action,
                unclear, sent_at
           FROM conversations.messages WHERE id = $1 FOR UPDATE",
    )
    .bind(message)
    .fetch_optional(conn)
    .await?
    .ok_or(ConversationError::MessageNotFound)?;
    Ok((held, own))
}

/// The id on the platform of a message to answer.
async fn quotable(
    conn: &mut PgConnection,
    conversation: Uuid,
    message: Uuid,
) -> Result<String, ConversationError> {
    let (external_id, deleted): (Option<String>, bool) = sqlx::query_as(
        "SELECT external_id, deleted_at IS NOT NULL FROM conversations.messages
          WHERE id = $1 AND conversation_id = $2",
    )
    .bind(message)
    .bind(conversation)
    .fetch_optional(conn)
    .await?
    .ok_or(ConversationError::ReplyTargetNotFound)?;
    external_id
        .filter(|_| !deleted)
        .ok_or(ConversationError::ReplyNotAllowed)
}
