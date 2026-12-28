//! Exact decimal numbers, for prices, quantities and rates that have more digits than a currency has minor units. An
//! amount of money in a known currency is a `Money` of `kit-money`.
//!
//! - **No floats.** There is no conversion from or to `f64`, and JSON has the number as a string.
//! - **No silent rounding.** Sums and products are exact or an error. What has to round says how ([`Rounding`]).
//!   Postgres does round, without an error, what goes into a column with fewer decimals: use [`Decimal::round`] before.
//! - **One form of each value.** `1.50` and `1.5` are equal, hash alike and print as `1.5`.
//!
//! A [`Decimal`] has up to [`MAX_DIGITS`] digits, before and after the point together.
//!
//! ```
//! use kit_decimal::{Decimal, Rounding};
//!
//! let price: Decimal = "0.07231".parse()?;
//! let budget: Decimal = "250".parse()?;
//! let step: Decimal = "0.5".parse()?;
//! // As much as the budget buys, in steps that the seller accepts.
//! let quantity = budget
//!     .checked_div(price, 8, Rounding::Down)?
//!     .round_to_step(step, Rounding::Down)?;
//! assert_eq!(quantity.to_string(), "3457");
//! assert_eq!(quantity.checked_mul(price)?.to_string(), "249.97567");
//! # Ok::<(), kit_decimal::DecimalError>(())
//! ```
//!
//! With the feature `sqlx` it is a `NUMERIC` column of Postgres. Without it the crate does no I/O and builds for wasm32.

#![cfg_attr(
    test,
    allow(clippy::unwrap_used, reason = "a failed test should panic")
)]

mod arithmetic;
#[cfg(feature = "sqlx")]
mod postgres;
mod text;

use std::cmp::Ordering;

pub use arithmetic::Rounding;

/// The most digits a [`Decimal`] has, before and after the point together. Zeros at the end of a whole number count. A
/// column `NUMERIC(36, n)` holds what has at most `n` decimals and `36 - n` digits before the point. Postgres rounds what
/// has more decimals, and refuses what has more digits before the point.
pub const MAX_DIGITS: u32 = 36;

/// All mantissas are smaller. Ten times this still fits in an `i128`, which the arithmetic relies on.
const LIMIT: i128 = 10i128.pow(MAX_DIGITS);

/// An exact decimal number. See the [crate] for what it promises.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Decimal {
    /// The value is `mantissa / 10^scale`. Without trailing zeros when there are decimals, so each value has one form.
    mantissa: i128,
    /// How many decimals, at most [`MAX_DIGITS`].
    scale: u32,
}

/// Why a [`Decimal`] could not be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DecimalError {
    /// The text is not a plain decimal number: an optional `-`, digits, and optionally a point with digits behind it.
    #[error("not a decimal number")]
    Format,
    /// The value has more than [`MAX_DIGITS`] digits, or more decimals than that.
    #[error("the number has too many digits")]
    TooManyDigits,
    /// A division by zero.
    #[error("division by zero")]
    DivisionByZero,
    /// A step that is zero or negative.
    #[error("a step has to be greater than zero")]
    InvalidStep,
}

impl Decimal {
    /// Zero.
    pub const ZERO: Decimal = Decimal {
        mantissa: 0,
        scale: 0,
    };
    /// One.
    pub const ONE: Decimal = Decimal {
        mantissa: 1,
        scale: 0,
    };

    /// `mantissa / 10^scale`: `new(125, 2)` is `1.25`.
    ///
    /// # Errors
    /// [`DecimalError::TooManyDigits`] when the value needs more than [`MAX_DIGITS`] digits or decimals.
    pub const fn new(mantissa: i128, scale: u32) -> Result<Self, DecimalError> {
        let value = Self::normalised(mantissa, scale);
        if value.scale > MAX_DIGITS || value.mantissa >= LIMIT || value.mantissa <= -LIMIT {
            return Err(DecimalError::TooManyDigits);
        }
        Ok(value)
    }

    /// Without zeros at the end of the decimals. Whether it fits is for the caller to know.
    const fn normalised(mut mantissa: i128, mut scale: u32) -> Self {
        if mantissa == 0 {
            return Self::ZERO;
        }
        while scale > 0 && mantissa % 10 == 0 {
            mantissa /= 10;
            scale -= 1;
        }
        Self { mantissa, scale }
    }

    /// Together with [`Self::decimals`] the value without a point: `125` for `1.25`, and `15` for `1.50`. For the number of
    /// cents, or of another unit with a fixed number of decimals, use [`Self::units`].
    pub const fn mantissa(self) -> i128 {
        self.mantissa
    }

    /// The value as a whole number of units of `10^-decimals`: `units(2)` is `150` for `1.5`.
    ///
    /// # Errors
    /// [`DecimalError::TooManyDigits`] when the value has more decimals ([`Self::round`] takes them away), or when the number
    /// of units does not fit in an `i128`.
    pub const fn units(self, decimals: u32) -> Result<i128, DecimalError> {
        let Some(more) = decimals.checked_sub(self.scale) else {
            return Err(DecimalError::TooManyDigits);
        };
        if self.mantissa == 0 {
            return Ok(0);
        }
        let units = match 10i128.checked_pow(more) {
            Some(factor) => self.mantissa.checked_mul(factor),
            None => None,
        };
        match units {
            Some(units) => Ok(units),
            None => Err(DecimalError::TooManyDigits),
        }
    }

    /// How many digits it has after the point: 2 for `1.25`, 0 for `100`.
    pub const fn decimals(self) -> u32 {
        self.scale
    }

    /// Whether it is zero.
    pub const fn is_zero(self) -> bool {
        self.mantissa == 0
    }

    /// Whether it is less than zero.
    pub const fn is_negative(self) -> bool {
        self.mantissa < 0
    }

    /// Whether it is greater than zero.
    pub const fn is_positive(self) -> bool {
        self.mantissa > 0
    }

    /// The value without its sign.
    #[must_use]
    pub const fn abs(self) -> Self {
        Self {
            mantissa: self.mantissa.abs(),
            scale: self.scale,
        }
    }
}

impl std::ops::Neg for Decimal {
    type Output = Self;

    fn neg(self) -> Self {
        Self {
            mantissa: -self.mantissa,
            scale: self.scale,
        }
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        // The digits before the point, and then those behind it with the same number of decimals. Both fit.
        let parts = |d: &Self| {
            let one = 10i128.pow(d.scale);
            let behind = (d.mantissa % one) * 10i128.pow(MAX_DIGITS - d.scale);
            (d.mantissa / one, behind)
        };
        parts(self).cmp(&parts(other))
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

macro_rules! from_integer {
    ($($integer:ty),*) => {$(
        impl From<$integer> for Decimal {
            fn from(value: $integer) -> Self {
                Self { mantissa: i128::from(value), scale: 0 }
            }
        }
    )*};
}
from_integer!(i32, u32, i64, u64);

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn units_have_as_many_decimals_as_asked_for() {
        let value = Decimal::new(-150, 2).unwrap();
        assert_eq!(value.units(2), Ok(-150));
        assert_eq!(value.units(1), Ok(-15));
        assert_eq!(value.units(0), Err(DecimalError::TooManyDigits));
        assert_eq!(value.units(40), Err(DecimalError::TooManyDigits));
        assert_eq!(value.units(u32::MAX), Err(DecimalError::TooManyDigits));
        assert_eq!(Decimal::ZERO.units(u32::MAX), Ok(0));
    }

    #[test]
    fn a_value_has_one_form() {
        for (mantissa, scale) in [(15, 1), (150, 2), (1_500_000, 6)] {
            assert_eq!(Decimal::new(mantissa, scale), Ok(d("1.5")));
        }
        assert_eq!(Decimal::new(0, 90), Ok(Decimal::ZERO));
        assert_eq!(Decimal::new(100, 0).unwrap().mantissa(), 100);
        assert_eq!(d("-1.25").mantissa(), -125);
        assert_eq!(d("-1.25").decimals(), 2);
        assert_eq!(Decimal::default(), Decimal::ZERO);
    }

    #[test]
    fn digits_and_decimals_have_a_limit() {
        assert!(Decimal::new(LIMIT - 1, 0).is_ok());
        assert!(Decimal::new(1 - LIMIT, MAX_DIGITS).is_ok());
        for (mantissa, scale) in [
            (LIMIT, 0),
            (-LIMIT, 0),
            (i128::MIN, 0),
            (i128::MAX, 5),
            (1, 37),
        ] {
            assert_eq!(
                Decimal::new(mantissa, scale),
                Err(DecimalError::TooManyDigits)
            );
        }
        // Zeros at the end are no digits.
        assert_eq!(Decimal::new(LIMIT, 1).unwrap().mantissa(), LIMIT / 10);
        assert_eq!(Decimal::new(10, 37).unwrap().decimals(), 36);
    }

    #[test]
    fn order_is_that_of_the_values() {
        let (large, small) = ("9".repeat(36), format!("0.{}1", "0".repeat(35)));
        let (low, below) = (format!("-{large}"), format!("-{small}"));
        let ascending = [
            &low,
            "-10",
            "-9",
            "-1.5",
            "-1.45",
            "-1",
            "-0.5",
            &below,
            "0",
            &small,
            "0.5",
            "0.51",
            "1",
            "1.000000000000000001",
            "9",
            "9.99",
            "10",
            &large,
        ]
        .map(d);
        for (i, a) in ascending.iter().enumerate() {
            for (j, b) in ascending.iter().enumerate() {
                assert_eq!(a.cmp(b), i.cmp(&j), "{a} {b}");
            }
        }
    }

    #[test]
    fn signs() {
        assert!(d("-0.1").is_negative() && !d("-0.1").is_positive());
        assert!(d("0.1").is_positive() && !d("0.1").is_negative());
        assert!(d("-0.0").is_zero() && !d("-0").is_negative());
        assert_eq!(-d("1.5"), d("-1.5"));
        assert_eq!(d("-1.5").abs(), d("1.5"));
        assert_eq!(Decimal::from(-7i64), d("-7"));
        assert_eq!(Decimal::from(u64::MAX).to_string(), u64::MAX.to_string());
    }
}
