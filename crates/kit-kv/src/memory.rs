use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;

use crate::{Clock, KeyValue, KvError, Result, limits};

#[derive(Clone)]
struct Entry {
    value: Vec<u8>,
    expires_at: Duration,
}

/// A [`KeyValue`] held in this process's memory, for tests and `wasm32`.
///
/// Clones share the same entries. Nothing is shared with other processes, so its locks only
/// exclude within one process. Memory is bounded only by what callers store and by
/// [`KeyValue::sweep`].
#[derive(Clone)]
pub struct MemoryKeyValue {
    clock: Arc<dyn Clock>,
    entries: Arc<Mutex<HashMap<String, Entry>>>,
}

impl fmt::Debug for MemoryKeyValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Keys and values may be sensitive: print neither.
        f.debug_struct("MemoryKeyValue").finish_non_exhaustive()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl MemoryKeyValue {
    /// An empty store on the system clock. Not available on `wasm32`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(crate::SystemClock::new())
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Default for MemoryKeyValue {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryKeyValue {
    /// An empty store on the given clock.
    #[must_use]
    pub fn with_clock(clock: impl Clock + 'static) -> Self {
        Self {
            clock: Arc::new(clock),
            entries: Arc::default(),
        }
    }

    /// The entries and the current time, read under the lock so that concurrent calls see
    /// time and data in one order.
    fn open(&self) -> (MutexGuard<'_, HashMap<String, Entry>>, Duration) {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.clock.now();
        (entries, now)
    }

    /// Runs `change` on the live entry of `key`, if any.
    fn with_live<T>(&self, key: &str, change: impl FnOnce(&mut Entry, Duration) -> T) -> Option<T> {
        let (mut entries, now) = self.open();
        entries
            .get_mut(key)
            .filter(|e| e.expires_at > now)
            .map(|e| change(e, now))
    }

    fn remove_live(&self, key: &str, matches: impl FnOnce(&[u8]) -> bool) -> bool {
        let (mut entries, now) = self.open();
        let found = entries
            .get(key)
            .is_some_and(|e| e.expires_at > now && matches(&e.value));
        if found {
            entries.remove(key);
        }
        found
    }
}

fn millis(ttl: Duration) -> Result<Duration> {
    let ms = limits::ttl_millis(ttl)?;
    u64::try_from(ms)
        .map(Duration::from_millis)
        .map_err(|_| KvError::InvalidTtl)
}

/// The same rule as the Postgres store: an optional `-` and 1 to 19 digits.
fn integer(value: &[u8]) -> Result<i64> {
    let digits = value.strip_prefix(b"-").unwrap_or(value);
    if !(1..=19).contains(&digits.len()) || !digits.iter().all(u8::is_ascii_digit) {
        return Err(KvError::NotAnInteger);
    }
    std::str::from_utf8(value)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(KvError::Overflow)
}

#[async_trait]
impl KeyValue for MemoryKeyValue {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        limits::key(key)?;
        Ok(self.with_live(key, |e, _| e.value.clone()))
    }

    async fn set_for(&self, key: &str, value: &[u8], ttl: Duration) -> Result<()> {
        limits::key(key)?;
        limits::value(value)?;
        let ttl = millis(ttl)?;
        let (mut entries, now) = self.open();
        let entry = Entry {
            value: value.to_vec(),
            expires_at: now.saturating_add(ttl),
        };
        entries.insert(key.to_owned(), entry);
        Ok(())
    }

    async fn set_if_absent(&self, key: &str, value: &[u8], ttl: Duration) -> Result<bool> {
        limits::key(key)?;
        limits::value(value)?;
        let ttl = millis(ttl)?;
        let (mut entries, now) = self.open();
        if entries.get(key).is_some_and(|e| e.expires_at > now) {
            return Ok(false);
        }
        let entry = Entry {
            value: value.to_vec(),
            expires_at: now.saturating_add(ttl),
        };
        entries.insert(key.to_owned(), entry);
        Ok(true)
    }

    async fn delete(&self, key: &str) -> Result<bool> {
        limits::key(key)?;
        // An expired entry is removed too, but does not count as one.
        let (mut entries, now) = self.open();
        Ok(entries.remove(key).is_some_and(|e| e.expires_at > now))
    }

    async fn delete_if(&self, key: &str, expected: &[u8]) -> Result<bool> {
        limits::key(key)?;
        limits::value(expected)?;
        Ok(self.remove_live(key, |v| v == expected))
    }

    async fn expire(&self, key: &str, ttl: Duration) -> Result<bool> {
        limits::key(key)?;
        let ttl = millis(ttl)?;
        let done = self.with_live(key, |e, now| e.expires_at = now.saturating_add(ttl));
        Ok(done.is_some())
    }

    async fn expire_if(&self, key: &str, expected: &[u8], ttl: Duration) -> Result<bool> {
        limits::key(key)?;
        limits::value(expected)?;
        let ttl = millis(ttl)?;
        let done = self.with_live(key, |e, now| {
            let matches = e.value == expected;
            if matches {
                e.expires_at = now.saturating_add(ttl);
            }
            matches
        });
        Ok(done.unwrap_or(false))
    }

    async fn ttl(&self, key: &str) -> Result<Option<Duration>> {
        limits::key(key)?;
        Ok(self.with_live(key, |e, now| {
            let left = e.expires_at.saturating_sub(now);
            let ms = left.as_nanos().div_ceil(1_000_000);
            Duration::from_millis(u64::try_from(ms).unwrap_or(u64::MAX))
        }))
    }

    async fn incr(&self, key: &str, by: i64, ttl: Duration) -> Result<i64> {
        limits::key(key)?;
        let ttl = millis(ttl)?;
        let (mut entries, now) = self.open();
        if let Some(e) = entries.get_mut(key).filter(|e| e.expires_at > now) {
            let total = integer(&e.value)?
                .checked_add(by)
                .ok_or(KvError::Overflow)?;
            e.value = total.to_string().into_bytes();
            return Ok(total);
        }
        let entry = Entry {
            value: by.to_string().into_bytes(),
            expires_at: now.saturating_add(ttl),
        };
        entries.insert(key.to_owned(), entry);
        Ok(by)
    }

    async fn sweep(&self, limit: u32) -> Result<u64> {
        let (mut entries, now) = self.open();
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let mut expired: Vec<(Duration, String)> = entries
            .iter()
            .filter(|(_, e)| e.expires_at <= now)
            .map(|(k, e)| (e.expires_at, k.clone()))
            .collect();
        expired.sort_unstable();
        expired.truncate(limit);
        for (_, key) in &expired {
            entries.remove(key);
        }
        Ok(expired.len() as u64)
    }
}
