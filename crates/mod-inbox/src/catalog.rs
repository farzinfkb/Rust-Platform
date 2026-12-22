//! What the app supplies: its notification kinds, how they read, and its broadcast audiences.
//!
//! The module stores `kind` as the catalog's key and never interprets it; it only needs to know
//! which kind stands for a broadcast and which for a staff message. Audiences are matched in Rust
//! against the caller's permissions, and the query receives the matching keys as one bound
//! parameter: no catalog text ever becomes SQL.

use std::collections::BTreeSet;
use std::fmt::Debug;

use kit_http::i18n::Locale;
use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Who sees a broadcast of one audience, decided from the caller's permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudienceFilter {
    /// Every signed-in user.
    All,
    /// Users holding this permission.
    HasPermission(&'static str),
    /// Users without this permission.
    LacksPermission(&'static str),
}

impl AudienceFilter {
    /// Whether a user holding `permissions` belongs to the audience.
    pub fn matches(self, permissions: &BTreeSet<String>) -> bool {
        match self {
            AudienceFilter::All => true,
            AudienceFilter::HasPermission(p) => permissions.contains(p),
            AudienceFilter::LacksPermission(p) => !permissions.contains(p),
        }
    }
}

/// The app's catalog, implemented by a unit type of the app (all functions are associated, so
/// the route table and the free functions need no instance).
pub trait InboxCatalog: Send + Sync + 'static {
    /// The app's notification kinds; its JSON schema is the `kind` of a notification.
    type Kind: Copy + Eq + Debug + Send + Sync + Serialize + JsonSchema + 'static;
    /// The app's broadcast audiences; its JSON schema is the `audience` of a broadcast.
    type Audience: Copy
        + Eq
        + Debug
        + Send
        + Sync
        + Serialize
        + DeserializeOwned
        + JsonSchema
        + 'static;

    /// Every notification link starts with this app-relative prefix (for example `/panel/`):
    /// it starts and ends with `/`. Checked by [`check_catalog`] and enforced on every write path
    /// together with the rest of [`valid_link`].
    const LINK_PREFIX: &'static str;

    /// Every kind, in a stable order.
    fn kinds() -> &'static [Self::Kind];
    /// The stored key of a kind (`[a-z0-9_]`, unique).
    fn kind_key(kind: Self::Kind) -> &'static str;
    /// The kind stored as `key`; `None` when [`InboxCatalog::kinds`] has none. Personal
    /// notifications whose stored key is not the [`InboxCatalog::kind_key`] of a listed kind are
    /// left out of the list and of every count, and cannot be marked as read.
    fn parse_kind(key: &str) -> Option<Self::Kind> {
        Self::kinds()
            .iter()
            .copied()
            .find(|k| Self::kind_key(*k) == key)
    }
    /// The kind a staff broadcast is shown as (its text is the author's, never rendered).
    fn broadcast() -> Self::Kind;
    /// The kind of a staff message to chosen users; `params` holds the author's plain `title`
    /// and `body`.
    fn staff_message() -> Self::Kind;
    /// Title and body of a stored notification in `locale`. Called at read time for every kind
    /// but [`InboxCatalog::broadcast`].
    fn render(kind: Self::Kind, params: &Value, locale: Locale) -> (String, String);

    /// Every audience, in a stable order.
    fn audiences() -> &'static [Self::Audience];
    /// The stored key of an audience (`[a-z0-9_]`, unique). Broadcasts of an audience that is no
    /// longer listed stay stored: nobody sees them, and the staff list leaves them out.
    fn audience_key(audience: Self::Audience) -> &'static str;
    /// The audience stored as `key`; `None` when [`InboxCatalog::audiences`] has none.
    fn parse_audience(key: &str) -> Option<Self::Audience> {
        Self::audiences()
            .iter()
            .copied()
            .find(|a| Self::audience_key(*a) == key)
    }
    /// Who sees a broadcast of this audience.
    fn audience_filter(audience: Self::Audience) -> AudienceFilter;

    /// Example of one notification, for the API docs.
    fn notification_example() -> Value;
}

fn is_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Checks a catalog: keys well formed and unique, the broadcast and staff-message kinds distinct
/// members, at least one audience, and a well-formed link prefix. Apps call it from a test.
pub fn check_catalog<C: InboxCatalog>() -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for k in C::kinds() {
        let key = C::kind_key(*k);
        if !is_key(key) {
            return Err(format!("kind key {key:?} is not [a-z0-9_]{{1,64}}"));
        }
        if !seen.insert(key) {
            return Err(format!("kind key {key:?} is used twice"));
        }
        if C::parse_kind(key) != Some(*k) {
            return Err(format!("kind key {key:?} does not parse back"));
        }
    }
    for (name, k) in [
        ("broadcast", C::broadcast()),
        ("staff_message", C::staff_message()),
    ] {
        if !C::kinds().contains(&k) {
            return Err(format!("the {name} kind is not in kinds()"));
        }
    }
    if C::broadcast() == C::staff_message() {
        return Err("broadcast and staff_message are the same kind".to_owned());
    }
    let mut seen = BTreeSet::new();
    for a in C::audiences() {
        let key = C::audience_key(*a);
        if !is_key(key) {
            return Err(format!("audience key {key:?} is not [a-z0-9_]{{1,64}}"));
        }
        if !seen.insert(key) {
            return Err(format!("audience key {key:?} is used twice"));
        }
        if C::parse_audience(key) != Some(*a) {
            return Err(format!("audience key {key:?} does not parse back"));
        }
    }
    if C::audiences().is_empty() {
        return Err("no audiences".to_owned());
    }
    let p = C::LINK_PREFIX;
    if p.len() < 3 || !p.ends_with('/') || !valid_path(p) {
        return Err(format!(
            "link prefix {p:?} must be a path like /panel/ (starts and ends with /)"
        ));
    }
    Ok(())
}

/// The shape every link must have whatever the prefix: an app-relative path with no scheme,
/// no `//`, no `.` or `..` segment, no whitespace, control character or backslash.
fn valid_path(s: &str) -> bool {
    // Browsers resolve percent-encoded dots like plain ones.
    let dots = |segment: &str| {
        let s = segment.to_ascii_lowercase().replace("%2e", ".");
        s == "." || s == ".."
    };
    let path = s.split(['?', '#']).next().unwrap_or_default();
    s.starts_with('/')
        && !s.contains("//")
        && !s.contains(':')
        && !s
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
        && !path.split('/').any(dots)
        && !s.split(['/', '?', '#']).any(|seg| seg == "..")
}

/// The one link rule: a path under `prefix` (and longer than it) with the safe
/// shape of `valid_path`, at most [`crate::MAX_LINK`] characters. Every write path uses it:
/// broadcasts (create and update) and notifications inserted from the app's plans.
pub fn valid_link(prefix: &str, s: &str) -> bool {
    s.starts_with(prefix)
        && s.len() > prefix.len()
        && s.chars().count() <= crate::model::MAX_LINK
        && valid_path(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_stay_under_the_prefix() {
        let ok = [
            "/panel/orders/12",
            "/panel/x?tab=1#a",
            "/panel/a/b",
            "/panel/.well-known/a...b",
            "/panel/x?v=1/./2",
            "/panel/v1%2e2",
        ];
        for s in ok {
            assert!(valid_link("/panel/", s), "{s}");
        }
        let long = format!("/panel/{}", "a".repeat(494));
        assert_eq!(long.len(), 501);
        let bad = [
            "https://evil",
            "//evil",
            "javascript:alert(1)",
            "/panel/../x",
            "/panel/a/../../x",
            "/panel/./x",
            "/panel/%2e%2e/x",
            "/panel/%2E%2e/x",
            "/panel/.%2E",
            "/panel/%2e?a=1",
            "/panel/",
            "/panel",
            "/other/x",
            "panel/x",
            "/panel/a b",
            "/panel/a\\b",
            "/panel//evil",
            "/panel/a\nb",
            long.as_str(),
        ];
        for s in bad {
            assert!(!valid_link("/panel/", s), "{s}");
        }
        assert!(valid_link("/panel/", &long[..500]));
        // A careless prefix still never lets an absolute or scheme link through.
        for s in ["https://evil", "//evil", "javascript:x"] {
            assert!(!valid_link("", s), "{s}");
        }
    }

    #[test]
    fn filters_match_permissions() {
        let none = BTreeSet::new();
        let r: BTreeSet<String> = ["reseller.access".to_owned()].into();
        assert!(AudienceFilter::All.matches(&none));
        assert!(AudienceFilter::HasPermission("reseller.access").matches(&r));
        assert!(!AudienceFilter::HasPermission("reseller.access").matches(&none));
        assert!(AudienceFilter::LacksPermission("reseller.access").matches(&none));
        assert!(!AudienceFilter::LacksPermission("reseller.access").matches(&r));
    }
}
