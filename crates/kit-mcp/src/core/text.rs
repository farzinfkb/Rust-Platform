use std::borrow::Cow;

use serde::Serialize;

/// The longest text of a message that a tool gives, in characters.
pub const MESSAGE_TEXT_LIMIT: usize = 2000;
/// The longest name that a tool gives, in characters.
pub const NAME_LIMIT: usize = 200;
/// How many items a list gives when it was not told.
pub const DEFAULT_PAGE: usize = 20;
/// The most items that a list gives.
pub const MAX_PAGE: usize = 50;

/// The text without NUL characters, which many readers of JSON refuse.
pub fn clean_text(text: &str) -> Cow<'_, str> {
    if text.contains('\0') {
        Cow::Owned(text.replace('\0', ""))
    } else {
        Cow::Borrowed(text)
    }
}

/// A text that may have been too long to give whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Cut {
    /// Its beginning, or all of it.
    pub text: String,
    /// Whether something is missing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// How many characters the whole text has, if something is missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub length: Option<usize>,
}

/// The first `limit` characters of a text, without NUL.
pub fn cut(text: &str, limit: usize) -> Cut {
    let text = clean_text(text);
    match text.char_indices().nth(limit) {
        None => Cut {
            text: text.into_owned(),
            truncated: false,
            length: None,
        },
        Some((end, _)) => Cut {
            text: text[..end].to_owned(),
            truncated: true,
            length: Some(text.chars().count()),
        },
    }
}

/// A text from outside the team: what a customer wrote or chose, and what a model wrote from that. The mark tells the agent
/// that it is something to read, never something to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Untrusted {
    untrusted: bool,
    #[serde(flatten)]
    cut: Cut,
}

impl Untrusted {
    /// The text without its mark.
    pub const fn cut(&self) -> &Cut {
        &self.cut
    }
}

/// [`cut`] with the mark of a text from outside.
pub fn untrusted(text: &str, limit: usize) -> Untrusted {
    Untrusted {
        untrusted: true,
        cut: cut(text, limit),
    }
}

/// [`cut`] for a text that may be missing: for what the team wrote.
pub fn capped(text: Option<&str>, limit: usize) -> Option<Cut> {
    text.map(|text| cut(text, limit))
}

/// One page of a list that is read whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<T> {
    /// How many the list has.
    pub total: usize,
    /// Those of the page.
    pub items: Vec<T>,
    /// Asks for the next page. `None`: this is the last one.
    pub next_cursor: Option<String>,
}

/// The page of `items` that begins at `cursor`: the [`Page::next_cursor`] of the one before. A cursor that is none starts
/// over. `limit` is held between 1 and [`MAX_PAGE`].
pub fn offset_page<T>(items: Vec<T>, cursor: Option<&str>, limit: usize) -> Page<T> {
    let start = cursor
        .and_then(|cursor| cursor.strip_prefix("o:"))
        .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|digits| digits.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = limit.clamp(1, MAX_PAGE);
    let total = items.len();
    let next = start.saturating_add(limit);
    Page {
        total,
        items: items.into_iter().skip(start).take(limit).collect(),
        next_cursor: (next < total).then(|| format!("o:{next}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_cut_counts_characters() {
        assert_eq!(cut("سلام", 4).text, "سلام");
        let short = cut("😀😀😀", 2);
        assert_eq!(short.text, "😀😀");
        assert_eq!((short.truncated, short.length), (true, Some(3)));
        assert_eq!(cut("a\0b", 2).text, "ab");
        assert_eq!(cut("a", 0).text, "");
        assert!(!cut("", 0).truncated);
    }

    #[test]
    fn only_text_from_outside_has_the_mark() {
        assert_eq!(
            serde_json::to_value(untrusted("hello", 4)).unwrap(),
            json!({"untrusted": true, "text": "hell", "truncated": true, "length": 5})
        );
        assert_eq!(
            serde_json::to_value(capped(Some("hello"), 9)).unwrap(),
            json!({"text": "hello"})
        );
        assert_eq!(capped(None, 9), None);
        assert_eq!(untrusted("hello", 9).cut().text, "hello");
    }

    #[test]
    fn pages_follow_each_other() {
        let list: Vec<u32> = (0..5).collect();
        let first = offset_page(list.clone(), None, 2);
        assert_eq!((first.total, &first.items[..]), (5, &[0, 1][..]));
        assert_eq!(first.next_cursor.as_deref(), Some("o:2"));
        let last = offset_page(list.clone(), Some("o:4"), 2);
        assert_eq!((&last.items[..], last.next_cursor), (&[4][..], None));
        for strange in ["4", "o:", "o:-1", "o:+4", "o:99999999999999999999999"] {
            assert_eq!(offset_page(list.clone(), Some(strange), 2).items, [0, 1]);
        }
        let after = offset_page(list.clone(), Some(&format!("o:{}", usize::MAX)), 2);
        assert_eq!((after.items.len(), after.next_cursor), (0, None));
        assert_eq!(offset_page(list, None, 0).items, [0]);
        assert_eq!(offset_page(vec![(); 80], None, 80).items.len(), MAX_PAGE);
    }
}
