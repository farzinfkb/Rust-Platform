//! Normalisation and validation of the three groups. Pure functions, no I/O.
//!
//! Problems are collected per field (dotted paths such as `social_links.3.url` or
//! `maintenance.message.fa`) with module field codes: `setting_invalid`, `setting_too_long`,
//! `setting_too_many`, `setting_required`.

use kit_http::ApiError;
use kit_money::Currency;

use crate::model::{LocalizedText, SiteBrand, SiteCommerce, SiteContact, SiteNotice, SocialLink};

pub(crate) const MAX_SITE_NAME: usize = 80;
pub(crate) const MAX_TAGLINE: usize = 160;
pub(crate) const MAX_ADDRESS: usize = 400;
pub(crate) const MAX_HOURS: usize = 200;
pub(crate) const MAX_LEGAL_NAME: usize = 160;
pub(crate) const MAX_SENDER_NAME: usize = 80;
pub(crate) const MAX_SMS_SIGN_OFF: usize = 40;
pub(crate) const MAX_DOMAINS: usize = 10;
pub(crate) const MAX_NOTICE: usize = 1000;
pub(crate) const MAX_ANNOUNCEMENT: usize = 300;
pub(crate) const MAX_EMAIL: usize = 254;
pub(crate) const MAX_URL: usize = 500;
pub(crate) const MAX_SOCIAL_LINKS: usize = 12;
/// Largest top-up bound: 10^14 rials, far above any gateway limit and far below `i64::MAX`.
pub(crate) const MAX_TOPUP: i64 = 100_000_000_000_000;

#[derive(Default)]
struct Problems {
    fields: Vec<(String, &'static str)>,
}

impl Problems {
    fn add(&mut self, field: impl Into<String>, code: &'static str) {
        self.fields.push((field.into(), code));
    }

    fn finish(self) -> Result<(), ApiError> {
        if self.fields.is_empty() {
            return Ok(());
        }
        Err(self
            .fields
            .into_iter()
            .fold(ApiError::validation(), |e, (f, c)| e.field(f, c)))
    }
}

/// Trims, joins CRLF to LF and checks the length (in characters) and control characters.
/// `multiline` allows `\n`; every other control character is refused.
fn text(p: &mut Problems, field: &str, s: &mut String, max: usize, multiline: bool) {
    let cleaned = s.replace("\r\n", "\n");
    let cleaned = cleaned.trim();
    if cleaned
        .chars()
        .any(|c| c.is_control() && !(multiline && c == '\n'))
    {
        p.add(field, "setting_invalid");
    } else if cleaned.chars().count() > max {
        p.add(field, "setting_too_long");
    }
    *s = cleaned.to_owned();
}

fn localized(p: &mut Problems, field: &str, t: &mut LocalizedText, max: usize, multiline: bool) {
    text(p, &format!("{field}.fa"), &mut t.fa, max, multiline);
    text(p, &format!("{field}.en"), &mut t.en, max, multiline);
    text(p, &format!("{field}.ar"), &mut t.ar, max, multiline);
}

/// Blank text becomes `None`.
fn blank_to_none(v: &mut Option<String>) {
    if let Some(s) = v {
        let t = s.trim();
        if t.is_empty() {
            *v = None;
        } else if t.len() != s.len() {
            *s = t.to_owned();
        }
    }
}

pub(crate) fn brand(mut b: SiteBrand) -> Result<SiteBrand, ApiError> {
    let mut p = Problems::default();
    localized(&mut p, "site_name", &mut b.site_name, MAX_SITE_NAME, false);
    localized(&mut p, "tagline", &mut b.tagline, MAX_TAGLINE, false);
    localized(
        &mut p,
        "legal_name",
        &mut b.legal_name,
        MAX_LEGAL_NAME,
        false,
    );
    localized(
        &mut p,
        "email_sender_name",
        &mut b.email_sender_name,
        MAX_SENDER_NAME,
        false,
    );
    for (l, t) in [
        ("fa", &b.email_sender_name.fa),
        ("en", &b.email_sender_name.en),
        ("ar", &b.email_sender_name.ar),
    ] {
        if t.contains(['<', '>', '"']) {
            p.add(format!("email_sender_name.{l}"), "setting_invalid");
        }
    }
    localized(
        &mut p,
        "sms_sign_off",
        &mut b.sms_sign_off,
        MAX_SMS_SIGN_OFF,
        false,
    );
    blank_to_none(&mut b.email_sender_address);
    if let Some(a) = b.email_sender_address.as_mut() {
        *a = a.to_lowercase();
        if !valid_email(a) {
            p.add("email_sender_address", "setting_invalid");
        }
    }
    if b.domains.len() > MAX_DOMAINS {
        p.add("domains", "setting_too_many");
    }
    let mut seen = std::collections::BTreeSet::new();
    for (i, d) in b.domains.iter_mut().enumerate() {
        *d = d.trim().to_lowercase();
        if !valid_host(d) || !seen.insert(d.clone()) {
            p.add(format!("domains.{i}"), "setting_invalid");
        }
    }
    p.finish()?;
    Ok(b)
}

pub(crate) fn contact(mut c: SiteContact) -> Result<SiteContact, ApiError> {
    let mut p = Problems::default();
    blank_to_none(&mut c.support_email);
    if let Some(e) = c.support_email.as_mut() {
        *e = e.to_lowercase();
        if !valid_email(e) {
            p.add("support_email", "setting_invalid");
        }
    }
    blank_to_none(&mut c.support_phone);
    if let Some(ph) = c.support_phone.as_deref()
        && !valid_e164(ph)
    {
        p.add("support_phone", "setting_invalid");
    }
    localized(&mut p, "address", &mut c.address, MAX_ADDRESS, true);
    localized(
        &mut p,
        "working_hours",
        &mut c.working_hours,
        MAX_HOURS,
        true,
    );
    if c.social_links.len() > MAX_SOCIAL_LINKS {
        p.add("social_links", "setting_too_many");
    }
    for (i, link) in c.social_links.iter_mut().enumerate() {
        let SocialLink { url, .. } = link;
        *url = url.trim().to_owned();
        if url.chars().count() > MAX_URL {
            p.add(format!("social_links.{i}.url"), "setting_too_long");
        } else if !valid_https_url(url) {
            p.add(format!("social_links.{i}.url"), "setting_invalid");
        }
    }
    p.finish()?;
    Ok(c)
}

fn notice(p: &mut Problems, field: &str, n: &mut SiteNotice, max: usize, multiline: bool) {
    localized(
        p,
        &format!("{field}.message"),
        &mut n.message,
        max,
        multiline,
    );
}

pub(crate) fn commerce(mut c: SiteCommerce) -> Result<SiteCommerce, ApiError> {
    let mut p = Problems::default();
    notice(&mut p, "maintenance", &mut c.maintenance, MAX_NOTICE, true);
    notice(
        &mut p,
        "orders_paused",
        &mut c.orders_paused,
        MAX_NOTICE,
        true,
    );
    notice(
        &mut p,
        "announcement",
        &mut c.announcement,
        MAX_ANNOUNCEMENT,
        false,
    );
    if c.announcement.enabled && c.announcement.message.is_empty() {
        p.add("announcement.message", "setting_required");
    }
    let mut bound = |field: &str, m: &Option<kit_money::Money>| -> Option<i64> {
        let m = m.as_ref()?;
        if m.currency != Currency::Irr || m.minor <= 0 || m.minor > MAX_TOPUP {
            p.add(field, "setting_invalid");
            return None;
        }
        Some(m.minor)
    };
    let min = bound("min_topup", &c.min_topup);
    let max = bound("max_topup", &c.max_topup);
    if let (Some(min), Some(max)) = (min, max)
        && min > max
    {
        p.add("max_topup", "setting_invalid");
    }
    if let Some(lc) = c.locale_currencies.as_mut() {
        for field in [&mut lc.fa, &mut lc.ar, &mut lc.en] {
            blank_to_none(field);
            if let Some(code) = field.as_mut() {
                *code = code.to_uppercase();
            }
        }
        for (locale, code) in lc.entries() {
            if Currency::from_code(code).is_none() {
                p.add(
                    format!("locale_currencies.{locale}"),
                    "setting_currency_unavailable",
                );
            }
        }
        if lc.is_empty() {
            c.locale_currencies = None;
        }
    }
    p.finish()?;
    Ok(c)
}

// ------------------------------------------------------------------ scalar checks

/// `+` and 7 to 15 digits, the first not 0 (E.164).
pub(crate) fn valid_e164(s: &str) -> bool {
    let Some(d) = s.strip_prefix('+') else {
        return false;
    };
    (7..=15).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()) && !d.starts_with('0')
}

/// A pragmatic address check (not RFC 5322): one `@`, a dotted ASCII domain, a sane local part.
pub(crate) fn valid_email(s: &str) -> bool {
    if s.len() > MAX_EMAIL {
        return false;
    }
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    let local_ok = (1..=64).contains(&local.len())
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".!#$%&'*+/=?^_`{|}~-".contains(&b));
    local_ok && valid_host(domain)
}

/// A DNS name with at least two labels and an alphabetic top-level label (IDNs in punycode).
fn valid_host(host: &str) -> bool {
    if host.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let label_ok = |l: &&str| {
        (1..=63).contains(&l.len())
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    labels.iter().all(label_ok)
        && labels.last().is_some_and(|t| {
            t.len() >= 2 && (t.bytes().all(|b| b.is_ascii_alphabetic()) || t.starts_with("xn--"))
        })
}

/// `https://host[:port][/path][?query][#fragment]`: no credentials, no whitespace or control
/// characters, a real host name (no IP literals needed for social links).
pub(crate) fn valid_https_url(s: &str) -> bool {
    let Some(prefix) = s.get(..8) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("https://") {
        return false;
    }
    let rest = &s[8..];
    if rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(p) = port
        && (p.is_empty()
            || p.len() > 5
            || !p.bytes().all(|b| b.is_ascii_digit())
            || p.parse::<u32>().is_ok_and(|n| n == 0 || n > 65535))
    {
        return false;
    }
    valid_host(host)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn brand_fields() {
        let mut b = SiteBrand {
            domains: vec![" Example.COM ".into(), "mirror.example.org".into()],
            email_sender_address: Some(" No-Reply@Example.com ".into()),
            ..Default::default()
        };
        b.legal_name.en = "  Example Ltd ".into();
        let ok = brand(b).unwrap();
        assert_eq!(ok.domains, ["example.com", "mirror.example.org"]);
        assert_eq!(
            ok.email_sender_address.as_deref(),
            Some("no-reply@example.com")
        );
        assert_eq!(ok.legal_name.en, "Example Ltd");
        let dup = SiteBrand {
            domains: vec!["a.com".into(), "A.com".into()],
            ..Default::default()
        };
        assert!(brand(dup).is_err());
        let scheme = SiteBrand {
            domains: vec!["https://a.com".into()],
            ..Default::default()
        };
        assert!(brand(scheme).is_err());
        let mut inj = SiteBrand::default();
        inj.email_sender_name.en = "Evil <x@y.com>".into();
        assert!(brand(inj).is_err());
    }

    #[test]
    fn phones() {
        assert!(valid_e164("+989121234567"));
        assert!(valid_e164("+12025550123"));
        for bad in [
            "09121234567",
            "+0912123456",
            "+98 912",
            "989121234567",
            "+9891",
            "+9891212345678901",
            "+98912x234567",
        ] {
            assert!(!valid_e164(bad), "{bad}");
        }
    }

    #[test]
    fn emails() {
        assert!(valid_email("support@example.com"));
        assert!(valid_email("a.b+c@sub.example.co"));
        for bad in [
            "",
            "a@b",
            "@example.com",
            "a@@example.com",
            "a b@example.com",
            ".a@example.com",
            "a..b@example.com",
            "a@-example.com",
            "a@exa_mple.com",
        ] {
            assert!(!valid_email(bad), "{bad}");
        }
    }

    #[test]
    fn urls() {
        for ok in [
            "https://t.me/example",
            "HTTPS://instagram.com/x?y=1#z",
            "https://example.com:8443/a",
        ] {
            assert!(valid_https_url(ok), "{ok}");
        }
        for bad in [
            "http://t.me/x",
            "javascript:alert(1)",
            "//t.me/x",
            "https://",
            "https://user:pw@example.com/",
            "https://example",
            "https://exa mple.com",
            "https://example.com:0/",
            "https://example.com:99999/",
            "https://example.com/\u{0}",
            "ftp://example.com",
            "https:/example.com",
        ] {
            assert!(!valid_https_url(bad), "{bad}");
        }
    }
}
