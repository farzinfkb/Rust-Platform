//! What happened on a channel, in words that all of them share. The adapter of a platform makes these.
//!
//! Texts, names and addresses are cut or left out where they are longer than what is kept (`MAX_TEXT_CHARS` and its
//! neighbours in `core`), and an id that cannot be stored is an error.

use std::fmt;

use chrono::{DateTime, Utc};
use kit_db::Uuid;

use crate::core::{Attachment, Direction, MessageStatus};

/// The account that an event is for.
#[derive(Clone, PartialEq, Eq)]
pub enum AccountRef {
    /// By the id it has here.
    Id(Uuid),
    /// By what the platform calls it.
    External {
        /// Who delivers for it.
        provider: String,
        /// Its id there.
        external_id: String,
    },
}

/// Without the id on the platform, which can be a phone number.
impl fmt::Debug for AccountRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => write!(f, "Id({id})"),
            Self::External { provider, .. } => write!(f, "External({provider})"),
        }
    }
}

/// Something that happened on a channel.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Event {
    /// Somebody wrote, or we did in an app of the platform.
    Message(MessageEvent),
    /// News of a message of ours.
    Status(StatusEvent),
    /// A text was changed.
    Edited(EditEvent),
    /// A message was taken back.
    Deleted(DeleteEvent),
    /// Somebody commented on a post, or we answered in an app of the platform.
    Comment(CommentEvent),
}

/// Somebody at the other side.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Participant {
    /// Their id on the platform, as this account sees it.
    pub external_id: String,
    /// The name they show.
    pub name: Option<String>,
    /// Their user name.
    pub username: Option<String>,
    /// Their picture.
    pub avatar_url: Option<String>,
    /// Their phone number. Only where the platform vouches for it: it can join them to a contact that is there.
    pub phone: Option<String>,
}

impl Participant {
    /// Somebody of whom only the id is known.
    #[must_use]
    pub fn new(external_id: impl Into<String>) -> Self {
        Self {
            external_id: external_id.into(),
            name: None,
            username: None,
            avatar_url: None,
            phone: None,
        }
    }
}

/// Redacted.
impl fmt::Debug for Participant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Participant").finish_non_exhaustive()
    }
}

/// A message in a conversation with one person. Those of groups do not belong here.
#[derive(Clone)]
#[non_exhaustive]
pub struct MessageEvent {
    /// The account.
    pub account: AccountRef,
    /// The id of the conversation on the platform.
    pub conversation: String,
    /// The other side. `None` when the platform does not name it, as for some copies of what we wrote; then the
    /// conversation has to be there.
    pub participant: Option<Participant>,
    /// The id of the message on the platform.
    pub external_id: String,
    /// From whom it is.
    pub direction: Direction,
    /// Its words.
    pub text: Option<String>,
    /// What hangs on it.
    pub attachments: Vec<Attachment>,
    /// When it was written, by the clock of the platform. A time ahead of the database counts as now.
    pub sent_at: DateTime<Utc>,
    /// The id of the message it answers.
    pub reply_to: Option<String>,
}

impl MessageEvent {
    /// One without words, files and a name of the other side: set what there is.
    #[must_use]
    pub fn new(
        account: AccountRef,
        conversation: impl Into<String>,
        external_id: impl Into<String>,
        direction: Direction,
        sent_at: DateTime<Utc>,
    ) -> Self {
        Self {
            account,
            conversation: conversation.into(),
            participant: None,
            external_id: external_id.into(),
            direction,
            text: None,
            attachments: Vec::new(),
            sent_at,
            reply_to: None,
        }
    }
}

/// Redacted: sizes only.
impl fmt::Debug for MessageEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MessageEvent")
            .field("account", &self.account)
            .field("direction", &self.direction)
            .field("text_bytes", &self.text.as_ref().map(String::len))
            .field("attachments", &self.attachments.len())
            .field("sent_at", &self.sent_at)
            .finish_non_exhaustive()
    }
}

/// How far a message came.
#[derive(Clone)]
#[non_exhaustive]
pub struct StatusEvent {
    /// The account.
    pub account: AccountRef,
    /// The id of the conversation on the platform.
    pub conversation: String,
    /// The id of the message on the platform.
    pub external_id: String,
    /// The news.
    pub status: MessageStatus,
    /// Why it failed, in the words of the platform.
    pub error: Option<String>,
}

impl StatusEvent {
    /// News without a reason.
    #[must_use]
    pub fn new(
        account: AccountRef,
        conversation: impl Into<String>,
        external_id: impl Into<String>,
        status: MessageStatus,
    ) -> Self {
        Self {
            account,
            conversation: conversation.into(),
            external_id: external_id.into(),
            status,
            error: None,
        }
    }
}

/// Redacted: the platform can quote the message or its receiver.
impl fmt::Debug for StatusEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StatusEvent")
            .field("account", &self.account)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// Who changed a message. We may change only what we wrote, and the contact only what they wrote; everything else is
/// dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangedBy {
    /// Whoever wrote it: the platform lets nobody else.
    Author,
    /// We did, in an app of the platform.
    Us,
    /// The contact did.
    Contact,
}

/// A text was changed.
#[derive(Clone)]
#[non_exhaustive]
pub struct EditEvent {
    /// The account.
    pub account: AccountRef,
    /// The id of the conversation on the platform.
    pub conversation: String,
    /// The id of the message on the platform.
    pub external_id: String,
    /// The new text.
    pub text: Option<String>,
    /// When.
    pub at: DateTime<Utc>,
    /// By whom.
    pub by: ChangedBy,
}

impl EditEvent {
    /// A change by the [author](ChangedBy::Author).
    #[must_use]
    pub fn new(
        account: AccountRef,
        conversation: impl Into<String>,
        external_id: impl Into<String>,
        text: Option<String>,
        at: DateTime<Utc>,
    ) -> Self {
        Self {
            account,
            conversation: conversation.into(),
            external_id: external_id.into(),
            text,
            at,
            by: ChangedBy::Author,
        }
    }
}

/// Redacted.
impl fmt::Debug for EditEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EditEvent")
            .field("account", &self.account)
            .field("by", &self.by)
            .field("at", &self.at)
            .finish_non_exhaustive()
    }
}

/// A message was taken back.
#[derive(Clone)]
#[non_exhaustive]
pub struct DeleteEvent {
    /// The account.
    pub account: AccountRef,
    /// The id of the conversation on the platform.
    pub conversation: String,
    /// The id of the message on the platform.
    pub external_id: String,
    /// When.
    pub at: DateTime<Utc>,
    /// By whom.
    pub by: ChangedBy,
}

impl DeleteEvent {
    /// Taken back by the [author](ChangedBy::Author).
    #[must_use]
    pub fn new(
        account: AccountRef,
        conversation: impl Into<String>,
        external_id: impl Into<String>,
        at: DateTime<Utc>,
    ) -> Self {
        Self {
            account,
            conversation: conversation.into(),
            external_id: external_id.into(),
            at,
            by: ChangedBy::Author,
        }
    }
}

/// Without the ids of the platform, which can be a phone number.
impl fmt::Debug for DeleteEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeleteEvent")
            .field("account", &self.account)
            .field("by", &self.by)
            .field("at", &self.at)
            .finish_non_exhaustive()
    }
}

/// The post under which a comment stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Post {
    /// Its id on the platform.
    pub external_id: String,
    /// Its text.
    pub text: Option<String>,
    /// Its picture.
    pub image_url: Option<String>,
    /// Its address.
    pub url: Option<String>,
}

impl Post {
    /// One of which only the id is known.
    #[must_use]
    pub fn new(external_id: impl Into<String>) -> Self {
        Self {
            external_id: external_id.into(),
            ..Self::default()
        }
    }
}

/// A comment under a post.
#[derive(Clone)]
#[non_exhaustive]
pub struct CommentEvent {
    /// The account.
    pub account: AccountRef,
    /// The id of the comment on the platform.
    pub external_id: String,
    /// The id of the comment it answers. That one has to be there: until then the event is
    /// [not ready](crate::ConversationError::NotReady). When it never comes, because it is older than the connection of
    /// the account, apply the event with `None`: a comment of a contact then starts a thread, and one of ours is left
    /// out.
    pub parent: Option<String>,
    /// The post.
    pub post: Post,
    /// Who wrote it; `None` when we did.
    pub author: Option<Participant>,
    /// Its words.
    pub text: String,
    /// When it was written, by the clock of the platform.
    pub at: DateTime<Utc>,
}

impl CommentEvent {
    /// One of ours on the post itself: set the author and what it answers.
    #[must_use]
    pub fn new(
        account: AccountRef,
        external_id: impl Into<String>,
        post: Post,
        text: impl Into<String>,
        at: DateTime<Utc>,
    ) -> Self {
        Self {
            account,
            external_id: external_id.into(),
            parent: None,
            post,
            author: None,
            text: text.into(),
            at,
        }
    }
}

/// Redacted: sizes only.
impl fmt::Debug for CommentEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommentEvent")
            .field("account", &self.account)
            .field("own", &self.author.is_none())
            .field("text_bytes", &self.text.len())
            .field("at", &self.at)
            .finish_non_exhaustive()
    }
}

/// How an event came here. It decides what an account that was turned off still takes in, and what counts as news.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Arrival {
    /// The platform told us at this time, and can be asked for it later. A paused account takes in what came before
    /// the pause.
    Told(DateTime<Utc>),
    /// The platform handed it over and will not do so again. A paused account takes it in.
    HandedOver,
    /// It was read from the history. It does not count as unread and its conversation is new only as a closed one,
    /// except for what was written after `news_after`: that is what an event should have told us.
    History {
        /// The end of what is only history, if there is one.
        news_after: Option<DateTime<Utc>>,
    },
}

/// Something that is different now, by id, for the application to announce after the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Change {
    /// A conversation is new or different.
    ConversationUpdated(Uuid),
    /// A message is new.
    MessageCreated(Uuid),
    /// A message is different.
    MessageUpdated(Uuid),
    /// A message is gone: it was a copy of another one.
    MessageRemoved(Uuid),
    /// A comment is new.
    CommentCreated(Uuid),
    /// A comment, or what stands under it, is different.
    CommentUpdated(Uuid),
}
