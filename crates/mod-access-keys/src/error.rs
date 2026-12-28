use std::fmt;

use kit_db::{Redacted, sqlx};
use ports::PortError;

/// Why something about a key was refused, or failed. After an error the caller rolls its transaction back.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum KeyError {
    /// The one who asks is no member, or may not make keys.
    #[error("not allowed")]
    Forbidden,
    /// The operator closed the workspace.
    #[error("the workspace is suspended")]
    WorkspaceSuspended,
    /// They do not hold a permission they want on the key, or no key may have it.
    #[error("nobody gives what they do not hold")]
    CannotGrant,
    /// The name is empty, too long or has control characters.
    #[error("invalid name")]
    InvalidName,
    /// A key needs a permission.
    #[error("a key needs a permission")]
    NoPermission,
    /// A key needs a surface.
    #[error("a key needs a surface")]
    NoSurface,
    /// The lifetime is none of [`LIFETIMES`](crate::LIFETIMES).
    #[error("invalid lifetime")]
    InvalidLifetime,
    /// The workspace has as many working keys as allowed.
    #[error("no more keys")]
    KeyLimit,
    /// The workspace has no such key.
    #[error("no such key")]
    KeyNotFound,
    /// Another module failed.
    #[error("{0}")]
    Port(PortError),
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The name for clients and the text, never what the server of the database said.
impl fmt::Debug for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeyError({}: {self})", self.code().1)
    }
}

impl From<PortError> for KeyError {
    fn from(error: PortError) -> Self {
        Self::Port(error)
    }
}

impl From<sqlx::Error> for KeyError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl KeyError {
    /// A stable name for clients and the HTTP status that goes with it.
    #[must_use]
    pub fn code(&self) -> (u16, &'static str) {
        match self {
            Self::Forbidden => (403, "forbidden"),
            Self::WorkspaceSuspended => (403, "workspace_suspended"),
            Self::CannotGrant => (403, "cannot_grant"),
            Self::InvalidName => (422, "invalid_name"),
            Self::NoPermission => (422, "key_needs_permission"),
            Self::NoSurface => (422, "key_needs_surface"),
            Self::InvalidLifetime => (422, "invalid_lifetime"),
            Self::KeyLimit => (409, "key_limit"),
            Self::KeyNotFound => (404, "key_not_found"),
            Self::Port(_) | Self::Db(_) => (500, "internal"),
        }
    }
}
