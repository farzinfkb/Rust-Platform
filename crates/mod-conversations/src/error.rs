use std::fmt;

use kit_db::Redacted;
use ports::PortError;

use crate::core::{ActionRefusal, DraftProblem, Failure};

/// Why something was refused, or failed. After an error the caller rolls its transaction back.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum ConversationError {
    /// The workspace has no such account.
    #[error("no such account")]
    AccountNotFound,
    /// Another workspace receives the messages of the account, or this one does for another channel.
    #[error("the account is connected elsewhere")]
    AccountTaken,
    /// The workspace has no such conversation.
    #[error("no such conversation")]
    ConversationNotFound,
    /// The workspace has no such message.
    #[error("no such message")]
    MessageNotFound,
    /// The workspace has no such comment.
    #[error("no such comment")]
    CommentNotFound,
    /// An id, a name or a key is empty, too long or has a character that cannot be stored.
    #[error("invalid {0}")]
    InvalidField(&'static str),
    /// The message cannot be sent like this.
    #[error("invalid message: {0:?}")]
    InvalidDraft(DraftProblem),
    /// The key was used for another message.
    #[error("the idempotency key was used for another message")]
    KeyReused,
    /// The message to answer is not in the conversation.
    #[error("the message to answer is not in the conversation")]
    ReplyTargetNotFound,
    /// The message to answer never reached the platform.
    #[error("the message cannot be answered")]
    ReplyNotAllowed,
    /// It cannot be sent now.
    #[error("cannot be sent: {}", .0.as_str())]
    CannotSend(Failure),
    /// Only what failed is sent again.
    #[error("only a failed message can be sent again")]
    NotRetryable,
    /// The text cannot be changed.
    #[error("cannot be edited: {}", .0.as_str())]
    EditNotAllowed(ActionRefusal),
    /// The message cannot be taken back.
    #[error("cannot be deleted: {}", .0.as_str())]
    DeleteNotAllowed(ActionRefusal),
    /// The event is about something that is not stored yet. The events of a platform come in any order: apply it again
    /// a little later.
    #[error("not ready: {0} is not stored yet")]
    NotReady(&'static str),
    /// Another module failed.
    #[error("{0}")]
    Port(PortError),
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The name for clients and the text, never what the server of the database said.
impl fmt::Debug for ConversationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ConversationError({}: {self})", self.code().1)
    }
}

impl From<PortError> for ConversationError {
    fn from(error: PortError) -> Self {
        Self::Port(error)
    }
}

impl From<sqlx::Error> for ConversationError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl ConversationError {
    /// A stable name for clients and the HTTP status that goes with it.
    #[must_use]
    pub fn code(&self) -> (u16, &'static str) {
        match self {
            Self::AccountNotFound => (404, "account_not_found"),
            Self::AccountTaken => (409, "account_taken"),
            Self::ConversationNotFound => (404, "conversation_not_found"),
            Self::MessageNotFound => (404, "message_not_found"),
            Self::CommentNotFound => (404, "comment_not_found"),
            Self::InvalidField(_) => (422, "field_invalid"),
            Self::InvalidDraft(DraftProblem::Empty) => (422, "message_empty"),
            Self::InvalidDraft(DraftProblem::TooLong) => (422, "text_too_long"),
            Self::InvalidDraft(DraftProblem::Unreadable) => (422, "message_unreadable"),
            Self::KeyReused => (422, "idempotency_key_reused"),
            Self::ReplyTargetNotFound => (404, "reply_target_not_found"),
            Self::ReplyNotAllowed => (409, "reply_not_allowed"),
            Self::CannotSend(why) => (409, why.as_str()),
            Self::NotRetryable => (409, "not_retryable"),
            Self::EditNotAllowed(_) => (409, "edit_not_allowed"),
            Self::DeleteNotAllowed(_) => (409, "delete_not_allowed"),
            Self::NotReady(_) => (409, "not_ready"),
            Self::Port(_) | Self::Db(_) => (500, "internal"),
        }
    }
}
