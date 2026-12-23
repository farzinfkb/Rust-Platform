//! Search text inside `LIKE` and `ILIKE`: what somebody types is matched literally, so `%` and `_` are no
//! wildcards.
//!
//! The backslash is Postgres's default escape character, so the SQL needs no `ESCAPE`:
//!
//! ```
//! use kit_db::like;
//!
//! // … WHERE name ILIKE $1
//! assert_eq!(like::contains("50%"), r"%50\%%");
//! assert_eq!(like::starts_with("a_b"), r"a\_b%");
//! ```

/// `text` with `\`, `%` and `_` escaped, for a pattern that adds its own wildcards.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The pattern that matches `text` anywhere in a value. A plain index does not help it; a trigram index
/// does.
pub fn contains(text: &str) -> String {
    format!("%{}%", escape(text))
}

/// The pattern that matches values beginning with `text`.
pub fn starts_with(text: &str) -> String {
    format!("{}%", escape(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards_and_the_escape_character_are_literal() {
        assert_eq!(escape(r"a\b%c_d"), r"a\\b\%c\_d");
        assert_eq!(escape("سلام"), "سلام");
        assert_eq!(contains(""), "%%");
    }
}
