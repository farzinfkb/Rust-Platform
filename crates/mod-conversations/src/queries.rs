//! What an inbox shows.

use std::fmt;

use chrono::{DateTime, Utc};
use kit_db::{Uuid, like};
use kit_tenant::ScopeId;
use sqlx::{PgConnection, Postgres, QueryBuilder};

use crate::core::{
    AccountStatus, Action, Attachment, Author, Button, ConversationStatus, Cursor, Direction,
    Failure, MessageStatus, Priority, SortTime, TemplateRef, Window,
};
use crate::event::Change;
use crate::{ConversationError, Conversations};

/// Most rows of a page.
pub const MAX_PAGE: u32 = 100;
/// Most contacts that a search looks at.
pub const MAX_SEARCH_CONTACTS: usize = 1000;
/// Most characters of a search that count.
const MAX_SEARCH_CHARS: usize = 200;

/// A part of a list.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Page<T> {
    /// The rows.
    pub items: Vec<T>,
    /// Where the next part begins, if there is one.
    pub next: Option<Cursor>,
}

impl<T> Page<T> {
    /// From rows of which one more than `limit` was asked for.
    pub(crate) fn cut(mut items: Vec<T>, limit: i64, cursor: impl FnOnce(&T) -> Cursor) -> Self {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let more = items.len() > limit;
        items.truncate(limit);
        let next = items.last().filter(|_| more).map(cursor);
        Self { items, next }
    }
}

pub(crate) fn page_size(limit: u32) -> i64 {
    limit.clamp(1, MAX_PAGE).into()
}

/// A conversation, as it is read.
#[derive(Clone, sqlx::FromRow)]
#[non_exhaustive]
pub struct Conversation {
    /// Its id.
    pub id: Uuid,
    /// The account it runs over.
    pub account_id: Uuid,
    /// The channel of the account.
    pub channel: String,
    /// Who delivers for the account.
    pub provider: String,
    /// Whether the account works.
    pub account_status: AccountStatus,
    /// Its id on the platform.
    pub external_id: String,
    /// The contact.
    pub contact_id: Uuid,
    /// The name that the contact shows on this channel.
    pub display_name: Option<String>,
    /// Their user name there.
    pub username: Option<String>,
    /// Their picture there.
    pub avatar_url: Option<String>,
    /// Whether somebody still has to look after it.
    pub status: ConversationStatus,
    /// Who does.
    pub assigned_to: Option<Uuid>,
    /// How soon it wants an answer.
    pub priority: Priority,
    /// Messages of the contact that nobody has seen.
    pub unread_count: i32,
    /// When the last message was written.
    pub last_message_at: Option<DateTime<Utc>>,
    /// The start of it.
    pub last_message_preview: Option<String>,
    /// From whom it is.
    pub last_message_direction: Option<Direction>,
    /// When the contact last wrote.
    pub last_inbound_at: Option<DateTime<Utc>>,
    /// When it was read, by the clock of the database.
    pub read_at: DateTime<Utc>,
}

/// Without names and texts.
impl fmt::Debug for Conversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Conversation")
            .field("id", &self.id)
            .field("channel", &self.channel)
            .field("status", &self.status)
            .field("unread_count", &self.unread_count)
            .finish_non_exhaustive()
    }
}

/// A message, as it is read.
#[derive(Clone, sqlx::FromRow)]
#[non_exhaustive]
pub struct Message {
    /// Its id.
    pub id: Uuid,
    /// Its conversation.
    pub conversation_id: Uuid,
    /// From whom it is.
    pub direction: Direction,
    /// What kind of author it has.
    pub author: Author,
    /// Who wrote it, if that happened here.
    pub author_id: Option<Uuid>,
    /// Its words. They stay when it is taken back: whether to show them is up to the application.
    pub text: Option<String>,
    /// What hangs on it.
    #[sqlx(json)]
    pub attachments: Vec<Attachment>,
    /// The template it was made from.
    #[sqlx(json(nullable))]
    pub template: Option<TemplateRef>,
    /// Its buttons.
    #[sqlx(json)]
    pub buttons: Vec<Button>,
    /// Its id on the platform.
    pub external_id: Option<String>,
    /// The id on the platform of the message it answers.
    pub reply_to_external_id: Option<String>,
    /// How far it came.
    pub status: MessageStatus,
    /// Why it failed; for one that did not, why the last change of it did not happen.
    pub failure: Option<Failure>,
    /// The same in the words of the platform.
    pub failure_text: Option<String>,
    /// When it was written.
    pub sent_at: DateTime<Utc>,
    /// When its text was last changed.
    pub edited_at: Option<DateTime<Utc>>,
    /// When it was taken back.
    pub deleted_at: Option<DateTime<Utc>>,
    /// What the application noted about its origin.
    pub origin: Option<serde_json::Value>,
    /// A change that is under way.
    pub action: Option<Action>,
}

/// Without texts.
impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Message")
            .field("id", &self.id)
            .field("direction", &self.direction)
            .field("status", &self.status)
            .field("failure", &self.failure)
            .field("action", &self.action)
            .field("sent_at", &self.sent_at)
            .finish_non_exhaustive()
    }
}

/// Who looks after a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Assignee {
    /// Nobody yet.
    Nobody,
    /// This person.
    Person(Uuid),
}

/// A text to look for.
#[derive(Clone, Default)]
pub struct Search {
    /// What the last message has to contain.
    pub text: String,
    /// Contacts whose conversations fit as well: those with such a name, which this module does not know. The first
    /// [`MAX_SEARCH_CONTACTS`] count.
    pub contacts: Vec<Uuid>,
}

/// Without the text, which can be a name.
impl fmt::Debug for Search {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Search")
            .field("contacts", &self.contacts.len())
            .finish_non_exhaustive()
    }
}

/// Which conversations a list has. The default is all; a list of values means any of them, and an empty one all.
#[derive(Debug, Clone, Default)]
pub struct ConversationFilter {
    /// On these channels.
    pub channels: Vec<String>,
    /// In these states.
    pub statuses: Vec<ConversationStatus>,
    /// Looked after by these.
    pub assigned: Vec<Assignee>,
    /// Of these priorities.
    pub priorities: Vec<Priority>,
    /// With something new.
    pub unread: bool,
    /// That have a message.
    pub with_messages: bool,
    /// Of this contact.
    pub contact: Option<Uuid>,
    /// Not this one, for the others of a contact.
    pub except: Option<Uuid>,
    /// That fit a search.
    pub search: Option<Search>,
}

/// In which order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Ordering {
    /// The latest message first, and before those the conversations that have none.
    #[default]
    Recent,
    /// By priority, and then as above.
    Priority,
}

/// What to change of a conversation. `None` keeps it.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConversationPatch {
    /// Whether somebody still has to look after it.
    pub status: Option<ConversationStatus>,
    /// Who does.
    pub assignee: Option<Assignee>,
    /// How soon it wants an answer.
    pub priority: Option<Priority>,
}

macro_rules! conversation_columns {
    () => {
        "SELECT c.id, c.account_id, a.channel, a.provider, a.status AS account_status, c.external_id,
                c.contact_id, i.display_name, i.username, i.avatar_url, c.status, c.assigned_to, c.priority,
                c.unread_count, c.last_message_at, c.last_message_preview, c.last_message_direction,
                c.last_inbound_at, clock_timestamp() AS read_at
           FROM conversations.conversations c
           JOIN conversations.channel_accounts a ON a.id = c.account_id
           LEFT JOIN conversations.identities i ON i.id = c.identity_id "
    };
}

macro_rules! message_columns {
    () => {
        "SELECT id, conversation_id, direction, author, author_id, text, attachments, template, buttons,
                external_id, reply_to_external_id, status, failure, failure_text, sent_at, edited_at,
                deleted_at, origin, action
           FROM conversations.messages "
    };
}

impl Conversations {
    /// The conversations of a workspace. `limit` is at most [`MAX_PAGE`].
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn list_conversations(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        filter: &ConversationFilter,
        ordering: Ordering,
        cursor: Option<&Cursor>,
        limit: u32,
    ) -> Result<Page<Conversation>, ConversationError> {
        let limit = page_size(limit);
        let mut query = QueryBuilder::<Postgres>::new(conversation_columns!());
        query.push("WHERE c.scope_id = ").push_bind(scope.as_uuid());
        narrow(&mut query, filter);
        let ranked = ordering == Ordering::Priority;
        // One of the other list has no place in this one.
        if let Some(cursor) = cursor.filter(|c| c.rank.is_some() == ranked) {
            match cursor.rank {
                Some(rank) => query
                    .push(" AND (c.urgency, c.sort_at, c.id) < (")
                    .push_bind(rank)
                    .push(", "),
                None => query.push(" AND (c.sort_at, c.id) < ("),
            };
            query
                .push_bind(cursor.at.as_sql().to_owned())
                .push("::timestamptz, ")
                .push_bind(cursor.id)
                .push(")");
        }
        query
            .push(if ranked {
                " ORDER BY c.urgency DESC, c.sort_at DESC, c.id DESC LIMIT "
            } else {
                " ORDER BY c.sort_at DESC, c.id DESC LIMIT "
            })
            .push_bind(limit + 1);
        let rows: Vec<Conversation> = query.build_query_as().fetch_all(conn).await?;
        Ok(Page::cut(rows, limit, |row| Cursor {
            rank: ranked.then(|| row.priority.urgency()),
            at: SortTime::new(row.last_message_at),
            id: row.id,
        }))
    }

    /// One conversation.
    ///
    /// # Errors
    ///
    /// [`ConversationError::ConversationNotFound`] or a database error.
    pub async fn conversation(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        conversation: Uuid,
    ) -> Result<Conversation, ConversationError> {
        sqlx::query_as(concat!(
            conversation_columns!(),
            "WHERE c.id = $1 AND c.scope_id = $2"
        ))
        .bind(conversation)
        .bind(scope.as_uuid())
        .fetch_optional(conn)
        .await?
        .ok_or(ConversationError::ConversationNotFound)
    }

    /// What may be sent in a conversation, by what is known here.
    #[must_use]
    pub fn window(&self, conversation: &Conversation) -> Window {
        self.window_at(
            &conversation.channel,
            &conversation.provider,
            conversation.last_inbound_at,
            conversation.read_at,
        )
    }

    /// The latest messages of a conversation, or with a cursor those before it; in a page the oldest comes first. Empty
    /// for a conversation that the workspace does not have. `limit` is at most [`MAX_PAGE`].
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn list_messages(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        conversation: Uuid,
        cursor: Option<&Cursor>,
        limit: u32,
    ) -> Result<Page<Message>, ConversationError> {
        let limit = page_size(limit);
        let mut query = QueryBuilder::<Postgres>::new(message_columns!());
        query
            .push("WHERE conversation_id = ")
            .push_bind(conversation)
            .push(" AND scope_id = ")
            .push_bind(scope.as_uuid());
        if let Some(cursor) = cursor {
            query
                .push(" AND (sent_at, id) < (")
                .push_bind(cursor.at.as_sql().to_owned())
                .push("::timestamptz, ")
                .push_bind(cursor.id)
                .push(")");
        }
        query
            .push(" ORDER BY sent_at DESC, id DESC LIMIT ")
            .push_bind(limit + 1);
        let rows: Vec<Message> = query.build_query_as().fetch_all(conn).await?;
        let mut page = Page::cut(rows, limit, |row| Cursor {
            rank: None,
            at: SortTime::new(Some(row.sent_at)),
            id: row.id,
        });
        page.items.reverse();
        Ok(page)
    }

    /// One message.
    ///
    /// # Errors
    ///
    /// [`ConversationError::MessageNotFound`] or a database error.
    pub async fn message(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        message: Uuid,
    ) -> Result<Message, ConversationError> {
        sqlx::query_as(concat!(
            message_columns!(),
            "WHERE id = $1 AND scope_id = $2"
        ))
        .bind(message)
        .bind(scope.as_uuid())
        .fetch_optional(conn)
        .await?
        .ok_or(ConversationError::MessageNotFound)
    }

    /// Somebody has seen a conversation: all of it, or `up_to` a message of it, so that what came after it stays new.
    /// No changes when there was nothing new, or no such conversation or message.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn mark_read(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        conversation: Uuid,
        up_to: Option<Uuid>,
    ) -> Result<Vec<Change>, ConversationError> {
        let unread: Option<i32> = sqlx::query_scalar(
            "SELECT unread_count FROM conversations.conversations
              WHERE id = $1 AND scope_id = $2 AND unread_count > 0 FOR UPDATE",
        )
        .bind(conversation)
        .bind(scope.as_uuid())
        .fetch_optional(&mut *conn)
        .await?;
        let Some(unread) = unread else {
            return Ok(Vec::new());
        };
        let later: Option<i64> = match up_to {
            Some(message) => {
                sqlx::query_scalar(
                    "SELECT (SELECT count(*) FROM (
                                 SELECT FROM conversations.messages m
                                  WHERE m.conversation_id = $1 AND (m.sent_at, m.id) > (seen.sent_at, seen.id)
                                    AND m.direction = 'in'
                                  LIMIT $3) later)
                       FROM conversations.messages seen WHERE seen.id = $2 AND seen.conversation_id = $1",
                )
                .bind(conversation)
                .bind(message)
                .bind(i64::from(unread))
                .fetch_optional(&mut *conn)
                .await?
            }
            None => Some(0),
        };
        let done = sqlx::query(
            "UPDATE conversations.conversations SET unread_count = $2, updated_at = now()
              WHERE id = $1 AND unread_count > $2",
        )
        .bind(conversation)
        .bind(later)
        .execute(conn)
        .await?;
        let changed = done.rows_affected() > 0;
        Ok(changed
            .then_some(Change::ConversationUpdated(conversation))
            .into_iter()
            .collect())
    }

    /// Changes what the team decides about a conversation. Whether the assignee belongs to the workspace is up to the
    /// application.
    ///
    /// # Errors
    ///
    /// [`ConversationError::ConversationNotFound`] or a database error.
    pub async fn update_conversation(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        conversation: Uuid,
        patch: &ConversationPatch,
    ) -> Result<Vec<Change>, ConversationError> {
        let person = match patch.assignee {
            Some(Assignee::Person(person)) => Some(person),
            Some(Assignee::Nobody) | None => None,
        };
        let done = sqlx::query(
            "UPDATE conversations.conversations
                SET status = COALESCE($3, status), priority = COALESCE($4, priority),
                    assigned_to = CASE WHEN $5 THEN $6 ELSE assigned_to END, updated_at = now()
              WHERE id = $1 AND scope_id = $2",
        )
        .bind(conversation)
        .bind(scope.as_uuid())
        .bind(patch.status)
        .bind(patch.priority)
        .bind(patch.assignee.is_some())
        .bind(person)
        .execute(conn)
        .await?;
        if done.rows_affected() == 0 {
            return Err(ConversationError::ConversationNotFound);
        }
        Ok(vec![Change::ConversationUpdated(conversation)])
    }
}

/// Adds the conditions of a filter. Only those that are set, so that the database can plan for them.
fn narrow(query: &mut QueryBuilder<Postgres>, filter: &ConversationFilter) {
    if !filter.channels.is_empty() {
        query
            .push(" AND a.channel = ANY(")
            .push_bind(filter.channels.clone())
            .push(")");
    }
    match filter.statuses[..] {
        [] => {}
        // The index gives the order of the list for one of them only.
        [status] => {
            query.push(" AND c.status = ").push_bind(status);
        }
        _ => {
            query
                .push(" AND c.status = ANY(")
                .push_bind(filter.statuses.clone())
                .push(")");
        }
    }
    if !filter.priorities.is_empty() {
        query
            .push(" AND c.priority = ANY(")
            .push_bind(filter.priorities.clone())
            .push(")");
    }
    if !filter.assigned.is_empty() {
        let people: Vec<Uuid> = filter
            .assigned
            .iter()
            .filter_map(|assignee| match assignee {
                Assignee::Person(person) => Some(*person),
                Assignee::Nobody => None,
            })
            .collect();
        query
            .push(" AND (c.assigned_to = ANY(")
            .push_bind(people)
            .push(")");
        if filter.assigned.contains(&Assignee::Nobody) {
            query.push(" OR c.assigned_to IS NULL");
        }
        query.push(")");
    }
    if filter.unread {
        query.push(" AND c.unread_count > 0");
    }
    if filter.with_messages {
        query.push(" AND c.last_message_at IS NOT NULL");
    }
    if let Some(contact) = filter.contact {
        query.push(" AND c.contact_id = ").push_bind(contact);
    }
    if let Some(except) = filter.except {
        query.push(" AND c.id <> ").push_bind(except);
    }
    if let Some(search) = &filter.search {
        let text: String = crate::core::clean(search.text.trim())
            .chars()
            .take(MAX_SEARCH_CHARS)
            .collect();
        if !text.is_empty() {
            let contacts = search.contacts.iter().take(MAX_SEARCH_CONTACTS);
            let contacts: Vec<Uuid> = contacts.copied().collect();
            query
                .push(" AND (c.last_message_preview ILIKE ")
                .push_bind(like::contains(&text))
                .push(" OR c.contact_id = ANY(")
                .push_bind(contacts)
                .push("))");
        }
    }
}
