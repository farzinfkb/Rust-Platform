//! Sums and products, which are exact, and what has to round.

use crate::{Decimal, DecimalError, LIMIT, MAX_DIGITS};

/// What happens to digits that are not kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Rounding {
    /// Towards zero: `1.9` to `1`, `-1.9` to `-1`.
    Down,
    /// Away from zero: `1.1` to `2`, `-1.1` to `-2`.
    Up,
    /// To the smaller number: `1.9` to `1`, `-1.1` to `-2`.
    Floor,
    /// To the greater number: `1.1` to `2`, `-1.9` to `-1`.
    Ceil,
    /// To the nearest, and from the middle to the even digit: `1.5` and `2.5` to `2`.
    HalfEven,
    /// To the nearest, and from the middle away from zero: `1.5` to `2`, `-2.5` to `-3`. Postgres rounds a `NUMERIC` like
    /// this.
    HalfUp,
}

/// What was left of a division, compared to the divisor.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rest {
    Nothing,
    BelowHalf,
    Half,
    AboveHalf,
}

impl Rest {
    /// Of `rest / divisor`. The rest is smaller than the divisor.
    fn of(rest: i128, divisor: i128) -> Self {
        if rest == 0 {
            return Self::Nothing;
        }
        // Without doubling, which could overflow.
        match rest.cmp(&(divisor - rest)) {
            std::cmp::Ordering::Less => Self::BelowHalf,
            std::cmp::Ordering::Equal => Self::Half,
            std::cmp::Ordering::Greater => Self::AboveHalf,
        }
    }
}

impl Rounding {
    /// The rounded number, with its sign, of one whose size is `quotient` and `rest`.
    fn apply(self, quotient: i128, rest: Rest, negative: bool) -> i128 {
        let further = rest != Rest::Nothing
            && match self {
                Self::Down => false,
                Self::Up => true,
                Self::Floor => negative,
                Self::Ceil => !negative,
                Self::HalfEven => match rest {
                    Rest::Half => quotient % 2 == 1,
                    rest => rest == Rest::AboveHalf,
                },
                Self::HalfUp => rest != Rest::BelowHalf,
            };
        let size = quotient + i128::from(further);
        if negative { -size } else { size }
    }
}

impl Decimal {
    /// `self + other`, exactly.
    ///
    /// # Errors
    /// [`DecimalError::TooManyDigits`] when the sum does not fit.
    pub fn checked_add(self, other: Self) -> Result<Self, DecimalError> {
        let scale = self.scale.max(other.scale);
        // When this overflows, the other number has a last digit that the sum keeps, so the sum does not fit either.
        let widen = |d: Self| d.mantissa.checked_mul(10i128.pow(scale - d.scale));
        let sum = widen(self)
            .zip(widen(other))
            .and_then(|(a, b)| a.checked_add(b))
            .ok_or(DecimalError::TooManyDigits)?;
        Self::new(sum, scale)
    }

    /// `self - other`, exactly.
    ///
    /// # Errors
    /// [`DecimalError::TooManyDigits`] when the difference does not fit.
    pub fn checked_sub(self, other: Self) -> Result<Self, DecimalError> {
        self.checked_add(-other)
    }

    /// `self * other`, exactly. The product has as many decimals as both together, so round what is multiplied again
    /// and again.
    ///
    /// # Errors
    /// [`DecimalError::TooManyDigits`] when the product does not fit.
    pub fn checked_mul(self, other: Self) -> Result<Self, DecimalError> {
        let (mut a, mut b) = (self.mantissa, other.mantissa);
        let mut scale = self.scale + other.scale;
        // Zeros at the end of the product are taken away before it is made: it could overflow with them and fit without.
        while scale > 0 && a != 0 && b != 0 {
            if a % 10 == 0 {
                a /= 10;
            } else if b % 10 == 0 {
                b /= 10;
            } else if a % 2 == 0 && b % 5 == 0 {
                a /= 2;
                b /= 5;
            } else if a % 5 == 0 && b % 2 == 0 {
                a /= 5;
                b /= 2;
            } else {
                break;
            }
            scale -= 1;
        }
        Self::new(a.checked_mul(b).ok_or(DecimalError::TooManyDigits)?, scale)
    }

    /// `self / by` with at most `decimals` digits after the point. It is rounded once, from the exact quotient.
    ///
    /// # Errors
    /// [`DecimalError::DivisionByZero`], and [`DecimalError::TooManyDigits`] when the quotient does not fit with that many
    /// decimals. Zeros count when more digits would follow, so whether it fits does not hang on the last digits. Ask for
    /// fewer decimals then.
    pub fn checked_div(
        self,
        by: Self,
        decimals: u32,
        rounding: Rounding,
    ) -> Result<Self, DecimalError> {
        if by.is_zero() {
            return Err(DecimalError::DivisionByZero);
        }
        if self.is_zero() {
            return Ok(Self::ZERO);
        }
        let negative = self.is_negative() != by.is_negative();
        let (size, divisor) = (self.mantissa.abs(), by.mantissa.abs());
        // The quotient, without its point, is size * 10^more / divisor / 10^fewer. One of the two is zero.
        // No quotient has as many decimals as this leaves, and the sum with those of `by` cannot overflow.
        let decimals = decimals.min(u32::MAX - MAX_DIGITS);
        let have = by.scale + decimals;
        let (more, fewer) = (
            have.saturating_sub(self.scale),
            self.scale.saturating_sub(have),
        );
        let (quotient, rest, scale) = if fewer == 0 {
            long_division(size, divisor, more, decimals)?
        } else {
            match divisor.checked_mul(10i128.pow(fewer)) {
                Some(divisor) => (size / divisor, Rest::of(size % divisor, divisor), decimals),
                // More than a hundred times what is divided.
                None => (0, Rest::BelowHalf, decimals),
            }
        };
        Self::new(rounding.apply(quotient, rest, negative), scale)
    }

    /// With at most `decimals` digits after the point.
    #[must_use]
    pub fn round(self, decimals: u32, rounding: Rounding) -> Self {
        if decimals >= self.scale {
            return self;
        }
        let (size, divisor) = (self.mantissa.abs(), 10i128.pow(self.scale - decimals));
        let rest = Rest::of(size % divisor, divisor);
        // At least one digit is gone, so there is room for the one that rounding can add.
        Self::normalised(
            rounding.apply(size / divisor, rest, self.is_negative()),
            decimals,
        )
    }

    /// The multiple of `step` next to it, such as the tick of a price or the lot of a quantity. [`Rounding::HalfEven`] goes
    /// from the middle to the even multiple.
    ///
    /// # Errors
    /// [`DecimalError::InvalidStep`] when the step is not greater than zero, and [`DecimalError::TooManyDigits`] when the
    /// number of steps, or the result, does not fit.
    pub fn round_to_step(self, step: Self, rounding: Rounding) -> Result<Self, DecimalError> {
        if !step.is_positive() {
            return Err(DecimalError::InvalidStep);
        }
        self.checked_div(step, 0, rounding)?.checked_mul(step)
    }

    /// Whether it is a whole number of steps. Zero is one.
    ///
    /// # Errors
    /// [`DecimalError::InvalidStep`] when the step is not greater than zero.
    pub fn is_multiple_of(self, step: Self) -> Result<bool, DecimalError> {
        if !step.is_positive() {
            return Err(DecimalError::InvalidStep);
        }
        if self.scale > step.scale {
            // A step too wide for this is greater than the value.
            let step = step
                .mantissa
                .checked_mul(10i128.pow(self.scale - step.scale));
            return Ok(self.is_zero() || step.is_some_and(|step| self.mantissa % step == 0));
        }
        // The rest of the value with as many decimals as the step, without making that value.
        let mut rest = self.mantissa % step.mantissa;
        for _ in self.scale..step.scale {
            rest = rest * 10 % step.mantissa;
        }
        Ok(rest == 0)
    }
}

/// `size * 10^digits / divisor`, one digit after the other, so nothing gets wider than the quotient. The last `decimals`
/// digits are behind the point. Those that would only be zeros are left out; the last value is how many are there.
fn long_division(
    size: i128,
    divisor: i128,
    digits: u32,
    decimals: u32,
) -> Result<(i128, Rest, u32), DecimalError> {
    let (mut quotient, mut rest) = (size / divisor, size % divisor);
    let mut left = digits;
    while left > 0 && (rest != 0 || left > decimals) {
        // Smaller than ten times LIMIT, both of them.
        rest *= 10;
        quotient = quotient * 10 + rest / divisor;
        rest %= divisor;
        if quotient >= LIMIT {
            return Err(DecimalError::TooManyDigits);
        }
        left -= 1;
    }
    Ok((quotient, Rest::of(rest, divisor), decimals - left))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Rounding; 6] = [
        Rounding::Down,
        Rounding::Up,
        Rounding::Floor,
        Rounding::Ceil,
        Rounding::HalfEven,
        Rounding::HalfUp,
    ];

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn largest() -> Decimal {
        d(&"9".repeat(36))
    }

    fn smallest() -> Decimal {
        Decimal::new(1, MAX_DIGITS).unwrap()
    }

    const TOO_MANY: Result<Decimal, DecimalError> = Err(DecimalError::TooManyDigits);

    #[test]
    fn sums_are_exact() {
        assert_eq!(d("0.1").checked_add(d("0.2")), Ok(d("0.3")));
        assert_eq!(d("1.75").checked_sub(d("2")), Ok(d("-0.25")));
        assert_eq!(d("1.5").checked_sub(d("1.5")), Ok(Decimal::ZERO));
        assert_eq!(largest().checked_sub(largest()), Ok(Decimal::ZERO));
        assert_eq!(largest().checked_add(Decimal::ONE), TOO_MANY);
        assert_eq!(largest().checked_add(smallest()), TOO_MANY);
        assert_eq!((-largest()).checked_sub(Decimal::ONE), TOO_MANY);
        // Fits only because the decimals add up to a whole number.
        let half = d(&format!("{}.5", "9".repeat(35)));
        assert_eq!(
            half.checked_add(d("0.5")).unwrap().to_string(),
            format!("1{}", "0".repeat(35))
        );
        assert_eq!(largest().checked_add(Decimal::ZERO), Ok(largest()));
    }

    #[test]
    fn products_are_exact() {
        assert_eq!(d("0.1").checked_mul(d("-0.2")), Ok(d("-0.02")));
        assert_eq!(d("0.5").checked_mul(d("4")), Ok(d("2")));
        assert_eq!(largest().checked_mul(Decimal::ZERO), Ok(Decimal::ZERO));
        assert_eq!(largest().checked_mul(d("-1")), Ok(-largest()));
        assert_eq!(largest().checked_mul(d("2")), TOO_MANY);
        assert_eq!(largest().checked_mul(largest()), TOO_MANY);
        assert_eq!(smallest().checked_mul(d("0.1")), TOO_MANY);
        // The product fits, and the digits of both one after the other do not.
        let wide = d("0.0000000000000000000000001");
        assert_eq!(
            d(&format!("1{}", "0".repeat(35))).checked_mul(wide),
            Ok(d("10000000000"))
        );
        let (twos, fives) = (
            Decimal::from(1u64 << 63),
            Decimal::new(5i128.pow(50), 36).unwrap(),
        );
        // 2^63 * 5^50 / 10^36 is 2^27 * 5^14.
        assert_eq!(
            twos.checked_mul(fives),
            Decimal::new(2i128.pow(27) * 5i128.pow(14), 0)
        );
    }

    #[test]
    fn a_quotient_is_rounded_once_and_as_told() {
        let third = |rounding| {
            d("-1")
                .checked_div(d("3"), 4, rounding)
                .unwrap()
                .to_string()
        };
        assert_eq!(
            ALL.map(third),
            [
                "-0.3333", "-0.3334", "-0.3334", "-0.3333", "-0.3333", "-0.3333"
            ]
        );
        assert_eq!(
            d("1").checked_div(d("0.001"), 0, Rounding::Down),
            Ok(d("1000"))
        );
        assert_eq!(
            d("1").checked_div(d("8"), 90, Rounding::Down),
            Ok(d("0.125"))
        );
        assert_eq!(
            d("0").checked_div(d("7"), 2, Rounding::Up),
            Ok(Decimal::ZERO)
        );
        assert_eq!(
            d("1").checked_div(d("0"), 2, Rounding::Up),
            Err(DecimalError::DivisionByZero)
        );
        assert_eq!(
            d("0").checked_div(d("0"), 2, Rounding::Up),
            Err(DecimalError::DivisionByZero)
        );
        // Zeros behind the point do not make it too long.
        assert_eq!(
            largest().checked_div(Decimal::ONE, 20, Rounding::Down),
            Ok(largest())
        );
        assert_eq!(largest().checked_div(d("17"), 20, Rounding::Down), TOO_MANY);
        assert_eq!(d("1").checked_div(d("3"), 37, Rounding::Down), TOO_MANY);
        assert_eq!(
            d("1").checked_div(d("3"), u32::MAX, Rounding::Down),
            TOO_MANY
        );
        assert_eq!(
            largest().checked_div(smallest(), 0, Rounding::Down),
            TOO_MANY
        );
        // As small as it gets, and still not zero.
        let tiny = |rounding| smallest().checked_div(largest(), 2, rounding).unwrap();
        assert_eq!(tiny(Rounding::Up), d("0.01"));
        assert_eq!(tiny(Rounding::HalfEven), Decimal::ZERO);
    }

    #[test]
    fn as_many_decimals_as_there_are_can_be_asked_for() {
        for (a, b, quotient) in [
            ("1", "0.001", "1000"),
            ("0.01", "0.001", "10"),
            ("1", "0.008", "125"),
            ("-0.5", "0.4", "-1.25"),
        ] {
            for decimals in [2, 40, u32::MAX - 36, u32::MAX - 2, u32::MAX] {
                assert_eq!(
                    d(a).checked_div(d(b), decimals, Rounding::Down),
                    Ok(d(quotient)),
                    "{a} / {b} with {decimals}"
                );
            }
        }
    }

    #[test]
    fn quotients_agree_with_whole_numbers() {
        // The nearest whole numbers around 100 * a / b, against the definition of each way.
        for (a, b) in (-40i128..=40).flat_map(|a| (1i128..=16).map(move |b| (a, b))) {
            let (floor, over) = ((100 * a).div_euclid(b), (100 * a).rem_euclid(b));
            let ceil = floor + i128::from(over > 0);
            let (down, up) = if a < 0 { (ceil, floor) } else { (floor, ceil) };
            let nearest = |middle| match (2 * over).cmp(&b) {
                std::cmp::Ordering::Less => floor,
                std::cmp::Ordering::Equal => middle,
                std::cmp::Ordering::Greater => ceil,
            };
            let even = nearest(if floor % 2 == 0 { floor } else { ceil });
            let expected = [down, up, floor, ceil, even, nearest(up)];
            for (rounding, expected) in ALL.into_iter().zip(expected) {
                let quotient = |a, b| {
                    Decimal::new(a, 0).unwrap().checked_div(
                        Decimal::new(b, 0).unwrap(),
                        2,
                        rounding,
                    )
                };
                let expected = Decimal::new(expected, 2);
                assert_eq!(quotient(a, b), expected, "{a} / {b} {rounding:?}");
                assert_eq!(quotient(-a, -b), expected, "{a} / {b} {rounding:?}");
            }
        }
    }

    #[test]
    fn rounding_agrees_with_whole_numbers() {
        // Every value from -3.00 to 3.00, to whole numbers, against the definition of each way.
        for hundredths in -300i128..=300 {
            let value = Decimal::new(hundredths, 2).unwrap();
            let (floor, over) = (hundredths.div_euclid(100), hundredths.rem_euclid(100));
            let ceil = floor + i128::from(over > 0);
            let (down, up) = if hundredths < 0 {
                (ceil, floor)
            } else {
                (floor, ceil)
            };
            let half_up = match over {
                50 => up,
                0..50 => floor,
                _ => ceil,
            };
            let even = match over {
                50 if floor % 2 == 0 => floor,
                0..50 => floor,
                _ => ceil,
            };
            for (rounding, expected) in ALL.into_iter().zip([down, up, floor, ceil, even, half_up])
            {
                let expected = Decimal::new(expected, 0).unwrap();
                assert_eq!(value.round(0, rounding), expected, "{value} {rounding:?}");
                assert_eq!(value.checked_div(Decimal::ONE, 0, rounding), Ok(expected));
                let step = d("0.01");
                assert_eq!(value.round_to_step(step, rounding), Ok(value));
            }
        }
        assert_eq!(d("1.005").round(2, Rounding::HalfEven), d("1"));
        assert_eq!(d("1.5").round(7, Rounding::Up), d("1.5"));
        let nines = d(&format!("0.{}", "9".repeat(36)));
        assert_eq!(nines.round(35, Rounding::Up), Decimal::ONE);
        assert_eq!(
            d(&format!("{}.9", "9".repeat(35)))
                .round(0, Rounding::Up)
                .decimals(),
            0
        );
    }

    #[test]
    fn steps() {
        let to = |value: &str, step: &str, rounding| d(value).round_to_step(d(step), rounding);
        assert_eq!(to("10.37", "0.25", Rounding::Down), Ok(d("10.25")));
        assert_eq!(to("10.37", "0.25", Rounding::Up), Ok(d("10.5")));
        assert_eq!(to("-10.37", "0.25", Rounding::Floor), Ok(d("-10.5")));
        assert_eq!(to("-10.37", "0.25", Rounding::Ceil), Ok(d("-10.25")));
        assert_eq!(to("12345", "100", Rounding::Down), Ok(d("12300")));
        // Three quarters is in the middle of one and two halves, and two is even.
        assert_eq!(to("0.75", "0.5", Rounding::HalfEven), Ok(d("1")));
        assert_eq!(to("0.25", "0.5", Rounding::HalfEven), Ok(d("0")));
        assert_eq!(to("0.3", "0.5", Rounding::Down), Ok(Decimal::ZERO));
        for step in ["0", "-0.5"] {
            assert_eq!(
                to("1", step, Rounding::Down),
                Err(DecimalError::InvalidStep)
            );
        }
        assert_eq!(
            largest().round_to_step(smallest(), Rounding::Down),
            TOO_MANY
        );
        assert_eq!(d("0.75").is_multiple_of(d("0.25")), Ok(true));
        assert_eq!(d("0.8").is_multiple_of(d("0.25")), Ok(false));
        assert_eq!(d("0").is_multiple_of(d("0.25")), Ok(true));
        assert_eq!(d("-12345").is_multiple_of(d("5")), Ok(true));
        assert_eq!(d("0.5").is_multiple_of(d("100")), Ok(false));
        // The number of steps is too long for a number, and the answer is not.
        let third = d(&format!("0.{}", "3".repeat(36)));
        assert_eq!(d("10.4").is_multiple_of(third), Ok(false));
        assert_eq!(largest().is_multiple_of(smallest()), Ok(true));
        assert_eq!(smallest().is_multiple_of(largest()), Ok(false));
        assert_eq!(Decimal::ZERO.is_multiple_of(largest()), Ok(true));
        assert_eq!(
            d("1").is_multiple_of(d("0")),
            Err(DecimalError::InvalidStep)
        );
    }
}
