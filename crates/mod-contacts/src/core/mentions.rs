use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use super::name::{is_letter, is_word, latin_digit};
use super::phone_digits;

/// Most phone numbers, and most addresses, that are read from one text.
pub const MAX_MENTIONS: usize = 5;
/// In running text, seven digits are as likely the number of an order.
const PHONE_DIGITS: RangeInclusive<usize> = 8..=15;

/// Whom a text names.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Mentions {
    /// Phone numbers, as [`phone_digits`] gives them.
    pub phones: BTreeSet<String>,
    /// E-mail addresses, as [`email_key`] gives them.
    pub emails: BTreeSet<String>,
}

/// How many, as the rest is somebody's personal data.
impl std::fmt::Debug for Mentions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (phones, emails) = (self.phones.len(), self.emails.len());
        write!(f, "Mentions({phones} phones, {emails} emails)")
    }
}

impl Mentions {
    /// Whether the text names nobody.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.phones.is_empty() && self.emails.is_empty()
    }
}

/// The form in which addresses are compared. `None` for what is no address.
#[must_use]
pub fn email_key(email: &str) -> Option<String> {
    let email = email.trim().to_lowercase();
    email.contains('@').then_some(email)
}

/// The phone numbers and addresses in `text`, the first [`MAX_MENTIONS`] of each.
#[must_use]
pub fn mentions_in(text: &str) -> Mentions {
    let text: Vec<char> = text.chars().map(latin_digit).collect();
    Mentions {
        phones: phones_in(&text),
        emails: emails_in(&text),
    }
}

/// Numbers are digits with spaces, dashes, dots and brackets between them.
fn phones_in(text: &[char]) -> BTreeSet<String> {
    let part = |c: &char| c.is_ascii_digit() || c.is_whitespace() || "-().".contains(*c);
    let mut phones = BTreeSet::new();
    for run in text.split(|c| !part(c)) {
        let digits = phone_digits(&run.iter().collect::<String>());
        if let Some(digits) = digits.filter(|digits| PHONE_DIGITS.contains(&digits.len())) {
            phones.insert(digits);
        }
        if phones.len() == MAX_MENTIONS {
            break;
        }
    }
    phones
}

fn emails_in(text: &[char]) -> BTreeSet<String> {
    let mut emails = BTreeSet::new();
    // Nothing belongs to two addresses.
    let mut free = 0;
    for (at, _) in text.iter().enumerate().filter(|(_, c)| **c == '@') {
        if at < free || emails.len() == MAX_MENTIONS {
            continue;
        }
        let before = text[free..at].iter().rev();
        let name = before
            .take_while(|&&c| is_word(c) || "._%+-".contains(c))
            .count();
        let Some(domain) = domain_len(&text[at + 1..]).filter(|_| name > 0) else {
            continue;
        };
        free = at + 1 + domain;
        let email: String = text[at - name..free].iter().collect();
        emails.insert(email.to_lowercase());
    }
    emails
}

/// The length of the domain at the start of `text`: labels with dots between them, of which the last begins with two
/// letters and ends after its letters.
fn domain_len(text: &[char]) -> Option<usize> {
    let mut found = None;
    let mut start = 0;
    for (nth, label) in text
        .split(|&c| c == '.')
        .take_while(|label| label.first().is_some_and(|&c| is_word(c) || c == '-'))
        .enumerate()
    {
        let letters = label.iter().take_while(|&&c| is_letter(c)).count();
        if nth > 0 && letters >= 2 {
            found = Some(start + letters);
        }
        if !label.iter().all(|&c| is_word(c) || c == '-') {
            break;
        }
        start += label.len() + 1;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phones(text: &str) -> Vec<String> {
        mentions_in(text).phones.into_iter().collect()
    }

    fn emails(text: &str) -> Vec<String> {
        mentions_in(text).emails.into_iter().collect()
    }

    #[test]
    fn phone_numbers_in_text() {
        assert_eq!(phones("شماره‌ام ۰۹۱۲ ۱۲۳ ۴۵۶۷ است"), ["09121234567"]);
        assert_eq!(phones("call +1 (555) 123-4567."), ["15551234567"]);
        assert_eq!(
            phones("0098-912-1234567, 02112345678"),
            ["02112345678", "989121234567"]
        );
        assert!(phones("order 1234567 and 12345678901234567").is_empty());
        assert!(phones("- . ( )").is_empty());
        let many: Vec<String> = (0..9).map(|n| format!("0912000000{n}")).collect();
        assert_eq!(phones(&many.join(",")), many[..MAX_MENTIONS]);
    }

    #[test]
    fn addresses_in_text() {
        assert_eq!(
            emails("mail Ann.B+x@Shop.Example.COM."),
            ["ann.b+x@shop.example.com"]
        );
        assert_eq!(
            emails("a@b.co1 x@y.zz, <c@d-e.org>"),
            ["a@b.co", "c@d-e.org", "x@y.zz"]
        );
        assert_eq!(emails("به علی@نمونه.ایران بنویس"), ["علی@نمونه.ایران"]);
        for none in [
            "@name", "a@b", "a@b.c", "a@.com", "a@b..com", "@@", "a @b.com",
        ] {
            assert!(emails(none).is_empty(), "{none}");
        }
        // The second at sign has nothing in front that is still free.
        assert_eq!(emails("a@b.com@c.com"), ["a@b.com"]);
        let many: Vec<String> = (0..9).map(|n| format!("a{n}@b.com")).collect();
        assert_eq!(emails(&many.join(" ")).len(), MAX_MENTIONS);
    }

    #[test]
    fn addresses_compare_without_case_and_space() {
        assert_eq!(email_key(" Ann@B.com ").as_deref(), Some("ann@b.com"));
        assert_eq!(email_key("ann"), None);
        assert_eq!(
            format!("{:?}", mentions_in("a@b.com")),
            "Mentions(0 phones, 1 emails)"
        );
        assert!(mentions_in("hello").is_empty());
    }
}
