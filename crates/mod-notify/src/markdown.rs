//! A small, safe renderer for campaign text. No raw HTML ever passes: every
//! piece of text is escaped, and the only elements produced are the ones below. Supported
//! markdown: paragraphs, `#`/`##`/`###` headings, `-`/`*` and `1.` lists, `---` rules, `**bold**`,
//! `*italic*`, `` `code` `` and `[text](https://link)` (http and https only; any other target is
//! shown as plain text). Each block yields an HTML fragment and a plain-text twin for the
//! text/plain part.

use crate::smtp::escape_html;

/// Both renderings of one body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Body {
    pub html: String,
    pub text: String,
}

const LINK_STYLE: &str = "color:#0b5fff";

/// Plain text: paragraphs on blank lines, everything escaped, single line breaks kept.
pub(crate) fn render_plain(src: &str) -> Body {
    let src = normalize(src);
    let html = paragraphs(&src)
        .map(|p| {
            format!(
                "<p style=\"margin:0 0 12px\">{}</p>",
                escape_html(p).replace('\n', "<br>")
            )
        })
        .collect();
    Body {
        html,
        text: src.trim().to_owned(),
    }
}

/// The markdown subset described in the module docs.
pub(crate) fn render_markdown(src: &str) -> Body {
    let src = normalize(src);
    let mut html = String::new();
    let mut text: Vec<String> = Vec::new();
    for block in paragraphs(&src) {
        let lines: Vec<&str> = block.lines().map(str::trim_end).collect();
        let Some(first) = lines.first().copied() else {
            continue;
        };
        if lines.len() == 1 && is_rule(first) {
            html.push_str("<hr style=\"border:0;border-top:1px solid #dddddd;margin:16px 0\">");
            text.push("----".to_owned());
        } else if let Some((level, title)) = heading(first) {
            let (h, t) = inline(title);
            let size = match level {
                1 => 22,
                2 => 19,
                _ => 16,
            };
            html.push_str(&format!(
                "<p style=\"margin:0 0 12px;font-size:{size}px;font-weight:bold\">{h}</p>"
            ));
            text.push(t);
            // Lines after a heading with no blank line are an ordinary paragraph.
            if lines.len() > 1 {
                let (h, t) = paragraph(&lines[1..]);
                html.push_str(&h);
                text.push(t);
            }
        } else if lines.iter().all(|l| bullet(l).is_some()) {
            let (h, t) = list(&lines, false);
            html.push_str(&h);
            text.push(t);
        } else if lines.iter().all(|l| numbered(l).is_some()) {
            let (h, t) = list(&lines, true);
            html.push_str(&h);
            text.push(t);
        } else {
            let (h, t) = paragraph(&lines);
            html.push_str(&h);
            text.push(t);
        }
    }
    Body {
        html,
        text: text.join("\n\n"),
    }
}

/// `\r\n` to `\n`, tabs to spaces, other control characters and spaces at the end of a line dropped:
/// a line that only looks empty is a blank line.
fn normalize(src: &str) -> String {
    let src = src.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = src.split('\n').map(str::trim_end).collect();
    lines
        .join("\n")
        .chars()
        .filter_map(|c| match c {
            '\n' => Some('\n'),
            '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

fn paragraphs(src: &str) -> impl Iterator<Item = &str> {
    src.split("\n\n").map(str::trim).filter(|p| !p.is_empty())
}

fn is_rule(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 3 && t.chars().all(|c| c == '-')
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    let rest = line.get(hashes..)?;
    ((1..=3).contains(&hashes) && rest.starts_with(' ') && !rest.trim().is_empty())
        .then(|| (hashes, rest.trim()))
}

fn bullet(line: &str) -> Option<&str> {
    let t = line.trim_start();
    t.strip_prefix("- ")
        .or_else(|| t.strip_prefix("* "))
        .map(str::trim)
        .filter(|r| !r.is_empty())
}

/// The number an item was written with, and its text.
fn numbered(line: &str) -> Option<(u32, &str)> {
    let t = line.trim_start();
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let (number, rest) = t.split_at_checked(digits)?;
    let text = rest.strip_prefix(". ")?.trim();
    (!text.is_empty()).then_some((number.parse().ok()?, text))
}

fn paragraph(lines: &[&str]) -> (String, String) {
    let mut html: Vec<String> = Vec::new();
    let mut text: Vec<String> = Vec::new();
    for l in lines {
        let (h, t) = inline(l.trim());
        html.push(h);
        text.push(t);
    }
    (
        format!("<p style=\"margin:0 0 12px\">{}</p>", html.join("<br>")),
        text.join("\n"),
    )
}

fn list(lines: &[&str], ordered: bool) -> (String, String) {
    let tag = if ordered { "ol" } else { "ul" };
    // Items with blank lines between them are lists of their own: each goes on from its number.
    let first = lines.first().and_then(|l| numbered(l)).map_or(1, |n| n.0);
    let start = match first {
        1 => String::new(),
        n => format!(" start=\"{n}\""),
    };
    let mut html = format!("<{tag}{start} style=\"margin:0 0 12px;padding-inline-start:24px\">");
    let mut text: Vec<String> = Vec::new();
    for (number, l) in (first..).zip(lines) {
        let item = if ordered {
            numbered(l).map(|n| n.1)
        } else {
            bullet(l)
        }
        .unwrap_or_default();
        let (h, t) = inline(item);
        html.push_str(&format!("<li>{h}</li>"));
        text.push(if ordered {
            format!("{number}. {t}")
        } else {
            format!("- {t}")
        });
    }
    html.push_str(&format!("</{tag}>"));
    (html, text.join("\n"))
}

/// A link target that is safe to put in `href`: http(s), no whitespace, quotes, angle brackets
/// or control characters.
pub(crate) fn safe_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && url.len() <= MAX_URL
        && !url.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | '`')
        })
}

/// Longest link target in bytes.
const MAX_URL: usize = 2_000;

/// Inline markup of one line: `(html, text)`.
fn inline(src: &str) -> (String, String) {
    let chars: Vec<char> = src.chars().collect();
    let mut html = String::new();
    let mut text = String::new();
    let mut links = Links::new(&chars);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '[' => {
                if let Some((label, url, next)) = links.at(i) {
                    let (lh, lt) = inline(&label);
                    html.push_str(&format!(
                        "<a href=\"{}\" style=\"{LINK_STYLE}\">{lh}</a>",
                        escape_html(&url)
                    ));
                    text.push_str(&format!("{lt} ({url})"));
                    i = next;
                    continue;
                }
            }
            '*' if chars.get(i + 1) == Some(&'*') => {
                if let Some(end) = find_close(&chars, i + 2, &['*', '*']) {
                    let inner: String = chars[i + 2..end].iter().collect();
                    let (h, t) = inline(&inner);
                    html.push_str(&format!("<strong>{h}</strong>"));
                    text.push_str(&t);
                    i = end + 2;
                    continue;
                }
                // An unclosed `**` stays literal (both stars), so it never opens an italic.
                html.push_str("**");
                text.push_str("**");
                i += 2;
                continue;
            }
            '*' => {
                if let Some(end) = find_close(&chars, i + 1, &['*']) {
                    let inner: String = chars[i + 1..end].iter().collect();
                    let (h, t) = inline(&inner);
                    html.push_str(&format!("<em>{h}</em>"));
                    text.push_str(&t);
                    i = end + 1;
                    continue;
                }
            }
            '`' => {
                if let Some(end) = find_close(&chars, i + 1, &['`']) {
                    let inner: String = chars[i + 1..end].iter().collect();
                    html.push_str(&format!(
                        "<code style=\"font-family:monospace\">{}</code>",
                        escape_html(&inner)
                    ));
                    text.push_str(&inner);
                    i = end + 1;
                    continue;
                }
            }
            _ => {}
        }
        let mut buf = [0u8; 4];
        let s = c.encode_utf8(&mut buf);
        html.push_str(&escape_html(s));
        text.push(c);
        i += 1;
    }
    (html, text)
}

/// The index of `pat` at or after `from`, with at least one character before it.
fn find_close(chars: &[char], from: usize, pat: &[char]) -> Option<usize> {
    let mut j = from + 1;
    while j + pat.len() <= chars.len() {
        if chars[j..j + pat.len()] == *pat {
            return Some(j);
        }
        j += 1;
    }
    None
}

/// Finds links in one line with a limited amount of work per bracket: what was looked up for one `[` is
/// kept for the next, and a target is searched no further than the longest one allowed.
struct Links<'a> {
    chars: &'a [char],
    /// The last `]` found, and the safe target that follows it with the index after its `)`.
    found: Option<(usize, Option<(String, usize)>)>,
}

impl<'a> Links<'a> {
    fn new(chars: &'a [char]) -> Self {
        Self { chars, found: None }
    }

    /// `[label](url)` starting at `at`, with a safe url: the label, the url and the index after the
    /// closing `)`. Calls come with growing `at`.
    fn at(&mut self, at: usize) -> Option<(String, String, usize)> {
        let known = self.found.as_ref().is_some_and(|(close, _)| *close > at);
        if !known {
            let close = (at + 1..self.chars.len())
                .find(|j| self.chars[*j] == ']')
                .unwrap_or(usize::MAX);
            self.found = Some((close, self.target(close)));
        }
        let (close, target) = self.found.as_ref()?;
        let (url, next) = target.as_ref()?;
        let label: String = self.chars[at + 1..*close].iter().collect();
        (!label.trim().is_empty()).then(|| (label, url.clone(), *next))
    }

    /// The `(url)` after the `]` at `close`. Brackets inside the url may come in pairs, as in
    /// `/wiki/Rust_(language)`; when they do not (within [`MAX_URL`]), the first `)` ends it.
    fn target(&self, close: usize) -> Option<(String, usize)> {
        let open = close.checked_add(1)?;
        if self.chars.get(open) != Some(&'(') {
            return None;
        }
        let (mut depth, mut first, mut end) = (0_usize, None, None);
        // The url and its two brackets.
        let near = self.chars.iter().enumerate().skip(open).take(MAX_URL + 2);
        for (j, c) in near {
            match c {
                '(' => depth += 1,
                ')' => {
                    first = first.or(Some(j));
                    depth -= 1;
                    if depth == 0 {
                        end = Some(j);
                        break;
                    }
                }
                _ => {}
            }
        }
        let read = |end: usize| -> Option<(String, usize)> {
            let url: String = self.chars[open + 1..end].iter().collect();
            let url = url.trim();
            safe_url(url).then(|| (url.to_owned(), end + 1))
        };
        end.and_then(read).or_else(|| first.and_then(read))
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )]
    use super::*;

    #[test]
    fn a_numbered_list_with_blank_lines_keeps_its_numbers() {
        let b = render_markdown("1. one\n\n2. two\n3. three\n\n- dot");
        assert_eq!(b.text, "1. one\n\n2. two\n3. three\n\n- dot");
        assert_eq!(b.html.matches("<ol start=\"2\" ").count(), 1, "{}", b.html);
        assert_eq!(b.html.matches("<ol style").count(), 1, "{}", b.html);
        assert!(b.html.contains("<ul style"), "{}", b.html);
    }

    #[test]
    fn a_line_of_spaces_is_a_blank_line() {
        for gap in [" ", "\t", "  \r", "\u{a0}"] {
            let same = |src: &str| {
                let spaced = src.replace("\n\n", &format!("\n{gap}\n"));
                for render in [render_markdown, render_plain] {
                    let (want, got) = (render(src), render(&spaced));
                    assert_eq!((want.html, want.text), (got.html, got.text), "{spaced:?}");
                }
            };
            same("- a\n\n- b");
            same("# T\n\ntext");
        }
    }

    #[test]
    fn raw_html_is_escaped_everywhere() {
        let b =
            render_markdown("<script>alert(1)</script> **<b>x</b>**\n\n# <img src=x onerror=y>");
        assert!(!b.html.contains("<script"), "{}", b.html);
        assert!(!b.html.contains("<img"), "{}", b.html);
        assert!(!b.html.contains("<b>"), "{}", b.html);
        assert!(b.html.contains("&lt;script&gt;"), "{}", b.html);
        let p = render_plain("<a href=x>y</a>");
        assert!(!p.html.contains("<a "), "{}", p.html);
    }

    #[test]
    fn only_http_links_become_anchors() {
        let b = render_markdown(
            "[ok](https://example.com/a?b=1&c=2) [bad](javascript:alert(1)) [bad2](data:text/html,x)",
        );
        assert!(
            b.html
                .contains("<a href=\"https://example.com/a?b=1&amp;c=2\""),
            "{}",
            b.html
        );
        assert_eq!(b.html.matches("<a ").count(), 1, "{}", b.html);
        assert!(
            b.text.contains("ok (https://example.com/a?b=1&c=2)"),
            "{}",
            b.text
        );
        // A quote in the target can never leave the attribute.
        let q = render_markdown("[x](https://e.com/\"onmouseover=\"y)");
        assert!(!q.html.contains("<a "), "{}", q.html);
    }

    #[test]
    fn a_link_target_may_hold_paired_brackets() {
        let href = |src: &str| {
            let html = render_markdown(src).html;
            let start = html.find("href=\"").expect("a link") + 6;
            html[start..].split('"').next().unwrap().to_owned()
        };
        for (src, url) in [
            (
                "[x](https://e.org/Rust_(language)) y",
                "https://e.org/Rust_(language)",
            ),
            ("([x](https://e.org/a))", "https://e.org/a"),
            // Not paired: the first bracket ends it, as before.
            ("[x](https://e.org/(a) y", "https://e.org/(a"),
            ("[a [x](https://e.org/b)", "https://e.org/b"),
        ] {
            assert_eq!(href(src), url, "{src}");
        }
        let two = render_markdown("[a](https://e.org/1)[b](https://e.org/2)").html;
        assert_eq!(two.matches("<a ").count(), 2, "{two}");
    }

    #[test]
    fn a_line_of_brackets_costs_no_more_than_text() {
        // Quadratic work takes minutes here.
        for tail in ["", "]", "](", "](x", "](ftp://e.org)"] {
            let src = format!("{}{tail}", "[".repeat(1_000_000));
            assert!(render_markdown(&src).text.starts_with("[["), "{tail}");
        }
        for link in ["[a](", "[a]((x)"] {
            let src = link.repeat(50_000);
            assert!(render_markdown(&src).text.starts_with(link), "{link}");
        }
    }

    #[test]
    fn blocks_and_inline() {
        let b = render_markdown(
            "# Title\n\nHello **world** and *you* and `code`\nsecond line\n\n- a\n- b\n\n1. one\n2. two\n\n---",
        );
        assert!(
            b.html.contains("font-weight:bold\">Title</p>"),
            "{}",
            b.html
        );
        assert!(b.html.contains("<strong>world</strong>"), "{}", b.html);
        assert!(b.html.contains("<em>you</em>"), "{}", b.html);
        assert!(b.html.contains("<br>second line"), "{}", b.html);
        assert!(
            b.html.contains("<ul") && b.html.contains("<li>a</li>"),
            "{}",
            b.html
        );
        assert!(
            b.html.contains("<ol") && b.html.contains("<li>two</li>"),
            "{}",
            b.html
        );
        assert!(b.html.contains("<hr"), "{}", b.html);
        assert!(
            b.text.contains("Hello world and you and code\nsecond line"),
            "{}",
            b.text
        );
        assert!(b.text.contains("- a\n- b"), "{}", b.text);
        assert!(b.text.contains("1. one\n2. two"), "{}", b.text);
    }

    #[test]
    fn unbalanced_markers_stay_literal() {
        let b = render_markdown("a ** b * c ` d [e](f");
        assert!(
            !b.html.contains("<strong>") && !b.html.contains("<em>") && !b.html.contains("<code")
        );
        assert!(b.text.contains("a ** b * c ` d [e](f"), "{}", b.text);
    }
}
