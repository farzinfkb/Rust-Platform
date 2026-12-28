use serde_json::Value;
use uuid::Uuid;

/// Most characters of a preview.
pub const PREVIEW_CHARS: usize = 140;
/// Most characters that are kept of the text of a message or a comment from a platform.
pub const MAX_TEXT_CHARS: usize = 64 << 10;
/// Most characters that are kept of a name.
pub const MAX_NAME_CHARS: usize = 300;
/// Most bytes of an address; a longer one is left out.
pub const MAX_URL_BYTES: usize = 4096;

/// What a list shows of a message: the start of its text, or a paper clip when it has files only.
#[must_use]
pub fn preview(text: Option<&str>, attachments: usize) -> Option<String> {
    let text = text.unwrap_or_default().trim();
    if !text.is_empty() {
        return Some(text.chars().take(PREVIEW_CHARS).collect());
    }
    (attachments > 0).then(|| "📎".to_owned())
}

/// `text` without the zero character, which Postgres cannot store and some platforms let through.
#[must_use]
pub fn clean(text: &str) -> String {
    text.replace('\0', "")
}

/// The same for all names and texts in `value`.
#[must_use]
pub fn clean_json(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(clean(&text)),
        Value::Array(list) => list.into_iter().map(clean_json).collect(),
        Value::Object(map) => map
            .into_iter()
            .map(|(name, value)| (clean(&name), clean_json(value)))
            .collect(),
        other => other,
    }
}

/// The start of `text`, as far as it is kept.
#[must_use]
pub(crate) fn start(text: &str, max: usize) -> String {
    clean(text).chars().take(max).collect()
}

/// What a platform says somebody or something is called, as far as it is kept. `None` for an empty name.
#[must_use]
pub fn name(text: Option<&str>) -> Option<String> {
    let name = start(text?.trim(), MAX_NAME_CHARS);
    (!name.trim().is_empty()).then_some(name)
}

/// An address from a platform. `None` for one that is too long: the start of it leads nowhere.
#[must_use]
pub fn address(text: Option<&str>) -> Option<String> {
    let url = clean(text?.trim());
    (!url.is_empty() && url.len() <= MAX_URL_BYTES).then_some(url)
}

/// The name of the advisory lock for everything one person sends to one account. Who moves the rows of a contact takes
/// it for each of their identities first, in the order of these names.
#[must_use]
pub fn sender_lock_key(account: Uuid, external_user_id: &str) -> String {
    format!("{account}:{external_user_id}")
}

/// The name of the advisory lock for one comment.
#[must_use]
pub fn comment_lock_key(account: Uuid, external_id: &str) -> String {
    format!("cmt:{account}:{external_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_are_short_and_never_empty() {
        assert_eq!(preview(Some("  hi \n"), 1).as_deref(), Some("hi"));
        assert_eq!(preview(Some("  "), 1).as_deref(), Some("📎"));
        assert_eq!(preview(None, 0), None);
        let long = "سلام".repeat(100);
        assert_eq!(preview(Some(&long), 0).unwrap().chars().count(), 140);
    }

    #[test]
    fn what_postgres_cannot_store_is_dropped() {
        let dirty = serde_json::json!({"a\0": ["b\0", 1, null, {"c": "\0"}]});
        let clean = serde_json::json!({"a": ["b", 1, null, {"c": ""}]});
        assert_eq!(clean_json(dirty), clean);
    }

    #[test]
    fn what_a_platform_sends_has_an_end() {
        assert_eq!(name(Some(" Sara\0 ")).as_deref(), Some("Sara"));
        assert_eq!(name(Some(" \0 ")), None);
        let long = "س".repeat(MAX_NAME_CHARS + 1);
        assert_eq!(name(Some(&long)).unwrap().chars().count(), MAX_NAME_CHARS);
        assert_eq!(
            address(Some(" https://x/a ")).as_deref(),
            Some("https://x/a")
        );
        assert_eq!(address(Some("")), None);
        assert_eq!(address(Some(&"x".repeat(MAX_URL_BYTES + 1))), None);
        assert_eq!(start("abc", 2), "ab");
    }

    #[test]
    fn lock_names() {
        let id = Uuid::nil();
        assert_eq!(sender_lock_key(id, "7"), format!("{id}:7"));
        assert_eq!(comment_lock_key(id, "7"), format!("cmt:{id}:7"));
    }
}
