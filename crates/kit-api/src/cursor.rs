//! Opaque keyset cursors for newest-first lists (`?cursor=` / `next_cursor`).
//!
//! A cursor is the sort key (a timestamp) plus the row id of the last row served: seen as
//! `(key, id) < (cursor.key, cursor.id)` it continues a `ORDER BY key DESC, id DESC` list without
//! an `OFFSET`, so a deep page costs the same as the first and rows inserted meanwhile can neither
//! repeat nor hide an older row. Layout (base64url, no padding): version byte `1`, the timestamp
//! as big-endian microseconds since the epoch (`i64`), the id (16 bytes).

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Datelike as _, Utc};
use kit_http::ApiError;
use schemars::JsonSchema;
use serde::Serialize;
use uuid::Uuid;

const VERSION: u8 = 1;
const LEN: usize = 1 + 8 + 16;
/// Length of the text: base64 without padding.
const TEXT_LEN: usize = (LEN * 4).div_ceil(3);

/// Whether `at` lies in the years 1 to 9999. RFC 3339 text and a forged cursor can carry instants
/// far outside, which Postgres refuses with an error: check every caller-supplied time with this
/// before it reaches a query, and answer `field_invalid`.
#[must_use]
pub fn in_range(at: DateTime<Utc>) -> bool {
    (1..=9999).contains(&at.year())
}

/// A page of a list that can also be walked with a cursor: `{results, count, next_cursor}`.
/// `next_cursor` is `null` on the last page and for orderings that cannot be walked by cursor.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "CursorPage{T}")]
pub struct CursorPage<T> {
    /// The rows of this page, newest first.
    pub results: Vec<T>,
    /// Total number of items in the list.
    pub count: i64,
    /// Pass as `cursor` to get the next (older) page; `null` when there is none.
    pub next_cursor: Option<String>,
}

/// Position after a row: its sort timestamp and id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    /// Sort timestamp of the last row served, encoded with microsecond precision.
    pub at: DateTime<Utc>,
    /// Id of that row; breaks ties between equal timestamps.
    pub id: Uuid,
}

impl Cursor {
    /// The position after `row` (its sort timestamp and id).
    pub fn after(at: DateTime<Utc>, id: Uuid) -> Self {
        Cursor { at, id }
    }

    /// Opaque text for `next_cursor`.
    pub fn encode(&self) -> String {
        let mut b = [0u8; LEN];
        b[0] = VERSION;
        b[1..9].copy_from_slice(&self.at.timestamp_micros().to_be_bytes());
        b[9..].copy_from_slice(self.id.as_bytes());
        URL_SAFE_NO_PAD.encode(b)
    }

    /// 422 `field_invalid` on `cursor` for anything that is not a cursor this API issued.
    pub fn decode(s: &str) -> Result<Cursor, ApiError> {
        let bad = || ApiError::validation().field("cursor", "field_invalid");
        if s.len() != TEXT_LEN {
            return Err(bad());
        }
        let b = URL_SAFE_NO_PAD.decode(s).map_err(|_| bad())?;
        let b: [u8; LEN] = b.try_into().map_err(|_| bad())?;
        if b[0] != VERSION {
            return Err(bad());
        }
        let micros = i64::from_be_bytes(b[1..9].try_into().map_err(|_| bad())?);
        let at = DateTime::from_timestamp_micros(micros)
            .filter(|at| in_range(*at))
            .ok_or_else(bad)?;
        let id = Uuid::from_slice(&b[9..]).map_err(|_| bad())?;
        Ok(Cursor { at, id })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let c = Cursor {
            at: DateTime::from_timestamp_micros(1_766_400_000_123_456).unwrap_or_default(),
            id: Uuid::from_u128(0xabcdef),
        };
        assert_eq!(Cursor::decode(&c.encode()).ok(), Some(c));
    }

    #[test]
    fn known_bytes() {
        // Pinned so cursors issued before the move to the kit stay valid.
        let c = Cursor::after(
            DateTime::from_timestamp_micros(1_766_400_000_123_456).unwrap_or_default(),
            Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef),
        );
        let mut want = vec![1u8];
        want.extend(1_766_400_000_123_456i64.to_be_bytes());
        want.extend(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef_u128.to_be_bytes());
        assert_eq!(c.encode(), URL_SAFE_NO_PAD.encode(&want));
    }

    #[test]
    fn rejects_garbage() {
        for s in ["", "!!!", "AAAA", &URL_SAFE_NO_PAD.encode([2u8; LEN])] {
            assert!(Cursor::decode(s).is_err(), "{s}");
        }
        assert!(Cursor::decode(&URL_SAFE_NO_PAD.encode([1u8; LEN + 1])).is_err());
    }

    #[test]
    fn rejects_times_outside_years_1_to_9999() {
        let decode = |t: &str| {
            let at: DateTime<Utc> = t.parse().expect("a time chrono can hold");
            Cursor::decode(&Cursor::after(at, Uuid::nil()).encode())
        };
        for ok in ["0001-01-01T00:00:00Z", "9999-12-31T23:59:59Z"] {
            assert!(decode(ok).is_ok(), "{ok}");
        }
        for bad in ["0000-12-31T23:59:59Z", "+10000-01-01T00:00:00Z"] {
            let e = decode(bad).expect_err(bad);
            assert_eq!(e.fields["cursor"], ["field_invalid"], "{bad}");
        }
    }
}
