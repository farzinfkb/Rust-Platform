//! The text of a database error for a log.

use std::fmt;

/// A database error without the values of the statement: `Display` gives what is needed to find the
/// cause and nothing a user typed.
///
/// Of an answer of the server that is the SQLSTATE, with the constraint and the table where it names them;
/// of a value that could not be read or written, the column. Its message may quote input, so it is left out.
/// Errors of the connection and the pool keep their text.
///
/// ```
/// use kit_db::{Redacted, sqlx};
///
/// let e = sqlx::Error::ColumnDecode { index: "age".into(), source: "bad value 'x'".into() };
/// assert_eq!(Redacted(&e).to_string(), "column age could not be decoded");
/// ```
#[derive(Clone, Copy)]
pub struct Redacted<'a>(pub &'a sqlx::Error);

impl fmt::Display for Redacted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            sqlx::Error::Database(e) => {
                write!(
                    f,
                    "database error {}",
                    e.code().as_deref().unwrap_or("without a code")
                )?;
                if let Some(constraint) = e.constraint() {
                    write!(f, ", constraint {constraint}")?;
                }
                if let Some(table) = e.table() {
                    write!(f, ", table {table}")?;
                }
                Ok(())
            }
            sqlx::Error::ColumnDecode { index, .. } => {
                write!(f, "column {index} could not be decoded")
            }
            sqlx::Error::Decode(_) => f.write_str("a value could not be decoded"),
            sqlx::Error::Encode(_) => f.write_str("a value could not be encoded"),
            other => other.fmt(f),
        }
    }
}

/// The same text: the error itself would print the values.
impl fmt::Debug for Redacted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
