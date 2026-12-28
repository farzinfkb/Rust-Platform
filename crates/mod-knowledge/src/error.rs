use std::fmt;

use kit_db::Redacted;
use ports::PortError;

/// Why something was refused, or failed. After an error the caller rolls its transaction back.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum KnowledgeError {
    /// A value is empty, out of range, or does not go with the others.
    #[error("invalid {0}")]
    InvalidField(&'static str),
    /// The workspace has no such entry.
    #[error("not found")]
    NotFound,
    /// Another playbook of the workspace has the name, letter forms and spaces aside.
    #[error("another playbook has this name")]
    NameTaken,
    /// One of the files does not exist.
    #[error("one of the files does not exist")]
    UnknownAsset,
    /// The workspace has as many as it may.
    #[error("too many entries")]
    TooMany,
    /// The new order does not have every entry once.
    #[error("list every entry exactly once")]
    OrderMismatch,
    /// The application could not tell whether the files exist.
    #[error("files: {0}")]
    Assets(PortError),
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The name for clients and the text, never what the server of the database said.
impl fmt::Debug for KnowledgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KnowledgeError({}: {self})", self.code().1)
    }
}

impl From<sqlx::Error> for KnowledgeError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl KnowledgeError {
    /// A stable name for clients and the HTTP status that goes with it.
    #[must_use]
    pub fn code(&self) -> (u16, &'static str) {
        match self {
            Self::InvalidField(_) => (422, "field_invalid"),
            Self::NotFound => (404, "not_found"),
            Self::NameTaken => (409, "playbook_name_taken"),
            Self::UnknownAsset => (400, "unknown_asset"),
            Self::TooMany => (409, "too_many_entries"),
            Self::OrderMismatch => (409, "order_mismatch"),
            Self::Assets(_) | Self::Db(_) => (500, "internal"),
        }
    }
}
