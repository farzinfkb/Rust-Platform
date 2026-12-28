use super::name::latin_digit;

/// Shorter than this, digits are no phone number.
const MIN_DIGITS: usize = 7;

/// The digits of a phone number without `00` in front, to compare numbers that people type in many ways. `None` when
/// there are too few.
#[must_use]
pub fn phone_digits(phone: &str) -> Option<String> {
    let digits: String = phone
        .chars()
        .map(latin_digit)
        .filter(char::is_ascii_digit)
        .collect();
    let digits = digits.strip_prefix("00").unwrap_or(&digits);
    (digits.len() >= MIN_DIGITS).then(|| digits.to_owned())
}

/// Whether two numbers are one: by their digits, and when both are too short for that, as they are written.
#[must_use]
pub fn same_phone(a: &str, b: &str) -> bool {
    match (phone_digits(a), phone_digits(b)) {
        (None, None) => a.trim() == b.trim(),
        (a, b) => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_compare_by_digits() {
        for same in [
            "+98 912 123-4567",
            "0098 912 123 4567",
            "989121234567",
            "۹۸۹۱۲۱۲۳۴۵۶۷",
            "٩٨٩١٢١٢٣٤٥٦٧",
        ] {
            assert_eq!(phone_digits(same).as_deref(), Some("989121234567"));
        }
        assert_eq!(phone_digits("00 123456"), None);
        assert_eq!(phone_digits("none"), None);
    }

    #[test]
    fn short_numbers_are_the_same_only_as_written() {
        assert!(same_phone("+1 555 123 4567", "0015551234567"));
        assert!(same_phone(" 110", "110 "));
        assert!(!same_phone("110", "1 10"));
        assert!(!same_phone("110", "15551234567"));
    }
}
