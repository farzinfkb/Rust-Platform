use std::fmt;

use kit_db::Redacted;
use ports::PortError;

use crate::core::FieldProblem;

/// Why something was refused, or failed. After an error the caller rolls its transaction back.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum ContactError {
    /// The workspace has no such contact.
    #[error("no such contact")]
    ContactNotFound,
    /// The workspace has no such tag.
    #[error("no such tag")]
    TagNotFound,
    /// The contact has no such note.
    #[error("no such note")]
    NoteNotFound,
    /// The workspace has no such event.
    #[error("no such event")]
    EventNotFound,
    /// The workspace has no such suggestion.
    #[error("no such suggestion")]
    SuggestionNotFound,
    /// The contact has no such identity.
    #[error("no such identity")]
    IdentityNotFound,
    /// A value is empty, too long or has a character that cannot be stored, or there is no such field.
    #[error("invalid {0}")]
    InvalidField(&'static str),
    /// Another tag has this name.
    #[error("another tag has this name")]
    NameTaken,
    /// Both contacts are the same one.
    #[error("both are the same contact")]
    SameContact,
    /// One of the contacts is never merged or split, for the reason that the application gave.
    #[error("protected: {0}")]
    Protected(String),
    /// A merge cannot choose like this.
    #[error("no such choice for {0}")]
    InvalidChoice(String),
    /// Two texts are too long together; the code of the rule.
    #[error("too long together: {0}")]
    TooLong(&'static str),
    /// Something else changed one of the contacts at the same time. The same call can work when it is made again.
    #[error("the contact was changed meanwhile")]
    Changed,
    /// The suggestion is about other contacts.
    #[error("the suggestion is about other contacts")]
    SuggestionMismatch,
    /// Only a merge can be undone.
    #[error("only a merge can be undone")]
    NotUndoable,
    /// The merge was undone already.
    #[error("the merge was undone already")]
    AlreadyUndone,
    /// The merge is too old.
    #[error("the merge is too old to be undone")]
    SnapshotExpired,
    /// The contact that stayed is gone: it was merged into another one, or deleted.
    #[error("the contact that stayed is gone")]
    SurvivorGone,
    /// The contact has no other identity.
    #[error("the contact has no other identity")]
    LastIdentity,
    /// A conversation is not of the contact and the account, or is known to be of another identity.
    #[error("a conversation cannot go along")]
    ConversationNotEligible,
    /// The other contact has another phone number.
    #[error("the other contact has another phone number")]
    PhoneConflict,
    /// Another module failed.
    #[error("{0}")]
    Port(PortError),
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The name for clients and the text, never what the server of the database said.
impl fmt::Debug for ContactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContactError({}: {self})", self.code().1)
    }
}

impl From<PortError> for ContactError {
    fn from(error: PortError) -> Self {
        Self::Port(error)
    }
}

/// A deadlock, and a contact that was deleted when something was about to refer to it, are [`ContactError::Changed`].
impl From<sqlx::Error> for ContactError {
    fn from(error: sqlx::Error) -> Self {
        let state = error.as_database_error().and_then(|e| e.code());
        match state.as_deref() {
            Some("40P01" | "23503") => Self::Changed,
            _ => Self::Db(error),
        }
    }
}

impl From<FieldProblem> for ContactError {
    fn from(problem: FieldProblem) -> Self {
        match problem {
            FieldProblem::Choice(field) => Self::InvalidChoice(field),
            FieldProblem::TooLong(code) => Self::TooLong(code),
        }
    }
}

/// For the calls that other modules make.
impl From<ContactError> for PortError {
    fn from(error: ContactError) -> Self {
        Self(error.to_string())
    }
}

impl ContactError {
    /// A stable name for clients and the HTTP status that goes with it.
    #[must_use]
    pub fn code(&self) -> (u16, &str) {
        match self {
            Self::ContactNotFound => (404, "contact_not_found"),
            Self::TagNotFound => (404, "tag_not_found"),
            Self::NoteNotFound => (404, "note_not_found"),
            Self::EventNotFound => (404, "event_not_found"),
            Self::SuggestionNotFound => (404, "suggestion_not_found"),
            Self::IdentityNotFound => (404, "identity_not_found"),
            Self::InvalidField(_) => (422, "field_invalid"),
            Self::NameTaken => (409, "name_taken"),
            Self::SameContact => (400, "same_contact"),
            Self::Protected(code) => (409, code),
            Self::InvalidChoice(_) => (422, "merge_choice_invalid"),
            Self::TooLong(code) => (422, code),
            Self::Changed => (409, "contact_changed"),
            Self::SuggestionMismatch => (409, "suggestion_mismatch"),
            Self::NotUndoable => (409, "not_undoable"),
            Self::AlreadyUndone => (409, "already_undone"),
            Self::SnapshotExpired => (409, "snapshot_expired"),
            Self::SurvivorGone => (409, "survivor_gone"),
            Self::LastIdentity => (400, "last_identity"),
            Self::ConversationNotEligible => (400, "conversation_not_eligible"),
            Self::PhoneConflict => (409, "phone_conflict"),
            Self::Port(_) | Self::Db(_) => (500, "internal"),
        }
    }
}
