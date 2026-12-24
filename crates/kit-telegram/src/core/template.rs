//! `{name}` text templates. Values are escaped for the parse mode; unknown placeholders are
//! rejected by [`validate_template`] but kept literally by [`render`].

use super::types::ParseMode;

/// Why a text body cannot be used as a template.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TemplateError {
    /// The names that are not allowed, in the order of the text.
    #[error("unknown placeholders: {0:?}")]
    UnknownPlaceholders(Vec<String>),
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Walks the template; `on_placeholder(name)` returns the replacement or `None` to keep the
/// `{name}` text literally.
fn walk(template: &str, mut on_placeholder: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let name_len = after
            .find(|c: char| !is_name_char(c))
            .unwrap_or(after.len());
        if name_len > 0 && after[name_len..].starts_with('}') {
            let name = &after[..name_len];
            match on_placeholder(name) {
                Some(v) => out.push_str(&v),
                None => {
                    out.push('{');
                    out.push_str(name);
                    out.push('}');
                }
            }
            rest = &after[name_len + 1..];
        } else {
            out.push('{');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Distinct placeholder names in order of first use.
pub fn placeholders(template: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    walk(template, |n| {
        if !names.iter().any(|x| x == n) {
            names.push(n.to_owned());
        }
        None
    });
    names
}

/// Rejects a body that names a placeholder outside `allowed`, so a staff edit cannot leave a
/// literal `{typo}` in front of customers. Using fewer placeholders is fine.
pub fn validate_template(template: &str, allowed: &[&str]) -> Result<(), TemplateError> {
    let unknown: Vec<String> = placeholders(template)
        .into_iter()
        .filter(|n| !allowed.contains(&n.as_str()))
        .collect();
    if unknown.is_empty() {
        Ok(())
    } else {
        Err(TemplateError::UnknownPlaceholders(unknown))
    }
}

/// Escapes `& < > \"` for Telegram's HTML parse mode (safe in text and in a double-quoted
/// attribute).
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// Backslash-escapes every character MarkdownV2 reserves.
pub fn escape_markdown_v2(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if "_*[]()~`>#+-=|{}.!\\".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Fills `{name}` from `vars`, escaping the values for `mode` (`None` = plain text, no
/// escaping). Placeholders without a value stay as written.
pub fn render(template: &str, vars: &[(&str, &str)], mode: Option<ParseMode>) -> String {
    walk(template, |name| {
        let (_, v) = vars.iter().find(|(k, _)| *k == name)?;
        Some(match mode {
            Some(ParseMode::Html) => escape_html(v),
            Some(ParseMode::MarkdownV2) => escape_markdown_v2(v),
            None => (*v).to_owned(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_and_escapes_html_values_only() {
        let t = "<b>سلام {name}</b> — {amount} تومان";
        let out = render(
            t,
            &[("name", "<i>Ali & \"co\"</i>"), ("amount", "1")],
            Some(ParseMode::Html),
        );
        assert_eq!(
            out,
            "<b>سلام &lt;i&gt;Ali &amp; &quot;co&quot;&lt;/i&gt;</b> — 1 تومان"
        );
    }

    #[test]
    fn plain_mode_does_not_escape() {
        assert_eq!(render("{a}", &[("a", "<&>")], None), "<&>");
    }

    #[test]
    fn markdown_v2_escapes() {
        assert_eq!(
            render("{a}", &[("a", "a.b_c")], Some(ParseMode::MarkdownV2)),
            "a\\.b\\_c"
        );
    }

    #[test]
    fn unknown_or_malformed_placeholders_stay_literal() {
        assert_eq!(
            render("{x} {y} { z} {w", &[("x", "1")], None),
            "1 {y} { z} {w"
        );
        assert_eq!(render("{}", &[], None), "{}");
        assert_eq!(render("{{x}}", &[("x", "1")], None), "{1}");
    }

    #[test]
    fn values_are_not_rescanned() {
        assert_eq!(render("{a}", &[("a", "{b}"), ("b", "X")], None), "{b}");
    }

    #[test]
    fn validation_lists_unknown_names() {
        assert_eq!(placeholders("{a} {b} {a}"), ["a", "b"]);
        assert!(validate_template("{a} text", &["a", "b"]).is_ok());
        assert_eq!(
            validate_template("{a} {c} {d}", &["a"]),
            Err(TemplateError::UnknownPlaceholders(vec![
                "c".into(),
                "d".into()
            ]))
        );
    }
}
