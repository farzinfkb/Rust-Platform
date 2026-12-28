use std::fmt;

use kit_db::Redacted;

/// Why something was refused, or failed. After an error the caller rolls its transaction back.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum RunError {
    /// The [`RunCatalog`](crate::core::RunCatalog) has no such task or outcome, or a value is out of range.
    #[error("invalid {0}")]
    InvalidField(&'static str),
    /// A section of the application failed.
    #[error("the section {0} failed")]
    Section(&'static str),
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The name for clients and the text, never what the server of the database said.
impl fmt::Debug for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RunError({}: {self})", self.code().1)
    }
}

impl From<sqlx::Error> for RunError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl RunError {
    /// A stable name for clients and the HTTP status that goes with it.
    #[must_use]
    pub fn code(&self) -> (u16, &'static str) {
        match self {
            Self::InvalidField(_) => (422, "field_invalid"),
            Self::Section(_) | Self::Db(_) => (500, "internal"),
        }
    }
}
