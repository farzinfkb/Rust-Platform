//! Which links content may hold.

/// Longest link content may hold, in bytes.
const MAX_URL: usize = 2048;

/// `https://host/...` or a site-relative path (`/...`, not `//...`). Nothing else: no `http:`,
/// `javascript:`, `data:`, no credentials in the URL, no whitespace or control characters.
pub(crate) fn valid_url(s: &str) -> bool {
    if s.is_empty()
        || s.len() > MAX_URL
        || s.chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return false;
    }
    if let Some(rest) = s.strip_prefix("https://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        !host.is_empty()
            && host.contains('.')
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
    } else {
        s.starts_with('/') && !s.starts_with("//")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_and_site_paths_only() {
        for ok in ["https://example.com", "https://a.b:8443/x?y#z", "/x/y"] {
            assert!(valid_url(ok), "{ok}");
        }
        for bad in [
            "",
            "http://example.com",
            "javascript:alert(1)",
            "data:text/html,x",
            "//evil.example",
            "https://",
            "https://localhost",
            "https://user@example.com",
            "/a b",
            "/a\\b",
            "/a\nb",
        ] {
            assert!(!valid_url(bad), "{bad:?}");
        }
        assert!(!valid_url(&format!("/{}", "a".repeat(MAX_URL))));
    }
}
