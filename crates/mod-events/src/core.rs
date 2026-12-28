//! The rules of the log as plain functions.

use serde_json::Value;

/// Longest name of a kind, in bytes.
pub const MAX_KIND_BYTES: usize = 100;

/// Most data of an event, as bytes of JSON. Every receiver gets all of it with every attempt: name large things by their
/// id instead.
pub const MAX_DATA_BYTES: usize = 256 * 1024;

/// A kind of event that the application records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventType {
    /// Its name, such as `message.received`.
    pub kind: &'static str,
    /// Whether it may leave the application.
    pub public: bool,
}

impl EventType {
    /// One that programs outside may hear of.
    #[must_use]
    pub const fn public(kind: &'static str) -> Self {
        Self { kind, public: true }
    }

    /// One for the consumers of the application only.
    #[must_use]
    pub const fn internal(kind: &'static str) -> Self {
        Self {
            kind,
            public: false,
        }
    }
}

/// Whether this can be the name of a kind: two words of lower-case letters and `_` with a dot between them.
#[must_use]
pub fn kind_is_valid(kind: &str) -> bool {
    let word = |word: &str| {
        word.starts_with(|c: char| c.is_ascii_lowercase())
            && word.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
    };
    kind.len() <= MAX_KIND_BYTES
        && kind
            .split_once('.')
            .is_some_and(|(what, how)| word(what) && word(how))
}

/// The value without the character NUL, which Postgres cannot store. An event must not fail the change it is about
/// because somebody wrote one.
#[must_use]
pub fn without_nul(value: Value) -> Value {
    let clean = |text: String| {
        if text.contains('\0') {
            text.replace('\0', "")
        } else {
            text
        }
    };
    match value {
        Value::String(text) => Value::String(clean(text)),
        Value::Array(items) => Value::Array(items.into_iter().map(without_nul).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(name, value)| (clean(name), without_nul(value)))
                .collect(),
        ),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn names_of_kinds() {
        for good in ["message.received", "a.b", "broker_match.created"] {
            assert!(kind_is_valid(good), "{good}");
        }
        let long = format!("a.{}", "b".repeat(MAX_KIND_BYTES));
        for bad in [
            "", ".", "a", "a.", ".b", "a.b.c", "A.b", "a.b1", "_a.b", "a._b", "a b.c", &long,
        ] {
            assert!(!kind_is_valid(bad), "{bad}");
        }
    }

    #[test]
    fn nul_goes_from_every_depth() {
        let dirty = json!({"a\0": ["x\0y", {"b": "\0"}], "n": 1, "none": null});
        let clean = json!({"a": ["xy", {"b": ""}], "n": 1, "none": null});
        assert_eq!(without_nul(dirty), clean);
    }
}
