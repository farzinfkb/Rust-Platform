use std::fmt;

use kit_db::Redacted;
use kit_kv::KvError;
use ports::PortError;

/// Why something was refused, or failed. After an error the caller rolls its transaction back.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum TriageError {
    /// A value is empty, too long or unknown.
    #[error("invalid {0}")]
    InvalidField(&'static str),
    /// The workspace has no such rule.
    #[error("no such rule")]
    RuleNotFound,
    /// The workspace has as many rules as it may.
    #[error("too many rules")]
    TooManyRules,
    /// An order must name every rule once.
    #[error("the order does not name every rule once")]
    OrderMismatch,
    /// The conversation is being read. Try again soon.
    #[error("the conversation is being read")]
    Busy,
    /// The lock of the conversation could not be asked for.
    #[error("lock: {0}")]
    Lock(KvError),
    /// The model has read the conversation, and that could not be stored. Another try asks it again.
    #[error("what the model said was not stored: {0}")]
    NotStored(Box<TriageError>),
    /// The application could not answer.
    #[error("application: {0}")]
    App(PortError),
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The name for clients and the text, never what the server of the database said.
impl fmt::Debug for TriageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TriageError({}: {self})", self.code().1)
    }
}

impl From<sqlx::Error> for TriageError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl TriageError {
    /// A stable name for clients and the HTTP status that goes with it.
    #[must_use]
    pub fn code(&self) -> (u16, &'static str) {
        match self {
            Self::InvalidField(_) => (422, "field_invalid"),
            Self::RuleNotFound => (404, "priority_rule_not_found"),
            Self::TooManyRules => (409, "priority_rules_limit"),
            Self::OrderMismatch => (409, "priority_rule_order_mismatch"),
            Self::Busy => (409, "triage_busy"),
            Self::Lock(_) | Self::NotStored(_) | Self::App(_) | Self::Db(_) => (500, "internal"),
        }
    }
}
