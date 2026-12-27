//! Extractors, validation and response helpers shared by the handlers.

use axum::{
    http::{HeaderMap, StatusCode},
    response::Response,
};
use kit_http::ApiError;
use serde::Serialize;

use crate::model::Locale;

pub(crate) use crate::core::{CmsRules, valid_slug};
pub(crate) use crate::problems::Problems;
pub(crate) use crate::url::valid_url;

pub(crate) const MAX_NAME: usize = 120;
pub(crate) const MAX_BIO: usize = 2000;
pub(crate) const MAX_ALT: usize = 200;
pub(crate) const MAX_PLACEMENT: usize = 40;
pub(crate) const MAX_PATH: usize = 500;
pub(crate) const MAX_SORT: i32 = 10_000;
/// Hard cap of one sitemap response (the sitemap protocol allows 50000 URLs per file).
pub(crate) const SITEMAP_LIMIT: i64 = 50_000;

pub(crate) fn db_err(e: sqlx::Error) -> ApiError {
    ApiError::logged("cms database error", kit_db::Redacted(&e))
}

/// 409 with `code`; its text comes from the message catalog.
pub(crate) fn conflict(code: &'static str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code, code)
}

/// The name of the unique constraint a failed statement violated.
pub(crate) fn unique_violation(e: &sqlx::Error) -> Option<String> {
    let d = e.as_database_error()?;
    d.is_unique_violation()
        .then(|| d.constraint().map(str::to_owned))?
}

pub(crate) fn locale_or_default(l: Option<Locale>) -> Locale {
    l.unwrap_or(Locale::Fa)
}

// ------------------------------------------------------------------ validation

/// Banner placement names: `[a-z0-9_]{1,40}`.
pub(crate) fn valid_placement(s: &str) -> bool {
    (1..=MAX_PLACEMENT).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// A site path: starts with one `/`, no query, fragment, whitespace or backslash.
pub(crate) fn valid_path(s: &str) -> bool {
    s.starts_with('/')
        && !s.starts_with("//")
        && s.chars().count() <= MAX_PATH
        && !s
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\\' | '?' | '#'))
}

/// `%XX` escapes as the characters they stand for; the text as it is when that is not UTF-8.
fn decoded(s: &str) -> String {
    let hex = |b: Option<&u8>| b.and_then(|b| char::from(*b).to_digit(16));
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%'
            && let (Some(high), Some(low)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
            && let Ok(byte) = u8::try_from(high * 16 + low)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

/// A link without its query and fragment.
pub(crate) fn path_part(s: &str) -> &str {
    s.split(['?', '#']).next().unwrap_or(s)
}

/// The source of a redirect as it is stored: decoded, because lookups are, and without a trailing
/// slash.
pub(crate) fn redirect_source(s: &str) -> String {
    normalize_path(&decoded(s.trim()))
}

/// The path a visitor who follows `link` is looked up by.
pub(crate) fn lookup_path(link: &str) -> String {
    redirect_source(path_part(link))
}

/// The target of a redirect as it is stored. A site path is decoded like the paths of entries, unless
/// it needs its escapes to stay a valid link; query and fragment stay as they are.
pub(crate) fn redirect_target(s: &str) -> String {
    let s = s.trim();
    if !s.starts_with('/') {
        return s.to_owned();
    }
    let path = path_part(s);
    let rest = &s[path.len()..];
    let plain = decoded(path);
    let path = if valid_path(&plain) && !plain.contains('%') {
        normalize_path(&plain)
    } else {
        normalize_path(path)
    };
    format!("{path}{rest}")
}

/// Paths are stored without a trailing slash (except the root).
pub(crate) fn normalize_path(s: &str) -> String {
    let t = s.trim();
    if t.len() > 1 {
        t.trim_end_matches('/').to_owned()
    } else {
        t.to_owned()
    }
}

// ------------------------------------------------------------------ responses

/// `Cache-Control` of public responses: short shared caching; the host purges on publish.
const PUBLIC_CACHE: &str = "public, max-age=60, stale-while-revalidate=300";

/// [`kit_http::cached_json`] with the policy of this module's public routes.
pub(crate) fn cached_json<T: Serialize>(
    headers: &HeaderMap,
    body: &T,
) -> Result<Response, ApiError> {
    kit_http::cached_json(headers, body, PUBLIC_CACHE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_paths_are_stored_the_way_they_are_looked_up() {
        for (given, stored) in [
            ("/a/", "/a"),
            ("/", "/"),
            (" /caf%C3%A9/ ", "/caf\u{e9}"),
            ("/100%", "/100%"),
            ("/a%zz%4", "/a%zz%4"),
            ("/%FF", "/%FF"),
            ("/a%3Fb", "/a?b"),
        ] {
            assert_eq!(redirect_source(given), stored, "{given}");
        }
        assert!(!valid_path(&redirect_source("/a%3Fb")), "never matches");
        for (given, stored) in [
            ("/caf%C3%A9/?q=%20&next=/", "/caf\u{e9}?q=%20&next=/"),
            ("/a/#top/", "/a#top/"),
            ("/?x", "/?x"),
            ("/a%20b/", "/a%20b"),
            ("/a%25b", "/a%25b"),
            ("https://example.com/a%20b/", "https://example.com/a%20b/"),
        ] {
            assert_eq!(redirect_target(given), stored, "{given}");
        }
    }
}
