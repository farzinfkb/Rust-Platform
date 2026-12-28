use unicode_normalization::UnicodeNormalization as _;
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory as _};

pub(super) fn is_letter(c: char) -> bool {
    c.general_category_group() == GeneralCategoryGroup::Letter
}

pub(super) fn is_word(c: char) -> bool {
    is_letter(c) || c.general_category_group() == GeneralCategoryGroup::Number
}

/// A digit of a Persian or an Arabic keyboard as a Latin one, everything else as it is.
pub(super) const fn latin_digit(c: char) -> char {
    let digit = match c {
        '\u{660}'..='\u{669}' => c as u32 - 0x660,
        '\u{6f0}'..='\u{6f9}' => c as u32 - 0x6f0,
        _ => return c,
    };
    // At most 9.
    (b'0' + digit as u8) as char
}

/// Joiners, the stretching of letters, vowel signs and the selectors of a picture's style: they never part a word.
const fn is_silent(c: char) -> bool {
    matches!(
        c,
        '\u{200c}' | '\u{200d}' | '\u{640}' | '\u{64b}'
            ..='\u{65f}' | '\u{670}' | '\u{fe0e}' | '\u{fe0f}'
    )
}

/// What the spellings of one name have in common: lower case, Persian yeh and kaf, Latin digits, no joiners or vowel
/// signs, and one space for everything between the words. `None` when nothing is left.
///
/// Keys are stored and compared with new ones, so what comes out for a name never changes.
#[must_use]
pub fn name_key(name: &str) -> Option<String> {
    let mut key = String::with_capacity(name.len());
    // The lower case of the whole text, as that of a letter can depend on its place in the word.
    for c in name.nfkc().collect::<String>().to_lowercase().chars() {
        let c = match latin_digit(c) {
            'ي' | 'ى' => 'ی',
            'ك' => 'ک',
            c => c,
        };
        if is_silent(c) {
            continue;
        }
        if is_word(c) {
            key.push(c);
        } else if !key.is_empty() && !key.ends_with(' ') {
            key.push(' ');
        }
    }
    key.truncate(key.trim_end().len());
    (!key.is_empty()).then_some(key)
}

/// Whether a [`name_key`] says enough to suggest somebody by it: two words and five letters.
#[must_use]
pub fn name_key_is_specific(key: &str) -> bool {
    key.contains(' ') && key.chars().filter(|&c| is_letter(c)).count() >= 5
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Names with the keys that an earlier implementation, whose keys are in databases, made of them.
    #[test]
    fn keys_are_the_ones_that_are_stored() {
        let recorded: Vec<(String, Option<String>)> =
            serde_json::from_str(include_str!("../../tests/names.json")).unwrap();
        assert!(recorded.len() >= 200);
        for (name, key) in recorded {
            assert_eq!(name_key(&name), key, "{name:?}");
        }
    }

    #[test]
    fn spellings_of_one_name_have_one_key() {
        for name in [
            "علی رضایی",
            "  علي   رضايي ",
            "عَلی رضایی",
            "علی-رضایی 🌹",
            "عل\u{640}ی رضایی",
        ] {
            assert_eq!(name_key(name).as_deref(), Some("علی رضایی"), "{name}");
        }
        assert_eq!(name_key("می\u{200c}نا ۱۲").as_deref(), Some("مینا 12"));
        assert_eq!(name_key("🌹 …"), None);
        assert_eq!(name_key(""), None);
    }

    #[test]
    fn short_and_single_names_say_little() {
        assert!(name_key_is_specific("علی رضایی"));
        assert!(!name_key_is_specific("محمدحسین"));
        assert!(!name_key_is_specific("ali r"));
        assert!(!name_key_is_specific("shop 12345"));
    }
}
