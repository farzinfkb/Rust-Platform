//! Button label rule: grapheme count, one leading emoji free.

use unicode_segmentation::UnicodeSegmentation;

/// Which of the two label limits a button text is held to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LabelWidth {
    /// Latin / Persian-width text: at most 14 graphemes.
    Half,
    /// CJK-style full-width text: at most 28 graphemes.
    Full,
}

impl LabelWidth {
    /// The stored and API form: `half` or `full`.
    pub const fn as_str(self) -> &'static str {
        match self {
            LabelWidth::Half => "half",
            LabelWidth::Full => "full",
        }
    }

    /// The limit in grapheme clusters, not counting one leading emoji.
    pub const fn max(self) -> usize {
        match self {
            LabelWidth::Half => 14,
            LabelWidth::Full => 28,
        }
    }
}

/// Why a button label breaks the length rule.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LabelError {
    /// No text besides the leading emoji.
    #[error("label is empty")]
    Empty,
    /// Wider than the limit.
    #[error("label has {len} characters, at most {max} allowed")]
    TooLong {
        /// Its length, as [`label_len`] counts.
        len: usize,
        /// The limit of its width.
        max: usize,
    },
}

fn is_emoji_scalar(c: char) -> bool {
    matches!(c as u32,
        0x1F000..=0x1FAFF   // pictographs, emoticons, transport, flags, supplemental
        | 0x2190..=0x21FF   // arrows (↩ ↪)
        | 0x2300..=0x23FF   // misc technical (⌚ ⏰)
        | 0x2460..=0x24FF   // enclosed (Ⓜ)
        | 0x25A0..=0x25FF   // geometric shapes (▶ ◀)
        | 0x2600..=0x27BF   // misc symbols, dingbats (✅ ❌ ⚙)
        | 0x2900..=0x297F   // supplemental arrows (⤴ ⤵)
        | 0x2B00..=0x2BFF   // stars, squares (⭐ ⬅)
        | 0x3030 | 0x303D | 0x3297 | 0x3299
        | 0xA9 | 0xAE | 0x203C | 0x2049 | 0x2122 | 0x2139
    )
}

fn is_emoji_grapheme(g: &str) -> bool {
    let Some(first) = g.chars().next() else {
        return false;
    };
    is_emoji_scalar(first) || g.contains('\u{FE0F}') || g.contains('\u{20E3}')
}

/// Number of characters that count against the limit: grapheme clusters of the trimmed text,
/// minus one leading emoji (and the space after it).
pub fn label_len(text: &str) -> usize {
    let text = text.trim();
    let mut it = text.graphemes(true).peekable();
    let skipped = match it.peek() {
        Some(g) if is_emoji_grapheme(g) => {
            it.next();
            true
        }
        _ => false,
    };
    let rest: Vec<&str> = it.collect();
    let rest = if skipped {
        let start = rest
            .iter()
            .position(|g| !g.trim().is_empty())
            .unwrap_or(rest.len());
        &rest[start..]
    } else {
        &rest[..]
    };
    rest.len()
}

/// The first `n` grapheme clusters of `text`: a cut never splits an emoji sequence, a flag, a
/// ZWNJ or a combining mark from its base character.
pub fn take_graphemes(text: &str, n: usize) -> &str {
    match text.grapheme_indices(true).nth(n) {
        Some((i, _)) => &text[..i],
        None => text,
    }
}

/// Applies the label rule. It is enforced on staff overrides and, in tests, on
/// every in-code default: Telegram would otherwise truncate the label on phones.
pub fn check_label(text: &str, width: LabelWidth) -> Result<(), LabelError> {
    let len = label_len(text);
    if len == 0 {
        return Err(LabelError::Empty);
    }
    let max = width.max();
    if len > max {
        return Err(LabelError::TooLong { len, max });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persian_with_zwnj_counts_graphemes() {
        // م ی‌ خ و ا ه م → 7 graphemes (ZWNJ joins the preceding letter).
        assert_eq!(label_len("می‌خواهم"), 7);
        assert!(check_label("اشتراک‌های من", LabelWidth::Half).is_ok());
        assert!(check_label("خرید اشتراک جدید ما", LabelWidth::Half).is_err());
    }

    #[test]
    fn taking_graphemes_never_splits_a_cluster() {
        assert_eq!(take_graphemes("abcdef", 3), "abc");
        assert_eq!(take_graphemes("abc", 5), "abc");
        assert_eq!(take_graphemes("abc", 0), "");
        // Flag, ZWJ family and keycap are one grapheme each; ZWNJ stays with its letter.
        assert_eq!(take_graphemes("🇮🇷🇮🇷x", 1), "🇮🇷");
        assert_eq!(take_graphemes("👨‍👩‍👧 Family", 1), "👨‍👩‍👧");
        assert_eq!(take_graphemes("می‌خواهم", 2), "می‌");
        assert_eq!(take_graphemes("e\u{301}x", 1), "e\u{301}");
    }

    #[test]
    fn one_leading_emoji_is_free() {
        assert_eq!(label_len("🛒 خرید"), 4);
        assert_eq!(label_len("🛒خرید"), 4);
        assert_eq!(label_len("⭐ Buy"), 3);
        assert_eq!(label_len("1️⃣ Buy"), 3);
        assert_eq!(label_len("🇮🇷 ایران"), 5);
        assert_eq!(label_len("👨‍👩‍👧 Family"), 6);
    }

    #[test]
    fn second_emoji_and_trailing_emoji_count() {
        assert_eq!(label_len("🛒🔥 Buy"), 5);
        assert_eq!(label_len("Buy 🛒"), 5);
    }

    #[test]
    fn limits_half_and_full() {
        let l14 = "abcdefghijklmn";
        assert!(check_label(l14, LabelWidth::Half).is_ok());
        assert!(check_label(&format!("🛒 {l14}"), LabelWidth::Half).is_ok());
        assert_eq!(
            check_label(&format!("{l14}o"), LabelWidth::Half),
            Err(LabelError::TooLong { len: 15, max: 14 })
        );
        let l28 = "ا".repeat(28);
        assert!(check_label(&l28, LabelWidth::Full).is_ok());
        assert!(check_label(&format!("{l28}ا"), LabelWidth::Full).is_err());
    }

    #[test]
    fn empty_labels() {
        assert_eq!(check_label("", LabelWidth::Half), Err(LabelError::Empty));
        assert_eq!(check_label("  ", LabelWidth::Half), Err(LabelError::Empty));
        assert_eq!(check_label("🛒", LabelWidth::Half), Err(LabelError::Empty));
    }
}
