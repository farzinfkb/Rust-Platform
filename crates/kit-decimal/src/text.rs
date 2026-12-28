//! The number as text, as JSON and in a JSON Schema.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::{Decimal, DecimalError, MAX_DIGITS};

impl Decimal {
    /// Reads plain notation, such as `12.5` or `-1000`. An exponent, a `+`, separators and spaces are refused, so trim
    /// what a person typed. Zeros in front, and those at the end of the decimals, do not count as digits.
    ///
    /// # Errors
    /// [`DecimalError::Format`] for other text, and [`DecimalError::TooManyDigits`] when it does not fit.
    pub fn parse(text: &str) -> Result<Self, DecimalError> {
        let (negative, digits) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (whole, behind) = match digits.split_once('.') {
            Some((_, "")) => return Err(DecimalError::Format),
            Some(parts) => parts,
            None => (digits, ""),
        };
        let plain = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
        if whole.is_empty() || !plain(whole) || !plain(behind) {
            return Err(DecimalError::Format);
        }
        let behind = behind.trim_end_matches('0');
        if behind.len() > MAX_DIGITS as usize {
            return Err(DecimalError::TooManyDigits);
        }
        let mut mantissa = 0i128;
        for byte in whole.bytes().chain(behind.bytes()) {
            mantissa = mantissa
                .checked_mul(10)
                .and_then(|m| m.checked_add(i128::from(byte - b'0')))
                .ok_or(DecimalError::TooManyDigits)?;
        }
        Self::new(
            if negative { -mantissa } else { mantissa },
            behind.len() as u32,
        )
    }
}

impl FromStr for Decimal {
    type Err = DecimalError;

    fn from_str(text: &str) -> Result<Self, DecimalError> {
        Self::parse(text)
    }
}

impl fmt::Display for Decimal {
    /// Plain notation, without zeros at the end. A precision (`{:.2}`) is not looked at: use
    /// [`round`](Decimal::round), which says how.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let digits = self.mantissa.unsigned_abs();
        let text = if self.scale == 0 {
            digits.to_string()
        } else {
            let one = 10u128.pow(self.scale);
            let width = self.scale as usize;
            format!("{}.{:0width$}", digits / one, digits % one)
        };
        f.pad_integral(!self.is_negative(), "", &text)
    }
}

impl fmt::Debug for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Decimal({self})")
    }
}

impl Serialize for Decimal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Decimal {
    /// From a string only: a JSON number has gone through a float in many clients.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Text;

        impl de::Visitor<'_> for Text {
            type Value = Decimal;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a decimal number in a string")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<Decimal, E> {
                Decimal::parse(text).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(Text)
    }
}

impl JsonSchema for Decimal {
    fn schema_name() -> Cow<'static, str> {
        "Decimal".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "An exact decimal number in plain notation, never a float. At most 36 digits.",
            "pattern": "^-?[0-9]+(\\.[0-9]+)?$",
            "examples": ["0.00125"]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_comes_back_in_its_shortest_form() {
        for (given, printed) in [
            ("0", "0"),
            ("-0.00", "0"),
            ("007", "7"),
            ("1.50", "1.5"),
            ("100", "100"),
            ("-0.05", "-0.05"),
            ("0.00000001", "0.00000001"),
            ("-12345.678900", "-12345.6789"),
        ] {
            assert_eq!(Decimal::parse(given).unwrap().to_string(), printed);
        }
        let longest = format!("-0.{}", "7".repeat(36));
        assert_eq!(Decimal::parse(&longest).unwrap().to_string(), longest);
        // Zeros that say nothing do not count.
        let padded = format!("{}1.5{}", "0".repeat(90), "0".repeat(90));
        assert_eq!(Decimal::parse(&padded).unwrap().to_string(), "1.5");
    }

    #[test]
    fn other_notations_are_refused() {
        for text in [
            "", "-", ".", "1.", ".5", "+1", " 1", "1 ", "1e3", "1E-8", "1,5", "1_000", "--1",
            "1.2.3", "1.-2", "NaN", "inf", "۱۲", "0x1",
        ] {
            assert_eq!(Decimal::parse(text), Err(DecimalError::Format), "{text:?}");
        }
    }

    #[test]
    fn too_many_digits_are_refused_and_not_cut() {
        for text in [
            "1".repeat(37),
            format!("1.{}", "1".repeat(36)),
            format!("0.{}1", "0".repeat(36)),
            "9".repeat(500),
            format!("0.{}", "9".repeat(500)),
        ] {
            assert_eq!(Decimal::parse(&text), Err(DecimalError::TooManyDigits));
        }
    }

    #[test]
    fn it_can_be_padded() {
        let value = Decimal::parse("-1.5").unwrap();
        assert_eq!(
            format!("{value:>8}|{value:<6}|{value:08}"),
            "    -1.5|-1.5  |-00001.5"
        );
        assert_eq!(format!("{value:?}"), "Decimal(-1.5)");
    }

    #[test]
    fn json_has_a_string() {
        let value = Decimal::parse("0.10").unwrap();
        assert_eq!(serde_json::to_string(&value).unwrap(), "\"0.1\"");
        assert_eq!(serde_json::from_str::<Decimal>("\"0.1\"").unwrap(), value);
        // An escaped string cannot be borrowed.
        assert_eq!(
            serde_json::from_str::<Decimal>("\"0\\u002e1\"").unwrap(),
            value
        );
        for refused in ["0.1", "1", "null", "\"1e3\"", "\" 1\"", "{}"] {
            assert!(
                serde_json::from_str::<Decimal>(refused).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn the_schema_is_that_of_a_string() {
        let schema = schemars::schema_for!(Decimal);
        assert_eq!(schema.get("type").unwrap(), "string");
        assert_eq!(schema.get("pattern").unwrap(), "^-?[0-9]+(\\.[0-9]+)?$");
    }
}
