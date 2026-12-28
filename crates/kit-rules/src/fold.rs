//! Text compared as people type it.

use unicode_normalization::UnicodeNormalization as _;

/// `text` in lower case, without what Persian and Arabic writers vary freely: the marks of vowels, the stretching stroke,
/// characters that nobody sees, such as the zero-width non-joiner, the forms of alef, yeh and teh marbuta, the Persian
/// against the Arabic yeh and kaf, and the digits of each.
///
/// For comparing only: the result is not for people to read.
///
/// ```
/// assert_eq!(kit_rules::normalize("كتابٌ"), kit_rules::normalize("کتاب"));
/// ```
#[must_use]
pub fn normalize(text: &str) -> String {
    text.nfkc()
        .flat_map(char::to_lowercase)
        .filter_map(|c| match c {
            // Joiners, marks of direction and selectors of variants, which come along with copied text.
            '\u{AD}'
            | '\u{61C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}' => None,
            '\u{0640}' | '\u{064B}'..='\u{065F}' | '\u{0670}' => None,
            // Persian yeh and alef maksura.
            '\u{06CC}' | '\u{0649}' => Some('\u{064A}'),
            // Persian kaf.
            '\u{06A9}' => Some('\u{0643}'),
            // Alef with something on or under it, and alef wasla.
            '\u{0622}' | '\u{0623}' | '\u{0625}' | '\u{0671}' => Some('\u{0627}'),
            // Teh marbuta, and heh with yeh above.
            '\u{0629}' | '\u{06C0}' => Some('\u{0647}'),
            '\u{0660}'..='\u{0669}' => ascii_digit(c, '\u{0660}'),
            '\u{06F0}'..='\u{06F9}' => ascii_digit(c, '\u{06F0}'),
            c => Some(c),
        })
        .collect()
}

fn ascii_digit(digit: char, zero: char) -> Option<char> {
    char::from_digit(u32::from(digit) - u32::from(zero), 10)
}

/// [`normalize`] without any spaces, so that a compound is found however it is written.
///
/// ```
/// let key = kit_rules::match_key("ثبت شرکت");
/// assert_eq!(key, kit_rules::match_key("ثبت‌شرکت"));
/// assert_eq!(key, kit_rules::match_key("ثبتشرکت"));
/// ```
#[must_use]
pub fn match_key(text: &str) -> String {
    let mut key = normalize(text);
    key.retain(|c| !c.is_whitespace());
    key
}

/// Whether `text` has `word` in it, both as [`match_key`] sees them. Also inside another word, and never when nothing is
/// left of `word`.
#[must_use]
pub fn contains_key(text: &str, word: &str) -> bool {
    let word = match_key(word);
    !word.is_empty() && match_key(text).contains(&word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_of_a_letter_are_one() {
        for (one, other) in [
            ("ی", "ي"),
            ("ى", "ي"),
            ("ک", "ك"),
            ("أ", "ا"),
            ("إ", "ا"),
            ("آ", "ا"),
            ("ٱ", "ا"),
            // Two characters that NFKC puts together first.
            ("ا\u{653}", "آ"),
            ("ة", "ه"),
            ("كِتَابٌ", "کتاب"),
            ("رحمٰن", "رحمن"),
            ("ســـلام", "سلام"),
            ("می‌خوام", "میخوام"),
            ("ﻻ", "لا"),
            ("خانۀ", "خانه"),
            ("خانهٔ", "خانه"),
            ("\u{200F}سلام\u{200E}", "سلام"),
            ("re\u{200B}b\u{AD}ar\u{FEFF}", "rebar"),
            ("REBAR", "rebar"),
            ("ＡＢ１", "ab1"),
            ("میلگرد ۱۶", "میلگرد 16"),
            ("٠٩", "۰۹"),
        ] {
            assert_eq!(normalize(one), normalize(other), "{one} {other}");
        }
        assert_ne!(normalize("پ"), normalize("ب"));
        assert_eq!(normalize("a b"), "a b");
    }

    #[test]
    fn a_key_has_no_spaces() {
        assert_eq!(match_key(" آهن\u{A0}آلات\n"), match_key("اهن‌الات"));
        assert!(contains_key("سلام، ثبت‌شرکت دارید؟", "ثبت شرکت"));
        assert!(!contains_key("سلام", "خداحافظ"));
        for nothing in ["", "  ", "ـ", "\u{200C}", "\u{200B}\u{202E}"] {
            assert!(!contains_key("سلام", nothing), "{nothing:?}");
        }
    }
}
