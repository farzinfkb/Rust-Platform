//! The template catalog (what can be customised, with the default texts) and the tiny template
//! language: plain text with `{{name}}` placeholders and nothing else (no logic, no markup, no
//! includes). Variables come from a per-entry allow-list declared here, so a template can never
//! reach anything the code did not hand out.

use serde::{Deserialize, Serialize};

use crate::preferences::{CAT_MARKETING, CAT_SECURITY, CategoryDef};

/// Longest body of any template (database check as well).
pub const MAX_BODY_CHARS: usize = 5000;
/// Longest e-mail subject.
pub const MAX_SUBJECT_CHARS: usize = 200;
/// Telegram refuses messages above 4096 characters; stay below.
pub const MAX_TELEGRAM_BODY_CHARS: usize = 4000;

/// The module's own event: the login-code message. Every other event key belongs to the app.
pub const AUTH_OTP: &str = "auth.otp";

/// The channel a customisable message is written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// E-mail, with a subject and a body.
    Email,
    /// Telegram message, body only.
    Telegram,
}

impl Channel {
    /// Stable name, as serialized and stored.
    pub fn key(self) -> &'static str {
        match self {
            Channel::Email => "email",
            Channel::Telegram => "telegram",
        }
    }

    /// Inverse of [`Channel::key`]; `None` for any other string.
    pub fn parse(s: &str) -> Option<Channel> {
        match s {
            "email" => Some(Channel::Email),
            "telegram" => Some(Channel::Telegram),
            _ => None,
        }
    }

    /// Body length cap of the channel.
    pub fn max_body_chars(self) -> usize {
        match self {
            Channel::Email => MAX_BODY_CHARS,
            Channel::Telegram => MAX_TELEGRAM_BODY_CHARS,
        }
    }

    /// Whether messages of this channel have a subject (only e-mail does).
    pub fn has_subject(self) -> bool {
        self == Channel::Email
    }
}

/// A static text in the three panel languages (Persian is the fallback of the API).
#[derive(Debug, Clone, Copy)]
pub struct Text {
    /// Persian text.
    pub fa: &'static str,
    /// English text.
    pub en: &'static str,
    /// Arabic text.
    pub ar: &'static str,
}

impl Text {
    /// The text in locale `l`.
    pub fn get(&self, l: kit_http::i18n::Locale) -> &'static str {
        use kit_http::i18n::Locale;
        match l {
            Locale::Fa => self.fa,
            Locale::En => self.en,
            Locale::Ar => self.ar,
        }
    }
}

/// Builds a [`Text`] from its three languages, in the order Persian, English, Arabic.
pub const fn text(fa: &'static str, en: &'static str, ar: &'static str) -> Text {
    Text { fa, en, ar }
}

/// One variable a template may use.
#[derive(Debug, Clone, Copy)]
pub struct Var {
    /// Placeholder name, written `{{name}}`: a lowercase ASCII letter, then lowercase letters,
    /// digits or `_`, at most 32 characters.
    pub name: &'static str,
    /// What the value is, shown to staff who edit templates.
    pub description: Text,
    /// Example value for the preview (Persian digits where the real text uses them).
    pub sample: &'static str,
    /// Example value for the preview of `fa` entries.
    pub sample_fa: &'static str,
    /// The body must contain it (saving without it is refused).
    pub required: bool,
    /// Never allowed in the subject (subjects show up in lock screens and mail lists).
    pub secret: bool,
}

/// An optional, non-secret variable with the same preview sample in every language. Set the other
/// fields with struct syntax when that is not enough.
pub const fn var(name: &'static str, description: Text, sample: &'static str) -> Var {
    Var {
        name,
        description,
        sample,
        sample_fa: sample,
        required: false,
        secret: false,
    }
}

/// One customisable message: event × channel × locale with its default text.
#[derive(Debug)]
pub struct Entry {
    /// Event key, at most 64 characters (checked by [`check_catalog`]).
    pub event: &'static str,
    /// Channel the text is for.
    pub channel: Channel,
    /// Language of the text: `fa`, `en` or `ar`.
    pub locale: &'static str,
    /// What the message is, shown to staff.
    pub description: Text,
    /// E-mail only.
    pub subject: Option<&'static str>,
    /// Default body, with `{{name}}` placeholders.
    pub body: &'static str,
    /// The only placeholders the subject and body may use.
    pub vars: &'static [Var],
}

impl Entry {
    /// The allowed variable called `name`; `None` when the entry does not have it.
    pub fn var(&self, name: &str) -> Option<&'static Var> {
        self.vars.iter().find(|v| v.name == name)
    }

    /// Sample values for the preview.
    pub fn samples(&self) -> Vec<(&'static str, String)> {
        self.vars
            .iter()
            .map(|v| {
                let s = if self.locale == "fa" {
                    v.sample_fa
                } else {
                    v.sample
                };
                (v.name, s.to_owned())
            })
            .collect()
    }
}

const OTP_VARS: &[Var] = &[
    var(
        "brand",
        text(
            "نام برند سایت",
            "Site brand name",
            "اسم العلامة التجارية للموقع",
        ),
        "Acme",
    ),
    Var {
        name: "code",
        description: text(
            "کد یک‌بارمصرف ورود (الزامی: پیام بدون آن بی‌فایده است)",
            "The one-time login code (required: a message without it is useless)",
            "رمز الدخول لمرة واحدة (مطلوب: الرسالة بدونه عديمة الفائدة)",
        ),
        sample: "123456",
        sample_fa: "123456",
        required: true,
        secret: true,
    },
    Var {
        name: "valid_minutes",
        description: text(
            "چند دقیقه کد معتبر می‌ماند",
            "How many minutes the code stays valid",
            "عدد الدقائق التي يبقى فيها الرمز صالحاً",
        ),
        sample: "2",
        sample_fa: "۲",
        required: false,
        secret: false,
    },
];

/// The module's own messages (the login code), listed before the app's entries. Defaults are
/// what the code sends when no override exists.
pub static OWN_ENTRIES: &[Entry] = &[
    Entry {
        event: AUTH_OTP,
        channel: Channel::Email,
        locale: "fa",
        description: text(
            "ایمیل کد ورود، بخش فارسی (ایمیل هر دو زبان را دارد؛ بخش اول به زبان کاربر است)",
            "Login code e-mail, Persian block (the mail carries both languages; the first block follows the user's locale)",
            "رسالة رمز الدخول، القسم الفارسي (تحمل الرسالة اللغتين؛ القسم الأول بلغة المستخدم)",
        ),
        subject: Some("کد ورود {{brand}}"),
        body: "کد ورود شما به {{brand}}:\n\n{{code}}\n\nاین کد تا {{valid_minutes}} دقیقه معتبر است.\nاگر شما این کد را درخواست نکرده‌اید، این ایمیل را نادیده بگیرید.",
        vars: OTP_VARS,
    },
    Entry {
        event: AUTH_OTP,
        channel: Channel::Email,
        locale: "en",
        description: text(
            "ایمیل کد ورود، بخش انگلیسی (ایمیل هر دو زبان را دارد؛ بخش اول به زبان کاربر است)",
            "Login code e-mail, English block (the mail carries both languages; the first block follows the user's locale)",
            "رسالة رمز الدخول، القسم الإنجليزي (تحمل الرسالة اللغتين؛ القسم الأول بلغة المستخدم)",
        ),
        subject: Some("{{brand}} sign-in code"),
        body: "Your {{brand}} sign-in code:\n\n{{code}}\n\nThis code is valid for {{valid_minutes}} minutes.\nIf you did not ask for it, ignore this email.",
        vars: OTP_VARS,
    },
];

/// What the app tells the module about its messages: the customisable entries, the preference
/// categories and which category an event belongs to. One `static` per app.
pub struct NotifyCatalog {
    /// The app's messages (event x channel x locale with the default text). The module adds
    /// [`OWN_ENTRIES`] in front.
    pub entries: &'static [Entry],
    /// Preference categories in display order. Must contain [`CAT_SECURITY`] (locked) and
    /// [`CAT_MARKETING`] (opt-in, not locked): the login code and campaigns use them.
    pub categories: &'static [CategoryDef],
    /// Category of an app event or template key; `None` for staff-only and internal events.
    /// The module answers [`AUTH_OTP`] itself ([`CAT_SECURITY`]).
    pub category_of: fn(&str) -> Option<&'static str>,
}

impl NotifyCatalog {
    /// Every entry: the module's own, then the app's.
    pub fn all(&self) -> impl Iterator<Item = &'static Entry> + use<> {
        OWN_ENTRIES.iter().chain(self.entries.iter())
    }

    /// The entry of one event, channel and locale; `None` when there is none (no locale fallback).
    pub fn find(&self, event: &str, channel: Channel, locale: &str) -> Option<&'static Entry> {
        self.all()
            .find(|e| e.event == event && e.channel == channel && e.locale == locale)
    }

    /// The preference category with this key; `None` when the catalog has none.
    pub fn category(&self, key: &str) -> Option<&'static CategoryDef> {
        self.categories.iter().find(|c| c.key == key)
    }

    /// The category of an outbox event kind or template event key; `None` for staff-only and
    /// internal events (never customer messages).
    pub fn category_of_event(&self, kind: &str) -> Option<&'static str> {
        if kind == AUTH_OTP {
            return Some(CAT_SECURITY);
        }
        (self.category_of)(kind)
    }
}

/// Finds one of the module's own entries (no app catalog needed: the login-code mail).
pub(crate) fn find_own(event: &str, channel: Channel, locale: &str) -> Option<&'static Entry> {
    OWN_ENTRIES
        .iter()
        .find(|e| e.event == event && e.channel == channel && e.locale == locale)
}

/// Checks an app catalog: unique keys, every default valid and renderable with its samples and
/// within its channel's limits, no app entry for [`AUTH_OTP`], unique category keys, the two
/// module categories with their flags, and every entry's event in a known category or none.
/// Apps call it in a test.
///
/// # Errors
///
/// A sentence for the developer about the first problem found.
pub fn check_catalog(c: &NotifyCatalog) -> Result<(), String> {
    let all: Vec<&Entry> = c.all().collect();
    for (i, a) in all.iter().enumerate() {
        if a.event.is_empty() || a.event.chars().count() > 64 {
            return Err(format!("event key length: {:?}", a.event));
        }
        if !matches!(a.locale, "fa" | "en" | "ar") {
            return Err(format!("{}: locale {:?}", a.event, a.locale));
        }
        for b in &all[i + 1..] {
            if (a.event, a.channel, a.locale) == (b.event, b.channel, b.locale) {
                return Err(format!(
                    "duplicate entry {} {} {}",
                    a.event,
                    a.channel.key(),
                    a.locale
                ));
            }
        }
        let checked = validate(a, a.subject, a.body)
            .map_err(|i| format!("{} {} {}: {i:?}", a.event, a.channel.key(), a.locale))?;
        if checked.body != a.body {
            return Err(format!("{}: default body is not normalized", a.event));
        }
        let samples = a.samples();
        let values: Vec<(&str, &str)> = samples.iter().map(|(k, v)| (*k, v.as_str())).collect();
        render(a.body, &values).map_err(|e| format!("{}: {e:?}", a.event))?;
        if let Some(s) = a.subject {
            render(s, &values).map_err(|e| format!("{}: {e:?}", a.event))?;
        }
    }
    if c.entries.iter().any(|e| e.event == AUTH_OTP) {
        return Err("auth.otp belongs to the module".into());
    }
    for (i, a) in c.categories.iter().enumerate() {
        if a.key.is_empty() || a.key.len() > 32 {
            return Err(format!("category key length: {:?}", a.key));
        }
        if c.categories[i + 1..].iter().any(|b| b.key == a.key) {
            return Err(format!("duplicate category {}", a.key));
        }
        if a.locked && a.opt_in {
            return Err(format!("category {} is both locked and opt-in", a.key));
        }
    }
    match c.category(CAT_SECURITY) {
        Some(d) if d.locked => {}
        _ => return Err("missing locked category security".into()),
    }
    match c.category(CAT_MARKETING) {
        Some(d) if d.opt_in && !d.locked => {}
        _ => return Err("missing opt-in category marketing".into()),
    }
    for e in &all {
        if let Some(k) = c.category_of_event(e.event)
            && c.category(k).is_none()
        {
            return Err(format!("{}: unknown category {k}", e.event));
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ language

/// Why a template is not acceptable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TemplateError {
    /// `{{` without `}}`, or a lone `}}`.
    Syntax,
    /// A placeholder that is not on the allow-list (or is not even a name).
    UnknownVariable(String),
}

enum Piece<'a> {
    Text(&'a str),
    Var(&'a str),
}

fn valid_name(n: &str) -> bool {
    let mut chars = n.chars();
    n.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// What shows up in an error for a bad placeholder: harmless characters only, bounded.
fn shown(n: &str) -> String {
    n.chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
}

fn parse(t: &str) -> Result<Vec<Piece<'_>>, TemplateError> {
    let mut out = Vec::new();
    let mut rest = t;
    while !rest.is_empty() {
        let open = rest.find("{{");
        let close = rest.find("}}");
        match (open, close) {
            (None, None) => {
                out.push(Piece::Text(rest));
                break;
            }
            (Some(o), c) if c.is_none_or(|c| o < c) => {
                if o > 0 {
                    out.push(Piece::Text(&rest[..o]));
                }
                let after = &rest[o + 2..];
                let end = after.find("}}").ok_or(TemplateError::Syntax)?;
                let name = after[..end].trim();
                if !valid_name(name) {
                    return Err(TemplateError::UnknownVariable(shown(name)));
                }
                out.push(Piece::Var(name));
                rest = &after[end + 2..];
            }
            _ => return Err(TemplateError::Syntax),
        }
    }
    Ok(out)
}

/// Names a template uses (in order, repeated names once), or the first syntax/name problem.
pub(crate) fn variables_used(t: &str) -> Result<Vec<String>, TemplateError> {
    let mut seen: Vec<String> = Vec::new();
    for p in parse(t)? {
        if let Piece::Var(n) = p
            && !seen.iter().any(|s| s == n)
        {
            seen.push(n.to_owned());
        }
    }
    Ok(seen)
}

/// Fills the placeholders. A placeholder without a value is an error; values are inserted as
/// they are (one pass: a value containing `{{x}}` is not expanded again).
pub(crate) fn render(t: &str, values: &[(&str, &str)]) -> Result<String, TemplateError> {
    let mut out = String::with_capacity(t.len() + 32);
    for p in parse(t)? {
        match p {
            Piece::Text(s) => out.push_str(s),
            Piece::Var(n) => match values.iter().find(|(k, _)| *k == n) {
                Some((_, v)) => out.push_str(v),
                None => return Err(TemplateError::UnknownVariable(n.to_owned())),
            },
        }
    }
    Ok(out)
}

/// A checked template field, ready to be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checked {
    pub subject: Option<String>,
    pub body: String,
}

/// One validation problem: `(field, code, variable)`.
pub(crate) type Issue = (&'static str, &'static str, Option<String>);

/// CRLF to LF, outer whitespace trimmed.
pub(crate) fn normalize(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_owned()
}

fn has_bad_control(s: &str, allow_newline: bool) -> bool {
    s.chars()
        .any(|c| c.is_control() && !(allow_newline && (c == '\n' || c == '\t')))
}

/// Full validation of a subject and body for an entry. Returns every problem found.
pub(crate) fn validate(
    entry: &Entry,
    subject: Option<&str>,
    body: &str,
) -> Result<Checked, Vec<Issue>> {
    let mut issues: Vec<Issue> = Vec::new();
    let body = normalize(body);
    let subject = subject.map(normalize).filter(|s| !s.is_empty());

    // Body: presence, length, characters.
    if body.is_empty() {
        issues.push(("body", "template_required", None));
    } else if body.chars().count() > entry.channel.max_body_chars() {
        issues.push(("body", "template_too_long", None));
    } else if has_bad_control(&body, true) {
        issues.push(("body", "template_invalid", None));
    }
    // Subject: e-mail only, one line.
    match (&subject, entry.channel.has_subject()) {
        (None, true) => issues.push(("subject", "template_required", None)),
        (Some(_), false) => issues.push(("subject", "template_subject_not_allowed", None)),
        (Some(s), true) => {
            if s.chars().count() > MAX_SUBJECT_CHARS {
                issues.push(("subject", "template_too_long", None));
            } else if has_bad_control(s, false) {
                issues.push(("subject", "template_invalid", None));
            }
        }
        (None, false) => {}
    }
    // Placeholders.
    if !body.is_empty() {
        check_vars(entry, "body", &body, false, &mut issues);
        // Required variables must be present when the body parses.
        if let Ok(used) = variables_used(&body) {
            for v in entry.vars.iter().filter(|v| v.required) {
                if !used.iter().any(|u| u == v.name) {
                    issues.push(("body", "template_missing_variable", Some(v.name.to_owned())));
                }
            }
        }
    }
    if let Some(s) = &subject {
        check_vars(entry, "subject", s, true, &mut issues);
    }
    if issues.is_empty() {
        Ok(Checked { subject, body })
    } else {
        Err(issues)
    }
}

fn check_vars(entry: &Entry, field: &'static str, text: &str, subject: bool, out: &mut Vec<Issue>) {
    match variables_used(text) {
        Err(TemplateError::Syntax) => out.push((field, "template_syntax", None)),
        Err(TemplateError::UnknownVariable(n)) => {
            out.push((field, "template_unknown_variable", Some(n)));
        }
        Ok(used) => {
            for n in used {
                let allowed = entry.var(&n).is_some_and(|v| !(subject && v.secret));
                if !allowed {
                    out.push((field, "template_unknown_variable", Some(shown(&n))));
                }
            }
        }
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
    fn placeholders_render_in_one_pass() {
        assert_eq!(
            render("a {{x}} b {{ y }}", &[("x", "1"), ("y", "{{x}}")]).unwrap(),
            "a 1 b {{x}}"
        );
        assert_eq!(render("{{x}}{{x}}", &[("x", "ab")]).unwrap(), "abab");
        assert_eq!(
            render("{{z}}", &[("x", "1")]),
            Err(TemplateError::UnknownVariable("z".into()))
        );
        assert_eq!(render("{ x } {", &[]).unwrap(), "{ x } {");
    }

    #[test]
    fn syntax_problems() {
        for bad in ["{{x", "x}}", "}} {{x}}", "{{x}} {{"] {
            assert_eq!(
                render(bad, &[("x", "1")]),
                Err(TemplateError::Syntax),
                "{bad}"
            );
        }
        for bad in [
            "{{ }}",
            "{{a b}}",
            "{{A}}",
            "{{x.y}}",
            "{{{x}}}",
            "{{1x}}",
            "{{ x() }}",
        ] {
            assert!(
                matches!(variables_used(bad), Err(TemplateError::UnknownVariable(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn every_default_is_valid_and_renders_with_its_samples() {
        for e in OWN_ENTRIES {
            let checked = validate(e, e.subject, e.body)
                .unwrap_or_else(|i| panic!("{} {} {}: {i:?}", e.event, e.channel.key(), e.locale));
            assert_eq!(checked.body, e.body);
            let samples = e.samples();
            let values: Vec<(&str, &str)> = samples.iter().map(|(k, v)| (*k, v.as_str())).collect();
            render(e.body, &values).unwrap();
            if let Some(s) = e.subject {
                render(s, &values).unwrap();
            }
            assert!(e.body.chars().count() <= e.channel.max_body_chars());
        }
    }

    #[test]
    fn catalog_keys_are_unique() {
        for (i, a) in OWN_ENTRIES.iter().enumerate() {
            for b in &OWN_ENTRIES[i + 1..] {
                assert!(
                    (a.event, a.channel, a.locale) != (b.event, b.channel, b.locale),
                    "{}",
                    a.event
                );
            }
        }
    }

    #[test]
    fn otp_needs_the_code_and_keeps_it_out_of_the_subject() {
        let e = find_own(AUTH_OTP, Channel::Email, "en").unwrap();
        let issues = validate(e, Some("Hi {{brand}}"), "no code here").unwrap_err();
        assert!(issues.contains(&("body", "template_missing_variable", Some("code".into()))));
        let issues = validate(e, Some("Code {{code}}"), "{{code}}").unwrap_err();
        assert!(issues.contains(&("subject", "template_unknown_variable", Some("code".into()))));
        assert!(validate(e, Some("Hi"), "{{code}} please").is_ok());
    }

    #[test]
    fn unknown_variables_and_caps() {
        const VARS: &[Var] = &[var("n", text("n", "n", "n"), "1")];
        let e = &Entry {
            event: "x.y",
            channel: Channel::Telegram,
            locale: "fa",
            description: text("d", "d", "d"),
            subject: None,
            body: "{{n}}",
            vars: VARS,
        };
        let issues = validate(e, None, "x {{password}}").unwrap_err();
        assert_eq!(
            issues,
            vec![("body", "template_unknown_variable", Some("password".into()))]
        );
        assert!(validate(e, None, &"a".repeat(4000)).is_ok());
        assert_eq!(
            validate(e, None, &"a".repeat(4001)).unwrap_err()[0].1,
            "template_too_long"
        );
        assert_eq!(
            validate(e, Some("s"), "x").unwrap_err()[0].1,
            "template_subject_not_allowed"
        );
        let mail = find_own(AUTH_OTP, Channel::Email, "fa").unwrap();
        assert_eq!(
            validate(mail, Some("a\nb"), "{{code}}").unwrap_err()[0].1,
            "template_invalid"
        );
        assert_eq!(
            validate(mail, None, "{{code}}").unwrap_err()[0].1,
            "template_required"
        );
        assert!(
            validate(
                mail,
                Some("s"),
                &format!("{{{{code}}}}{}", "a".repeat(4990))
            )
            .is_ok()
        );
        assert_eq!(
            validate(
                mail,
                Some("s"),
                &format!("{{{{code}}}}{}", "a".repeat(5000))
            )
            .unwrap_err()[0]
                .1,
            "template_too_long"
        );
    }
}
