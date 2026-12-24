//! Input limits, shared by every store so that they refuse the same things.

use std::time::Duration;

use crate::{KvError, Result};

/// Longest key, in bytes of UTF-8. The migration enforces the same number.
pub const MAX_KEY_BYTES: usize = 512;

/// Largest value, in bytes (1 MiB). The migration enforces the same number.
pub const MAX_VALUE_BYTES: usize = 1024 * 1024;

/// Longest time to live (366 days).
pub const MAX_TTL: Duration = Duration::from_hours(366 * 24);

pub(crate) fn key(key: &str) -> Result<()> {
    if key.is_empty() {
        Err(KvError::EmptyKey)
    } else if key.len() > MAX_KEY_BYTES {
        Err(KvError::KeyTooLong { len: key.len() })
    } else if key.contains('\0') {
        Err(KvError::KeyHasNul)
    } else {
        Ok(())
    }
}

pub(crate) fn value(value: &[u8]) -> Result<()> {
    if value.len() > MAX_VALUE_BYTES {
        Err(KvError::ValueTooLarge { len: value.len() })
    } else {
        Ok(())
    }
}

/// The TTL in whole milliseconds, a finer remainder rounded up.
pub(crate) fn ttl_millis(ttl: Duration) -> Result<i64> {
    if ttl.is_zero() || ttl > MAX_TTL {
        return Err(KvError::InvalidTtl);
    }
    i64::try_from(ttl.as_nanos().div_ceil(1_000_000)).map_err(|_| KvError::InvalidTtl)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_checked() {
        assert!(key("a").is_ok());
        assert!(key(&"k".repeat(MAX_KEY_BYTES)).is_ok());
        assert!(matches!(key(""), Err(KvError::EmptyKey)));
        assert!(matches!(key("a\0b"), Err(KvError::KeyHasNul)));
        // The limit counts bytes, not characters.
        assert!(matches!(
            key(&"é".repeat(MAX_KEY_BYTES / 2 + 1)),
            Err(KvError::KeyTooLong { len: 514 })
        ));
    }

    #[test]
    fn values_are_checked() {
        assert!(value(&[]).is_ok());
        assert!(value(&vec![0; MAX_VALUE_BYTES]).is_ok());
        assert!(matches!(
            value(&vec![0; MAX_VALUE_BYTES + 1]),
            Err(KvError::ValueTooLarge { .. })
        ));
    }

    #[test]
    fn ttls_round_up_to_milliseconds() {
        assert_eq!(ttl_millis(Duration::from_nanos(1)).ok(), Some(1));
        assert_eq!(ttl_millis(Duration::from_micros(1500)).ok(), Some(2));
        assert_eq!(ttl_millis(Duration::from_secs(2)).ok(), Some(2000));
        assert!(ttl_millis(Duration::ZERO).is_err());
        assert!(ttl_millis(MAX_TTL).is_ok());
        assert!(ttl_millis(MAX_TTL + Duration::from_nanos(1)).is_err());
    }
}
