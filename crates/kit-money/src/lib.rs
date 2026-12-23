//! Money: an integer amount of minor units plus a currency, so sums are exact. On the wire it is
//! `{"amount": "<decimal string>", "currency": "<code>"}`, never a float: a JSON number would lose
//! digits in clients that read it as one.
//!
//! Minor units per currency: IRR 0 (rial; the UI shows toman = rial / 10), USD 2, EUR 2,
//! TRY 2, USDT 6.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A supported currency. See [`Currency::exponent`] for its minor units.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "UPPERCASE")]
pub enum Currency {
    /// Iranian rial (stored and sent in rials; toman is a display unit).
    Irr,
    /// US dollar.
    Usd,
    /// Euro.
    Eur,
    /// Turkish lira.
    Try,
    /// Tether (USDT).
    Usdt,
}

impl Currency {
    /// Every supported currency.
    pub const ALL: [Currency; 5] = [
        Currency::Irr,
        Currency::Usd,
        Currency::Eur,
        Currency::Try,
        Currency::Usdt,
    ];

    /// The upper-case code used on the wire, e.g. `IRR`.
    pub fn code(self) -> &'static str {
        match self {
            Currency::Irr => "IRR",
            Currency::Usd => "USD",
            Currency::Eur => "EUR",
            Currency::Try => "TRY",
            Currency::Usdt => "USDT",
        }
    }

    /// The currency with this code, ignoring ASCII case; `None` if unknown.
    pub fn from_code(code: &str) -> Option<Currency> {
        Currency::ALL
            .into_iter()
            .find(|c| c.code().eq_ignore_ascii_case(code))
    }

    /// Digits after the decimal point.
    pub fn exponent(self) -> u32 {
        match self {
            Currency::Irr => 0,
            Currency::Usd | Currency::Eur | Currency::Try => 2,
            Currency::Usdt => 6,
        }
    }
}

/// An exact amount in one currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Money {
    /// The amount in minor units of `currency` (see [`Currency::exponent`]); may be negative.
    pub minor: i64,
    /// The currency of the amount.
    pub currency: Currency,
}

/// Why parsing or arithmetic on [`Money`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoneyError {
    /// The text is not a plain decimal number (optional `-`, digits, optional fraction).
    Format,
    /// More non-zero decimals than the currency has; amounts are never rounded.
    TooPrecise,
    /// The result does not fit in `i64` minor units.
    Overflow,
    /// The two operands have different currencies.
    CurrencyMismatch,
}

impl fmt::Display for MoneyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            MoneyError::Format => "not a decimal amount",
            MoneyError::TooPrecise => "more decimals than the currency has",
            MoneyError::Overflow => "amount out of range",
            MoneyError::CurrencyMismatch => "currencies differ",
        })
    }
}

impl std::error::Error for MoneyError {}

impl Money {
    /// `minor` minor units of `currency`.
    pub const fn new(minor: i64, currency: Currency) -> Self {
        Money { minor, currency }
    }

    /// Zero in `currency`.
    pub const fn zero(currency: Currency) -> Self {
        Money { minor: 0, currency }
    }

    /// An amount of `rials`.
    pub fn irr(rials: i64) -> Self {
        Money::new(rials, Currency::Irr)
    }

    /// Whether the amount is exactly zero.
    pub fn is_zero(&self) -> bool {
        self.minor == 0
    }

    /// Whether the amount is below zero.
    pub fn is_negative(&self) -> bool {
        self.minor < 0
    }

    /// Parses a decimal string such as `"12.5"` or `"-1000"` in this currency. The syntax is
    /// that of the JSON Schema of [`Money`]; surrounding whitespace is [`MoneyError::Format`], so
    /// trim text a person typed.
    ///
    /// # Errors
    ///
    /// [`MoneyError::Format`] if the text is not a plain decimal number, [`MoneyError::TooPrecise`]
    /// if it has more non-zero decimals than the currency, and [`MoneyError::Overflow`] if the
    /// amount does not fit in `i64` minor units.
    pub fn parse(s: &str, currency: Currency) -> Result<Money, MoneyError> {
        let (neg, digits) = match s.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, s),
        };
        let (int, frac) = digits.split_once('.').unwrap_or((digits, ""));
        if int.is_empty()
            || !int.bytes().all(|b| b.is_ascii_digit())
            || !frac.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(MoneyError::Format);
        }
        if digits.contains('.') && frac.is_empty() {
            return Err(MoneyError::Format);
        }
        let exp = currency.exponent() as usize;
        let frac = frac.trim_end_matches('0');
        if frac.len() > exp {
            return Err(MoneyError::TooPrecise);
        }
        // In i128, so that `i64::MIN` (whose absolute value is no i64) parses like any amount.
        let scale = 10i128.checked_pow(exp as u32).ok_or(MoneyError::Overflow)?;
        let int: i128 = int.parse().map_err(|_| MoneyError::Overflow)?;
        let frac_val: i128 = if frac.is_empty() {
            0
        } else {
            let f: i128 = frac.parse().map_err(|_| MoneyError::Overflow)?;
            f * 10i128.pow((exp - frac.len()) as u32)
        };
        let abs = int
            .checked_mul(scale)
            .and_then(|v| v.checked_add(frac_val))
            .ok_or(MoneyError::Overflow)?;
        i64::try_from(if neg { -abs } else { abs })
            .map(|minor| Money::new(minor, currency))
            .map_err(|_| MoneyError::Overflow)
    }

    /// The decimal string of the amount (no currency), e.g. `"12.50"`.
    pub fn amount_string(&self) -> String {
        Amount(*self).to_string()
    }

    /// `self + other`.
    ///
    /// # Errors
    ///
    /// [`MoneyError::CurrencyMismatch`] if the currencies differ, [`MoneyError::Overflow`] if the
    /// sum is out of range.
    pub fn checked_add(self, other: Money) -> Result<Money, MoneyError> {
        if self.currency != other.currency {
            return Err(MoneyError::CurrencyMismatch);
        }
        self.minor
            .checked_add(other.minor)
            .map(|m| Money::new(m, self.currency))
            .ok_or(MoneyError::Overflow)
    }

    /// `self - other`.
    ///
    /// # Errors
    ///
    /// [`MoneyError::CurrencyMismatch`] if the currencies differ, [`MoneyError::Overflow`] if the
    /// difference is out of range.
    pub fn checked_sub(self, other: Money) -> Result<Money, MoneyError> {
        if self.currency != other.currency {
            return Err(MoneyError::CurrencyMismatch);
        }
        self.minor
            .checked_sub(other.minor)
            .map(|m| Money::new(m, self.currency))
            .ok_or(MoneyError::Overflow)
    }

    /// The amount with its sign flipped; `Overflow` for `i64::MIN` minor units.
    pub fn checked_neg(self) -> Result<Money, MoneyError> {
        self.minor
            .checked_neg()
            .map(|m| Money::new(m, self.currency))
            .ok_or(MoneyError::Overflow)
    }

    /// The amount times `n`, e.g. a unit price times a quantity.
    ///
    /// # Errors
    ///
    /// [`MoneyError::Overflow`] if the product is out of range.
    pub fn checked_mul(self, n: i64) -> Result<Money, MoneyError> {
        self.minor
            .checked_mul(n)
            .map(|m| Money::new(m, self.currency))
            .ok_or(MoneyError::Overflow)
    }
}

/// # Panics
/// For `i64::MIN` minor units, in every build profile: a wrapped amount would keep its sign.
/// Use [`Money::checked_neg`] on untrusted amounts.
impl std::ops::Neg for Money {
    type Output = Money;

    fn neg(self) -> Money {
        match self.checked_neg() {
            Ok(m) => m,
            Err(_) => panic!("attempt to negate the smallest amount"),
        }
    }
}

/// The decimal text of an amount, written straight to where it goes.
struct Amount(Money);

impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let exp = self.0.currency.exponent();
        let sign = if self.0.minor < 0 { "-" } else { "" };
        let abs = self.0.minor.unsigned_abs();
        if exp == 0 {
            return write!(f, "{sign}{abs}");
        }
        let scale = 10u64.pow(exp);
        let (whole, rest) = (abs / scale, abs % scale);
        write!(f, "{sign}{whole}.{rest:0width$}", width = exp as usize)
    }
}

impl Serialize for Amount {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", Amount(*self), self.currency.code())
    }
}

#[derive(Serialize)]
struct Out {
    amount: Amount,
    currency: Currency,
}

#[derive(Deserialize)]
struct In<'a> {
    /// Borrowed from the input where that is possible.
    #[serde(borrow)]
    amount: std::borrow::Cow<'a, str>,
    currency: Currency,
}

impl Serialize for Money {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Out {
            amount: Amount(*self),
            currency: self.currency,
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for Money {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let w = In::deserialize(d)?;
        Money::parse(&w.amount, w.currency).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for Money {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Money".into()
    }

    fn json_schema(g: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let currency = g.subschema_for::<Currency>();
        schemars::json_schema!({
            "type": "object",
            "description": "An amount of money: decimal string (never a float) + currency. IRR is in rials.",
            "required": ["amount", "currency"],
            "properties": {
                "amount": {"type": "string", "pattern": "^-?[0-9]+(\\.[0-9]+)?$", "examples": ["1250000"]},
                "currency": currency
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_smallest_amount_round_trips_and_does_not_negate() {
        for c in [Currency::Irr, Currency::Usd] {
            for minor in [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX] {
                let m = Money::new(minor, c);
                assert_eq!(Money::parse(&m.amount_string(), c), Ok(m));
            }
            assert_eq!(
                Money::new(i64::MIN, c).checked_neg(),
                Err(MoneyError::Overflow)
            );
            assert_eq!(Money::new(5, c).checked_neg(), Ok(-Money::new(5, c)));
        }
        assert_eq!(
            Money::parse("9223372036854775808", Currency::Irr),
            Err(MoneyError::Overflow)
        );
    }

    #[test]
    fn parse_and_format() {
        assert_eq!(
            Money::parse("12.5", Currency::Usd),
            Ok(Money::new(1250, Currency::Usd))
        );
        assert_eq!(Money::new(1250, Currency::Usd).amount_string(), "12.50");
        assert_eq!(Money::new(-5, Currency::Usd).amount_string(), "-0.05");
        assert_eq!(Money::irr(1_250_000).amount_string(), "1250000");
        assert_eq!(Money::parse("1.000", Currency::Irr), Ok(Money::irr(1)));
        assert_eq!(
            Money::parse("1.5", Currency::Irr),
            Err(MoneyError::TooPrecise)
        );
        assert_eq!(Money::parse("1.", Currency::Usd), Err(MoneyError::Format));
        assert_eq!(Money::parse("1e3", Currency::Usd), Err(MoneyError::Format));
        assert_eq!(
            Money::parse("0.000001", Currency::Usdt),
            Ok(Money::new(1, Currency::Usdt))
        );
    }

    #[test]
    fn wire_format() {
        let m = Money::new(1999, Currency::Usd);
        let v = serde_json::to_value(m).expect("ser");
        assert_eq!(v, serde_json::json!({"amount": "19.99", "currency": "USD"}));
        assert_eq!(serde_json::from_value::<Money>(v).expect("de"), m);
        assert!(
            serde_json::from_value::<Money>(serde_json::json!({"amount": 1, "currency": "USD"}))
                .is_err()
        );
    }

    #[test]
    fn arithmetic_guards() {
        assert_eq!(
            Money::irr(1).checked_add(Money::new(1, Currency::Usd)),
            Err(MoneyError::CurrencyMismatch)
        );
        assert_eq!(
            Money::irr(i64::MAX).checked_add(Money::irr(1)),
            Err(MoneyError::Overflow)
        );
        assert_eq!(Money::irr(5).checked_sub(Money::irr(7)), Ok(Money::irr(-2)));
        assert_eq!(
            Money::irr(1).checked_sub(Money::new(1, Currency::Usd)),
            Err(MoneyError::CurrencyMismatch)
        );
        assert_eq!(
            Money::irr(i64::MIN).checked_sub(Money::irr(1)),
            Err(MoneyError::Overflow)
        );
        let price = Money::new(1999, Currency::Usd);
        assert_eq!(price.checked_mul(3), Ok(Money::new(5997, Currency::Usd)));
        assert_eq!(price.checked_mul(-1), price.checked_neg());
        assert_eq!(price.checked_mul(i64::MAX), Err(MoneyError::Overflow));
    }

    #[test]
    fn whitespace_is_refused_as_in_the_schema() {
        for s in [" 1", "1 ", "\t1", "1\n", "- 1", "+1", ""] {
            assert_eq!(
                Money::parse(s, Currency::Irr),
                Err(MoneyError::Format),
                "{s:?}"
            );
            let wire = serde_json::json!({"amount": s, "currency": "IRR"});
            assert!(serde_json::from_value::<Money>(wire).is_err(), "{s:?}");
        }
    }

    #[test]
    fn codes_are_found_in_any_case() {
        for c in Currency::ALL {
            assert_eq!(Currency::from_code(c.code()), Some(c));
            assert_eq!(Currency::from_code(&c.code().to_lowercase()), Some(c));
        }
        for unknown in ["", "US", "USDT ", "GBP"] {
            assert_eq!(Currency::from_code(unknown), None, "{unknown:?}");
        }
    }
}
