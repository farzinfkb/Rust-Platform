use std::fmt;

/// What can go wrong in a key-value store.
///
/// Neither the message nor the `Debug` output contains a key or a value, so both are safe to
/// log. The [source](std::error::Error::source) of [`KvError::Backend`] is the database's own
/// error, which can quote a row: log it through `kit_db::describe`.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum KvError {
    /// The key is empty.
    #[error("key is empty")]
    EmptyKey,
    /// The key is longer than [`crate::MAX_KEY_BYTES`].
    #[error("key is {len} bytes, more than the limit")]
    KeyTooLong {
        /// Length of the refused key in bytes.
        len: usize,
    },
    /// The key contains a NUL character, which Postgres text cannot hold.
    #[error("key contains a NUL character")]
    KeyHasNul,
    /// The value is longer than [`crate::MAX_VALUE_BYTES`].
    #[error("value is {len} bytes, more than the limit")]
    ValueTooLarge {
        /// Length of the refused value in bytes.
        len: usize,
    },
    /// The time to live is zero, above [`crate::MAX_TTL`], or too short for a lock.
    #[error("time to live is out of range")]
    InvalidTtl,
    /// [`crate::KeyValue::incr`] found a live value that is not a decimal integer.
    #[error("stored value is not an integer")]
    NotAnInteger,
    /// A counter would leave the range of `i64`.
    #[error("counter is out of the i64 range")]
    Overflow,
    /// A value could not be turned into JSON, or a stored value is not JSON of the wanted type.
    ///
    /// The parser's own message is left out on purpose: it can quote the value.
    #[error("JSON conversion failed at line {line}, column {column}")]
    Json {
        /// Line of the failure, zero when unknown.
        line: usize,
        /// Column of the failure, zero when unknown.
        column: usize,
    },
    /// The store answered so late that a lock may already have expired; it was not taken.
    #[error("store was too slow to take the lock")]
    TooSlow,
    /// The store behind the trait failed (for Postgres, a `sqlx` error).
    #[error("key-value backend failed")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Debug for KvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KvError({self}")?;
        #[cfg(not(target_arch = "wasm32"))]
        if let Self::Backend(source) = self {
            write!(f, ": {}", kit_db::describe(source.as_ref()))?;
        }
        f.write_str(")")
    }
}

impl From<serde_json::Error> for KvError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json {
            line: e.line(),
            column: e.column(),
        }
    }
}

/// Result of a key-value operation.
pub type Result<T, E = KvError> = std::result::Result<T, E>;
