//! Taking contact details out of text.

use std::borrow::Cow;

/// Put in place of an e-mail address.
pub const EMAIL_MARK: &str = "[email]";
/// Put in place of a link.
pub const LINK_MARK: &str = "[link]";
/// Put in place of a phone number and other long numbers.
pub const NUMBER_MARK: &str = "[number]";

/// Fewest digits of what counts as a long number. National phone numbers have about ten.
const LONG_NUMBER: usize = 9;

/// The text with e-mail addresses, links (`scheme://…`, `www.…`) and numbers of nine digits and more replaced by
/// marks. Digits may be Latin, Persian or Arabic, with spaces, dots, dashes, slashes and brackets between them.
///
/// Dates, UUIDs and numbers grouped by commas stay. Names, postal addresses, user names, bare domains and numbers
/// written as words stay as well, and a long price without commas goes: this lowers the risk of sending a contact
/// detail, it does not exclude it.
#[must_use]
pub fn redact_contact_details(text: &str) -> Cow<'_, str> {
    let mut out = String::new();
    // Up to here `text` is in `out`, up to here words are known to be harmless, and numbers.
    let (mut copied, mut words, mut numbers) = (0, 0, 0);
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let mut found = None;
        if at >= words && is_word(c) {
            let rest = &text[at..];
            let word = span(rest, is_word);
            found = email(rest, word)
                .map(|len| (len, EMAIL_MARK))
                .or_else(|| link(rest, word).map(|len| (len, LINK_MARK)));
            if found.is_none() && starts_with_uuid(rest) {
                at += UUID_BYTES;
                continue;
            }
            words = at + word;
        }
        if found.is_none() && matches!(c, 'w' | 'W') {
            let inside = text[..at].ends_with(|p: char| p.is_ascii_alphanumeric());
            found = www(&text[at..])
                .filter(|_| !inside)
                .map(|len| (len, LINK_MARK));
        }
        if found.is_none() && at >= numbers && is_digit(c) {
            let rest = &text[at..];
            if let Some(len) = date(rest) {
                at += len;
                continue;
            }
            let (len, digits) = number(rest);
            numbers = at + len;
            found = (digits >= LONG_NUMBER).then_some((len, NUMBER_MARK));
        }
        match found {
            Some((len, mark)) => {
                out.push_str(&text[copied..at]);
                out.push_str(mark);
                at += len;
                copied = at;
            }
            None => at += c.len_utf8(),
        }
    }
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

/// Length of the start of `text` made of such characters.
fn span(text: &str, of: impl Fn(char) -> bool) -> usize {
    text.find(|c| !of(c)).unwrap_or(text.len())
}

/// What the part of an address before the `@` consists of, which holds the scheme of a link as well.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || "._%+-".contains(c)
}

/// The length of an address whose first part is the first `word` bytes.
fn email(text: &str, word: usize) -> Option<usize> {
    let after = text[word..].strip_prefix('@')?;
    let domain = &after[..span(after, |c| c.is_alphanumeric() || ".-".contains(c))];
    let domain = domain.trim_end_matches(['.', '-']);
    let (_, last) = domain.rsplit_once('.')?;
    last.starts_with(char::is_alphabetic)
        .then_some(word + 1 + domain.len())
}

fn link(text: &str, word: usize) -> Option<usize> {
    let after = text[word..].strip_prefix("://")?;
    Some(word + 3 + address(after))
}

fn www(text: &str) -> Option<usize> {
    // Before the end is looked for, which may be far away.
    if !text.get(..4)?.eq_ignore_ascii_case("www.") {
        return None;
    }
    Some(address(text)).filter(|len| *len > 4)
}

/// Length of a web address without the punctuation of the sentence around it.
fn address(text: &str) -> usize {
    let len = span(text, |c| {
        !c.is_whitespace() && !c.is_control() && !"<>\"'`«»“”،؛؟".contains(c)
    });
    text[..len]
        .trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}', '*', '_'])
        .len()
}

fn is_digit(c: char) -> bool {
    matches!(c, '0'..='9' | '\u{660}'..='\u{669}' | '\u{6f0}'..='\u{6f9}')
}

/// Length and count of digits of a number with at most three separators in a row, as in `0912 - 345`. It ends before a
/// date.
fn number(text: &str) -> (usize, usize) {
    let (mut len, mut digits, mut between) = (0, 0, 0);
    for (at, c) in text.char_indices() {
        if is_digit(c) {
            if between > 0 && date(&text[at..]).is_some() {
                break;
            }
            digits += 1;
            between = 0;
            len = at + c.len_utf8();
        } else if between < 3 && is_separator(c) {
            between += 1;
        } else {
            break;
        }
    }
    (len, digits)
}

/// Among them the no-break space and the marks of direction that phone numbers get in right-to-left text.
fn is_separator(c: char) -> bool {
    " -./()\u{a0}\u{200c}\u{200e}\u{200f}\u{2011}\u{2013}\u{202a}\u{202c}".contains(c)
}

/// The length of a date like `2026-12-28` or `۱۴۰۵/۱۰/۰۷` at the start of `text`.
fn date(text: &str) -> Option<usize> {
    let (mut len, mut parts, mut separator) = (0, [0u32; 3], None);
    let mut chars = text.chars().peekable();
    for (n, part) in parts.iter_mut().enumerate() {
        for _ in 0..if n == 0 { 4 } else { 2 } {
            let c = chars.next()?;
            *part = *part * 10 + value(c)?;
            len += c.len_utf8();
        }
        if n < 2 {
            let c = chars.next().filter(|c| "-/.".contains(*c))?;
            if *separator.get_or_insert(c) != c {
                return None;
            }
            len += c.len_utf8();
        }
    }
    let ends = !chars.next().is_some_and(is_digit);
    let [year, month, day] = parts;
    (ends && (1300..2200).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day))
        .then_some(len)
}

fn value(digit: char) -> Option<u32> {
    match digit {
        '0'..='9' => Some(u32::from(digit) - u32::from('0')),
        '\u{660}'..='\u{669}' => Some(u32::from(digit) - 0x660),
        '\u{6f0}'..='\u{6f9}' => Some(u32::from(digit) - 0x6f0),
        _ => None,
    }
}

const UUID_BYTES: usize = 36;

fn starts_with_uuid(text: &str) -> bool {
    let Some((uuid, after)) = text.split_at_checked(UUID_BYTES) else {
        return false;
    };
    !after.starts_with(char::is_alphanumeric)
        && uuid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contact_details_are_taken_out() {
        for (text, want) in [
            ("write to ali.r+shop@example.com.", "write to [email]."),
            ("<a@b.co>, c@d-e.org", "<[email]>, [email]"),
            ("09121234567@x.ir", "[email]"),
            ("ایمیل: علی@مثال.ایران", "ایمیل: [email]"),
            ("see https://a.test/x?y=1#z.", "see [link]."),
            (
                "(HTTP://user:pw@a.test/) and tg://resolve?domain=x",
                "([link]) and [link]",
            ),
            ("«https://a.test/خ»", "«[link]»"),
            ("WWW.a.test, سایتwww.b.test", "[link], سایت[link]"),
            ("call +98 912 345 6789 now", "call +[number] now"),
            ("(021) 8877-6655", "([number]"),
            ("۰۹۱۲۱۲۳۴۵۶۷", "[number]"),
            ("تلفن٠٩١٢ ١٢٣ ٤٥٦٧.", "تلفن[number]."),
            ("0912\u{a0}123\u{a0}4567", "[number]"),
            ("card 6037-9911-2233-4455", "card [number]"),
            ("0912 345 6789.a@b.test", "[number][email]"),
            ("2026-12-28 09121234567", "2026-12-28 [number]"),
            ("ORD-123456789", "ORD-[number]"),
            ("0912 - 345 - 6789", "[number]"),
            (
                "550e8400-e29b-41d4-a716-446655440000@relay.example",
                "[email]",
            ),
            (
                "550e8400-e29b-41d4-a716-446655440000, 09121234567",
                "550e8400-e29b-41d4-a716-446655440000, [number]",
            ),
        ] {
            assert_eq!(redact_contact_details(text), want, "{text}");
        }
    }

    #[test]
    fn other_text_stays_as_it_is() {
        for text in [
            "",
            "Where is my order 12345678?",
            "سلام، سفارش ۱۲۳۴ کجاست؟",
            "no. 12 2026-12-28 10:30, 1405/10/07 and ۱۴۰۵/۱۰/۰۷ ۱۰",
            "550e8400-e29b-41d4-a716-446655440000",
            "It is 550e8400-e29b-41d4-a716-446655440000.",
            "550e8400-e29b-41d4-a716-446655440000.pdf",
            "1,250,000,000 rials",
            "10, 20, 30, 40, 50, 60",
            "root@localhost, @handle, a@1.2, @",
            "www. is a prefix",
            "shop.example",
            "1\n2\n3\n4\n5\n6\n7\n8\n9",
        ] {
            let got = redact_contact_details(text);
            assert!(matches!(got, Cow::Borrowed(t) if t == text), "{got}");
        }
    }

    #[test]
    fn what_looks_like_a_date_but_is_a_number_goes() {
        for text in ["2026-13-01 12345", "9121-23-45678", "2026-12-281234"] {
            assert_eq!(redact_contact_details(text), "[number]", "{text}");
        }
    }

    #[test]
    fn long_text_takes_linear_time() {
        // Each of these made a scan start again at every character.
        for piece in [
            "1 ",
            "a.",
            "w",
            "w.",
            "www.",
            "www.,",
            "1.a@",
            "a@b-",
            "://",
            "a://<",
            "2026-12-28 ",
        ] {
            let text = piece.repeat(1 << 18);
            let started = std::time::Instant::now();
            let _ = redact_contact_details(&text);
            assert!(started.elapsed().as_secs() < 5, "{piece}");
        }
    }
}
