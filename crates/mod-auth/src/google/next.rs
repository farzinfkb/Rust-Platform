//! Where the browser goes after the sign-in: checking the caller's `next` and building the
//! locations.

use kit_egress::Url;

/// `next` is accepted only as a same-origin relative path: one leading `/`, no backslash, no
/// control characters (browsers drop tabs and newlines inside URLs), no scheme.
///
/// The path part also has no empty segment and no `.` or `..` segment (percent-encoded dots
/// count): a page that normalizes `/.//host` would end up with `//host`, another site.
///
/// Characters outside ASCII come back percent-encoded: a `Location` header cannot hold them.
pub(crate) fn safe_next(raw: &str) -> Option<String> {
    let n = raw.trim();
    let path = n.split(['?', '#']).next().unwrap_or_default();
    let dots = |segment: &str| {
        let s = segment.to_ascii_lowercase().replace("%2e", ".");
        s == "." || s == ".."
    };
    let ok = n.len() <= 512
        && n.starts_with('/')
        && !path.contains("//")
        && !path.split('/').any(dots)
        && !n.contains('\\')
        && !n.chars().any(char::is_control);
    ok.then(|| {
        n.chars()
            .fold(String::with_capacity(n.len()), |mut out, c| {
                if c.is_ascii() {
                    out.push(c);
                } else {
                    for b in c.encode_utf8(&mut [0; 4]).bytes() {
                        out.push_str(&format!("%{b:02X}"));
                    }
                }
                out
            })
    })
}

#[allow(clippy::expect_used, reason = "the URL is a valid constant")]
fn form_query(pairs: &[(&str, &str)]) -> String {
    let mut u = Url::parse("http://form.invalid/").expect("static URL");
    u.query_pairs_mut().extend_pairs(pairs.iter().copied());
    u.query().unwrap_or_default().to_owned()
}

/// `path` with `key=value` appended to its query (before any fragment).
pub(super) fn with_param(path: &str, key: &str, value: &str) -> String {
    let (base, frag) = path
        .split_once('#')
        .map_or((path, None), |(b, f)| (b, Some(f)));
    let sep = if base.contains('?') { '&' } else { '?' };
    let mut out = format!("{base}{sep}{}", form_query(&[(key, value)]));
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_must_be_a_same_origin_path() {
        for ok in [
            "/",
            "/panel/orders?x=1",
            "/a#b",
            "/a/",
            "/.well-known/x",
            "/a...b/..c",
            "/p?u=//x/../y",
            "/p#/..//z",
        ] {
            assert_eq!(safe_next(ok).as_deref(), Some(ok), "{ok}");
        }
        let encoded = safe_next("/p?tab=\u{627}\u{645}#x");
        assert_eq!(encoded.as_deref(), Some("/p?tab=%D8%A7%D9%85#x"));
        for bad in [
            "",
            "panel",
            "//evil.example",
            "/\\evil.example",
            "https://evil.example",
            "/\t/evil.example",
            "/a\nb",
            "/a\\b",
            "/.//evil.example",
            "/a/..//evil.example",
            "/%2e//evil.example",
            "/a//b",
            "/a/.",
            "/..",
            "/a/.%2E/b?x=1",
            "/%2E%2e#f",
        ] {
            assert_eq!(safe_next(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn params_land_before_the_fragment() {
        assert_eq!(with_param("/p", "a", "b c"), "/p?a=b+c");
        assert_eq!(with_param("/p?x=1#f", "a", "b"), "/p?x=1&a=b#f");
    }
}
