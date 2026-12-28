use std::fmt;

use kit_db::Redacted;
use ports::PortError;

/// Why an event was not recorded or read. After an error the caller rolls its transaction back.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum EventsError {
    /// The application did not name this kind when it made its [`Events`](crate::Events).
    #[error("no such kind of event: {0}")]
    UnknownKind(String),
    /// The data is longer than [`MAX_DATA_BYTES`](crate::core::MAX_DATA_BYTES) as JSON.
    #[error("the data of the event is too large")]
    TooLarge,
    /// A consumer failed.
    #[error("consumer: {0}")]
    Consumer(PortError),
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The text, never what the server of the database said.
impl fmt::Debug for EventsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EventsError({self})")
    }
}

impl From<sqlx::Error> for EventsError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// For the calls that other modules make.
impl From<EventsError> for PortError {
    fn from(error: EventsError) -> Self {
        Self(error.to_string())
    }
}
