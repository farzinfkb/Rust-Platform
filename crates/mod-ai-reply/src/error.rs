use std::fmt;

use kit_db::Redacted;
use ports::PortError;

/// Why something was refused, or failed. After an error the caller rolls its transaction back.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum ReplyError {
    /// The draft is not what the person saw any more. They have to look again.
    #[error("the draft has changed")]
    DraftChanged,
    /// A list has too many entries.
    #[error("invalid {0}")]
    InvalidField(&'static str),
    /// The application could not do it.
    #[error("application: {0}")]
    App(PortError),
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The name for clients and the text, never what the server of the database said.
impl fmt::Debug for ReplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ReplyError({}: {self})", self.code().1)
    }
}

impl From<sqlx::Error> for ReplyError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl ReplyError {
    /// A stable name for clients and the HTTP status that goes with it.
    #[must_use]
    pub fn code(&self) -> (u16, &'static str) {
        match self {
            Self::DraftChanged => (409, "draft_changed"),
            Self::InvalidField(_) => (422, "field_invalid"),
            Self::App(_) | Self::Db(_) => (500, "internal"),
        }
    }
}
