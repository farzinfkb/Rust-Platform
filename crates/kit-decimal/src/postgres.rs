//! `NUMERIC` of Postgres.
//!
//! In its binary form a number is a row of digits to the base 10,000, the first of which counts 10,000^`weight`. Before
//! them are four `i16`: how many there are, the weight, the sign and how many decimals are shown.

use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::postgres::types::Oid;
use sqlx::postgres::{PgArgumentBuffer, PgHasArrayType, PgTypeInfo, PgValueFormat, PgValueRef};
use sqlx::{Decode, Encode, Postgres, Type};

use crate::{Decimal, DecimalError, MAX_DIGITS};

/// `numeric` and `numeric[]` in every version of Postgres.
const NUMERIC: Oid = Oid(1700);
const NUMERIC_ARRAY: Oid = Oid(1231);

const POSITIVE: u16 = 0x0000;
const NEGATIVE: u16 = 0x4000;
const BASE: i128 = 10_000;

/// Why a column could not be read.
#[derive(Debug, thiserror::Error)]
enum ReadError {
    /// `NaN` and the infinities, which are no decimal numbers.
    #[error("the number is NaN or infinite")]
    NotANumber,
    #[error("a NUMERIC of a form that Postgres does not send")]
    Malformed,
    #[error(transparent)]
    Decimal(#[from] DecimalError),
}

impl Type<Postgres> for Decimal {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(NUMERIC)
    }
}

impl PgHasArrayType for Decimal {
    fn array_type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(NUMERIC_ARRAY)
    }
}

impl Encode<'_, Postgres> for Decimal {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        buf.extend_from_slice(&to_binary(*self));
        Ok(IsNull::No)
    }
}

impl Decode<'_, Postgres> for Decimal {
    fn decode(value: PgValueRef<'_>) -> Result<Self, BoxDynError> {
        Ok(match value.format() {
            PgValueFormat::Binary => from_binary(value.as_bytes()?)?,
            PgValueFormat::Text => from_text(value.as_str()?)?,
        })
    }
}

fn from_text(text: &str) -> Result<Decimal, ReadError> {
    match text {
        "NaN" | "Infinity" | "-Infinity" => Err(ReadError::NotANumber),
        number => Ok(Decimal::parse(number)?),
    }
}

fn to_binary(value: Decimal) -> Vec<u8> {
    // Whole groups of four decimals. The whole part and the rest are apart, for together they could overflow.
    let behind = value.scale.div_ceil(4);
    let one = 10i128.pow(value.scale);
    let size = value.mantissa.abs();
    let mut whole = size / one;
    let mut rest = (size % one) * 10i128.pow(behind * 4 - value.scale);
    // The last group first.
    let mut groups: Vec<i16> = Vec::with_capacity(20);
    for _ in 0..behind {
        groups.push((rest % BASE) as i16);
        rest /= BASE;
    }
    while whole > 0 {
        groups.push((whole % BASE) as i16);
        whole /= BASE;
    }
    // At most nine groups on each side of the point.
    let weight = groups.len() as i16 - behind as i16 - 1;
    let sign = if value.is_negative() {
        NEGATIVE
    } else {
        POSITIVE
    };
    let mut bytes = Vec::with_capacity(8 + groups.len() * 2);
    bytes.extend_from_slice(&(groups.len() as i16).to_be_bytes());
    bytes.extend_from_slice(&weight.to_be_bytes());
    bytes.extend_from_slice(&sign.to_be_bytes());
    bytes.extend_from_slice(&(value.scale as i16).to_be_bytes());
    for group in groups.iter().rev() {
        bytes.extend_from_slice(&group.to_be_bytes());
    }
    bytes
}

fn from_binary(bytes: &[u8]) -> Result<Decimal, ReadError> {
    let (words, odd) = bytes.as_chunks::<2>();
    let words: Vec<u16> = words.iter().map(|w| u16::from_be_bytes(*w)).collect();
    let [count, weight, sign, _shown, groups @ ..] = &words[..] else {
        return Err(ReadError::Malformed);
    };
    let negative = match *sign {
        POSITIVE => false,
        NEGATIVE => true,
        _ => return Err(ReadError::NotANumber),
    };
    if !odd.is_empty()
        || groups.len() != usize::from(*count)
        || groups.iter().any(|g| i128::from(*g) >= BASE)
    {
        return Err(ReadError::Malformed);
    }
    let Some(last) = groups.iter().rposition(|g| *g != 0) else {
        return Ok(Decimal::ZERO);
    };
    let mut mantissa = 0i128;
    // How many decimals there are up to the group in hand. Negative before the point.
    let mut decimals = -4 * (i32::from(weight.cast_signed()) + 1);
    for (i, group) in groups[..=last].iter().enumerate() {
        let (mut digits, mut group) = (4u32, i128::from(*group));
        // The zeros at the end of the last group are no digits, and with them a long number could overflow.
        while i == last && group % 10 == 0 {
            group /= 10;
            digits -= 1;
        }
        mantissa = mantissa
            .checked_mul(10i128.pow(digits))
            .and_then(|m| m.checked_add(group))
            .ok_or(DecimalError::TooManyDigits)?;
        decimals += digits.cast_signed();
    }
    if decimals < 0 {
        // Zeros before the point that Postgres leaves out.
        let zeros = decimals.unsigned_abs();
        if zeros > MAX_DIGITS {
            return Err(DecimalError::TooManyDigits.into());
        }
        mantissa = mantissa
            .checked_mul(10i128.pow(zeros))
            .ok_or(DecimalError::TooManyDigits)?;
        decimals = 0;
    }
    let mantissa = if negative { -mantissa } else { mantissa };
    Ok(Decimal::new(mantissa, decimals.unsigned_abs())?)
}
