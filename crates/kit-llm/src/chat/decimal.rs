//! Amounts of money as providers write them, without the rounding of floating point numbers.

use serde_json::Value;

/// `text` times ten to the power of `shift`, rounded up. `None` for what is no number, negative or too large.
pub(super) fn scaled_up(text: &str, shift: i32) -> Option<u64> {
    let (number, exponent) = match text.split_once(['e', 'E']) {
        Some((number, exponent)) => (number, exponent.parse::<i32>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let digits = || whole.bytes().chain(fraction.bytes());
    if digits().next().is_none() || !digits().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut value = 0u128;
    for b in digits() {
        value = value.checked_mul(10)?.checked_add(u128::from(b - b'0'))?;
    }
    let places = i32::try_from(fraction.len()).ok()?;
    let power = shift.checked_add(exponent)?.checked_sub(places)?;
    let factor = 10u128.checked_pow(power.unsigned_abs());
    let scaled = match factor {
        _ if value == 0 => 0,
        Some(factor) if power >= 0 => value.checked_mul(factor)?,
        Some(factor) => value.div_ceil(factor),
        None if power >= 0 => return None,
        None => 1,
    };
    u64::try_from(scaled).ok()
}

/// The same for a JSON number or a string with one.
pub(super) fn scaled_up_json(value: &Value, shift: i32) -> Option<u64> {
    match value {
        Value::String(s) => scaled_up(s, shift),
        Value::Number(n) => scaled_up(&n.to_string(), shift),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn amounts_are_exact_and_rounded_up() {
        for (text, shift, want) in [
            ("0.07", 6, Some(70_000)),
            ("0.00000015", 12, Some(150_000)),
            ("1.5e-7", 12, Some(150_000)),
            ("0.0000001", 6, Some(1)),
            ("0", 6, Some(0)),
            ("0.000", 6, Some(0)),
            ("0e999", 6, Some(0)),
            (".5", 1, Some(5)),
            ("12", 0, Some(12)),
            ("1e-999", 6, Some(1)),
            ("1e999", 6, None),
            ("-1", 6, None),
            ("", 6, None),
            (".", 6, None),
            ("NaN", 6, None),
            ("1,5", 6, None),
            ("1e2147483647", 6, None),
            ("99999999999999999999", 0, None),
        ] {
            assert_eq!(scaled_up(text, shift), want, "{text}");
        }
        assert_eq!(scaled_up_json(&json!(0.07), 6), Some(70_000));
        assert_eq!(scaled_up_json(&json!(1e-7), 6), Some(1));
        assert_eq!(scaled_up_json(&json!("0.5"), 6), Some(500_000));
        assert_eq!(scaled_up_json(&json!(null), 6), None);
    }
}
