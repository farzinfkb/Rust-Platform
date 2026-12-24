//! The text of a database error for a log.

use std::error::Error as StdError;
use std::fmt;

use serde_json::error::Category;
use sqlx::error::DatabaseError;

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
            sqlx::Error::Database(e) => f.write_str(&answer(e.as_ref())),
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

fn answer(e: &dyn DatabaseError) -> String {
    let mut text = format!(
        "database error {}",
        e.code().as_deref().unwrap_or("without a code")
    );
    if let Some(constraint) = e.constraint() {
        text = format!("{text}, constraint {constraint}");
    }
    if let Some(table) = e.table() {
        text = format!("{text}, table {table}");
    }
    text
}

/// Without the message, which quotes the value that did not fit. The place is 0 for a value that was not text.
fn json(e: &serde_json::Error) -> String {
    let kind = match e.classify() {
        Category::Io => "could not be read or written",
        Category::Syntax => "is malformed",
        Category::Data => "does not fit its type",
        Category::Eof => "ends too early",
    };
    format!("JSON {kind} at line {} column {}", e.line(), e.column())
}

/// How the messages of sqlx and serde begin that go on with a text of the server or a decoder, or with the
/// value itself.
const QUOTING: [&str; 6] = [
    "error returned from database",
    "error occurred while decoding",
    "error occurred while encoding a value",
    "invalid type",
    "invalid value",
    "unknown variant",
];

/// The text of any error for a log. A database error below it is shown as [`Redacted`], and one of JSON as
/// its kind and place; one that is only part of the text, because another error took it over, is cut before
/// what it quotes.
///
/// ```
/// use kit_db::{describe, sqlx};
///
/// let e = sqlx::Error::Decode("bad value 'x'".into());
/// let wrapped = std::io::Error::other(format!("orders: {e}"));
/// assert_eq!(describe(&wrapped), "orders: error occurred while decoding");
/// ```
pub fn describe(error: &(dyn StdError + 'static)) -> String {
    let mut cause = Some(error);
    while let Some(e) = cause {
        if let Some(e) = e.downcast_ref::<sqlx::Error>() {
            return Redacted(e).to_string();
        }
        // What is left of a database error under a transparent wrapper: it passes `source` through.
        if let Some(e) = e.downcast_ref::<Box<dyn DatabaseError>>() {
            return answer(e.as_ref());
        }
        if let Some(e) = e.downcast_ref::<serde_json::Error>() {
            return json(e);
        }
        cause = e.source();
    }
    let mut text = error.to_string();
    let end = QUOTING
        .iter()
        .filter_map(|q| text.find(q).map(|at| at + q.len()))
        .min();
    if let Some(end) = end {
        text.truncate(end);
    }
    text
}
