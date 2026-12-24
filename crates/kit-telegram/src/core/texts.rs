//! Editable-text registry: in-code defaults per key and language, with the rules an override
//! must follow (allowed placeholders, button label width).

use std::collections::BTreeMap;

use super::{
    label::{LabelError, LabelWidth, check_label},
    template::{TemplateError, validate_template},
};

/// A language of bot texts.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Deserialize, serde::Serialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    /// Persian.
    Fa,
    /// Arabic.
    Ar,
    /// English.
    En,
}

impl Lang {
    /// Every language, in the order views and startup registration use.
    pub const ALL: [Lang; 3] = [Lang::Fa, Lang::Ar, Lang::En];

    /// The two-letter code used in the database, the API and Telegram's `language_code`.
    pub fn code(self) -> &'static str {
        match self {
            Lang::Fa => "fa",
            Lang::Ar => "ar",
            Lang::En => "en",
        }
    }

    /// The inverse of [`Lang::code`]; exact match only.
    pub fn parse(s: &str) -> Option<Lang> {
        match s {
            "fa" => Some(Lang::Fa),
            "ar" => Some(Lang::Ar),
            "en" => Some(Lang::En),
            _ => None,
        }
    }

    /// From a Telegram `language_code` (`fa`, `ar-EG`, `en-US`, ...); `default` when it is
    /// none of ours.
    pub fn from_telegram(code: Option<&str>, default: Lang) -> Lang {
        let primary = code
            .and_then(|c| c.split(['-', '_']).next())
            .unwrap_or_default();
        Lang::parse(&primary.to_ascii_lowercase()).unwrap_or(default)
    }
}

/// Stable identifier of an editable text (`btn.back`, `g.receipt`). It is the database key of staff
/// overrides: renaming one orphans them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextKey(pub &'static str);

/// One editable text: defaults, allowed `{placeholders}`, and the label width if it is a button.
#[derive(Debug, Clone, Copy)]
pub struct TextDef {
    /// Its identifier.
    pub key: TextKey,
    /// Default in Persian.
    pub fa: &'static str,
    /// Default in Arabic.
    pub ar: &'static str,
    /// Default in English.
    pub en: &'static str,
    /// Set for a button label: plain text held to this width.
    pub label: Option<LabelWidth>,
    /// Set for a text Telegram shows outside a message, such as a command description: plain
    /// text of at most this many characters.
    pub plain_max: Option<u16>,
    /// Names of the placeholders a body may use, without braces.
    pub vars: &'static [&'static str],
}

impl TextDef {
    /// The in-code text used while staff set no override.
    pub fn default_for(&self, lang: Lang) -> &'static str {
        match lang {
            Lang::Fa => self.fa,
            Lang::Ar => self.ar,
            Lang::En => self.en,
        }
    }

    /// Checks a body against this text's rules.
    pub fn validate_body(&self, body: &str) -> Result<(), TextError> {
        if body.trim().is_empty() {
            return Err(TextError::Empty);
        }
        if body.chars().count() > MAX_TEXT_CHARS {
            return Err(TextError::TooLong);
        }
        validate_template(body, self.vars)?;
        if let Some(max) = self.plain_max {
            return if body.trim().chars().count() > usize::from(max) {
                Err(TextError::PlainTooLong)
            } else {
                Ok(())
            };
        }
        // A button label is plain text (no parse mode): `&` and `<` are ordinary characters.
        match self.label {
            Some(width) => check_label(body, width)?,
            None => validate_html(body)?,
        }
        Ok(())
    }
}

/// Telegram's message limit.
pub const MAX_TEXT_CHARS: usize = 4096;

/// Why a body is refused. Each variant maps to a `bot_text_*` field code of the staff API.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TextError {
    /// Nothing but white space.
    #[error("text is empty")]
    Empty,
    /// Over [`MAX_TEXT_CHARS`].
    #[error("text is longer than {MAX_TEXT_CHARS} characters")]
    TooLong,
    /// Over [`TextDef::plain_max`].
    #[error("a command description is too long")]
    PlainTooLong,
    /// A placeholder the text does not have.
    #[error(transparent)]
    Template(#[from] TemplateError),
    /// Not valid Telegram HTML ([`validate_html`]).
    #[error("text is not valid Telegram HTML")]
    Html,
    /// A label that is empty or too wide.
    #[error(transparent)]
    Label(#[from] LabelError),
}

/// Checks that `body` is valid Telegram HTML (parse mode `HTML`): only the supported tags, properly
/// nested and closed, with `&` starting a known entity and no bare `<`. `{placeholders}` are plain
/// text here.
pub fn validate_html(body: &str) -> Result<(), TextError> {
    check_html(body).ok_or(TextError::Html)
}

fn check_html(s: &str) -> Option<()> {
    let mut stack: Vec<String> = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        if rest.starts_with('<') {
            let (tag, len) = parse_tag(rest)?;
            match tag {
                Tag::Close(name) => {
                    if stack.pop()? != name {
                        return None;
                    }
                }
                Tag::Open(name, attrs) => {
                    check_attrs(&name, &attrs)?;
                    stack.push(name);
                }
            }
            i += len;
        } else if rest.starts_with('&') {
            i += entity_len(rest)?;
        } else {
            i += rest.chars().next()?.len_utf8();
        }
    }
    stack.is_empty().then_some(())
}

enum Tag {
    Open(String, Vec<(String, Option<String>)>),
    Close(String),
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// Length in bytes of the entity at the start of `s` (which starts with `&`).
fn entity_len(s: &str) -> Option<usize> {
    for named in ["&lt;", "&gt;", "&amp;", "&quot;"] {
        if s.starts_with(named) {
            return Some(named.len());
        }
    }
    let num = s.strip_prefix("&#")?;
    let (digits, radix) = match num.strip_prefix(['x', 'X']) {
        Some(hex) => (hex, 16),
        None => (num, 10),
    };
    let end = digits.find(';')?;
    let code = u32::from_str_radix(&digits[..end], radix).ok()?;
    if !digits[..end].chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    char::from_u32(code)?;
    Some(s.len() - digits.len() + end + 1)
}

/// Parses one tag at the start of `s` (which starts with `<`); returns it and its byte length.
fn parse_tag(s: &str) -> Option<(Tag, usize)> {
    let body = &s[1..];
    if let Some(close) = body.strip_prefix('/') {
        let name_len = close
            .find(|c: char| !is_name_char(c))
            .unwrap_or(close.len());
        if name_len == 0 || !close[name_len..].starts_with('>') {
            return None;
        }
        let name = close[..name_len].to_ascii_lowercase();
        return Some((Tag::Close(name), 2 + name_len + 1));
    }
    let name_len = body.find(|c: char| !is_name_char(c)).unwrap_or(body.len());
    if name_len == 0 {
        return None;
    }
    let name = body[..name_len].to_ascii_lowercase();
    let mut attrs = Vec::new();
    let mut pos = 1 + name_len;
    loop {
        let after = &s[pos..];
        let trimmed = after.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let spaced = trimmed.len() != after.len();
        pos += after.len() - trimmed.len();
        if trimmed.starts_with('>') {
            return Some((Tag::Open(name, attrs), pos + 1));
        }
        if !spaced {
            return None;
        }
        let attr_len = trimmed
            .find(|c: char| !is_name_char(c))
            .unwrap_or(trimmed.len());
        if attr_len == 0 {
            return None;
        }
        let attr = trimmed[..attr_len].to_ascii_lowercase();
        pos += attr_len;
        let after_name = &s[pos..];
        let Some(value_start) = after_name.strip_prefix('=') else {
            attrs.push((attr, None));
            continue;
        };
        let quote = value_start
            .chars()
            .next()
            .filter(|c| matches!(c, '"' | '\''))?;
        let value_body = &value_start[1..];
        let end = value_body.find(quote)?;
        let value = &value_body[..end];
        let mut j = 0;
        while j < value.len() {
            match value.as_bytes()[j] {
                b'<' => return None,
                b'&' => j += entity_len(&value[j..])?,
                _ => j += 1,
            }
        }
        attrs.push((attr, Some(value.to_owned())));
        pos += 1 + 1 + end + 1;
    }
}

fn check_attrs(name: &str, attrs: &[(String, Option<String>)]) -> Option<()> {
    let one = |attr: &str| -> Option<&str> {
        match attrs {
            [(n, Some(v))] if n == attr => Some(v),
            _ => None,
        }
    };
    match name {
        "b" | "strong" | "i" | "em" | "u" | "ins" | "s" | "strike" | "del" | "tg-spoiler"
        | "code" | "pre" => attrs.is_empty().then_some(()),
        "span" => (one("class")? == "tg-spoiler").then_some(()),
        "a" => {
            let href = one("href")?.to_ascii_lowercase();
            ["http://", "https://", "tg://"]
                .iter()
                .any(|scheme| href.strip_prefix(scheme).is_some_and(|r| !r.is_empty()))
                .then_some(())
        }
        "blockquote" => match attrs {
            [] => Some(()),
            [(n, None)] if n == "expandable" => Some(()),
            _ => None,
        },
        "tg-emoji" => {
            let id = one("emoji-id")?;
            (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit())).then_some(())
        }
        _ => None,
    }
}

/// All texts a bot can render, built once at startup from the in-code definitions; lookup is by
/// key.
#[derive(Debug, Clone)]
pub struct TextRegistry {
    defs: BTreeMap<&'static str, TextDef>,
}

impl TextRegistry {
    /// Later definitions of the same key replace earlier ones.
    pub fn new(defs: &[TextDef]) -> Self {
        Self {
            defs: defs.iter().map(|d| (d.key.0, *d)).collect(),
        }
    }

    /// The definition of `key`; `None` means the key is not editable (and not renderable).
    pub fn get(&self, key: &str) -> Option<&TextDef> {
        self.defs.get(key)
    }

    /// All definitions, ordered by key (the order of the staff list and its paging).
    pub fn iter(&self) -> impl Iterator<Item = &TextDef> {
        self.defs.values()
    }

    /// Number of distinct keys.
    pub fn len(&self) -> usize {
        self.defs.len()
    }

    /// Whether no text is registered.
    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    /// Every default in every language must satisfy its own rules (placeholders, label width).
    /// Returns `(key, lang, error)` for each violation; run it in the app's tests.
    pub fn validate_defaults(&self) -> Vec<(&'static str, Lang, TextError)> {
        let mut bad = Vec::new();
        for d in self.defs.values() {
            for lang in Lang::ALL {
                if let Err(e) = d.validate_body(d.default_for(lang)) {
                    bad.push((d.key.0, lang, e));
                }
            }
        }
        bad
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFS: &[TextDef] = &[
        TextDef {
            key: TextKey("menu.buy"),
            fa: "🛒 خرید",
            ar: "🛒 شراء",
            en: "🛒 Buy",
            label: Some(LabelWidth::Half),
            plain_max: None,
            vars: &[],
        },
        TextDef {
            key: TextKey("wallet.balance"),
            fa: "موجودی: {amount}",
            ar: "الرصيد: {amount}",
            en: "Balance: {amount}",
            label: None,
            plain_max: None,
            vars: &["amount"],
        },
    ];

    #[test]
    fn good_defaults_pass() {
        let r = TextRegistry::new(DEFS);
        assert_eq!(r.len(), 2);
        assert!(r.validate_defaults().is_empty());
    }

    #[test]
    fn bad_defaults_are_reported_per_language() {
        const BAD: &[TextDef] = &[TextDef {
            key: TextKey("k"),
            fa: "این برچسب خیلی بلند است",
            ar: "ok",
            en: "{nope}",
            label: Some(LabelWidth::Half),
            plain_max: None,
            vars: &[],
        }];
        let bad = TextRegistry::new(BAD).validate_defaults();
        let langs: Vec<Lang> = bad.iter().map(|b| b.1).collect();
        assert_eq!(langs, [Lang::Fa, Lang::En]);
    }

    #[test]
    fn a_plain_text_has_its_own_limit_and_no_html() {
        let d = TextDef {
            plain_max: Some(5),
            vars: &[],
            ..DEFS[1]
        };
        assert!(d.validate_body("a < b").is_ok());
        assert_eq!(d.validate_body("abcdef"), Err(TextError::PlainTooLong));
    }

    #[test]
    fn body_validation() {
        let d = DEFS[1];
        assert!(d.validate_body("x {amount}").is_ok());
        assert_eq!(d.validate_body(" "), Err(TextError::Empty));
        assert!(matches!(
            d.validate_body("{who}"),
            Err(TextError::Template(_))
        ));
        assert_eq!(d.validate_body(&"a".repeat(4097)), Err(TextError::TooLong));
        assert!(matches!(
            DEFS[0].validate_body("یک برچسب بسیار بلند و طولانی"),
            Err(TextError::Label(_))
        ));
    }

    #[test]
    fn html_good_cases() {
        for ok in [
            "plain text",
            "<b>bold</b> and <i>it</i> <u>u</u> <s>s</s> <del>d</del> <strike>x</strike>",
            "<strong>a</strong><em>b</em><ins>c</ins>",
            "<b>a <i>b <u>c</u></i></b>",
            "<span class=\"tg-spoiler\">hidden</span> <tg-spoiler>hidden</tg-spoiler>",
            "<a href=\"https://example.com/x?a=1&amp;b=2\">link</a>",
            "<a href='tg://user?id=1'>me</a> <a href=\"HTTP://E.COM\">x</a>",
            "<code>x</code> <pre>y</pre> <pre><code>z</code></pre>",
            "<blockquote>q</blockquote><blockquote expandable>q</blockquote>",
            "<tg-emoji emoji-id=\"5368324170671202286\">👍</tg-emoji>",
            "&lt; &gt; &amp; &quot; &#60; &#x3C; &#X1F600;",
            "Hi <b>{name}</b> {a}{b} > 3",
            "سلام <b>{name}</b> 👋",
        ] {
            assert_eq!(validate_html(ok), Ok(()), "{ok}");
        }
    }

    #[test]
    fn html_bad_cases() {
        for bad in [
            "<b>open",
            "close</b>",
            "<b><i>x</b></i>",
            "<b>x</i>",
            "<script>x</script>",
            "<p>x</p>",
            "<br/>",
            "<b/>",
            "a < b",
            "<3",
            "<",
            "x <",
            "<b",
            "</b",
            "</ b>",
            "< b>",
            "<b class=\"x\">x</b>",
            "<b >x</b >",
            "<span>x</span>",
            "<span class=\"other\">x</span>",
            "<span class=\"tg-spoiler\" id=\"a\">x</span>",
            "<a>x</a>",
            "<a href=\"\">x</a>",
            "<a href=\"javascript:alert(1)\">x</a>",
            "<a href=\"ftp://x\">x</a>",
            "<a href=\"https://x\" title=\"t\">x</a>",
            "<a href=\"https://x\" href=\"https://y\">x</a>",
            "<a href=https://x>x</a>",
            "<a href=\"https://x?a=1&b=2\">x</a>",
            "<a href=\"https://x\"class=\"a\">x</a>",
            "<a href=\"https://x>x</a>",
            "<code class=\"language-rust\">x</code>",
            "<blockquote open>x</blockquote>",
            "<blockquote expandable=\"1\">x</blockquote>",
            "<tg-emoji>x</tg-emoji>",
            "<tg-emoji emoji-id=\"abc\">x</tg-emoji>",
            "<tg-emoji emoji-id=\"\">x</tg-emoji>",
            "Q&A",
            "a & b",
            "&nbsp;",
            "&amp",
            "&#;",
            "&#xZZ;",
            "&#1114112;",
            "&lt",
        ] {
            assert_eq!(validate_html(bad), Err(TextError::Html), "{bad}");
        }
    }

    #[test]
    fn body_validation_checks_html() {
        let d = DEFS[1];
        assert_eq!(d.validate_body("<b>{amount}"), Err(TextError::Html));
        assert!(d.validate_body("<b>{amount}</b>").is_ok());
    }

    #[test]
    fn button_labels_are_plain_text_not_html() {
        let button = DEFS[0];
        assert!(button.validate_body("Q&A").is_ok());
        assert!(button.validate_body("a < b").is_ok());
        // The width rule still applies, and message texts still must be valid HTML.
        assert!(matches!(
            button.validate_body("a very long button label"),
            Err(TextError::Label(_))
        ));
        assert_eq!(DEFS[1].validate_body("Q&A"), Err(TextError::Html));
    }

    #[test]
    fn lang_from_telegram_code() {
        assert_eq!(Lang::from_telegram(Some("ar-EG"), Lang::Fa), Lang::Ar);
        assert_eq!(Lang::from_telegram(Some("EN"), Lang::Fa), Lang::En);
        assert_eq!(Lang::from_telegram(Some("ru"), Lang::En), Lang::En);
        assert_eq!(Lang::from_telegram(None, Lang::Fa), Lang::Fa);
    }
}
