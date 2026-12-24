use std::time::Duration;

use async_trait::async_trait;

use crate::Result;

/// A key-value store in which every entry expires.
///
/// An entry is *live* until its time to live has passed; an expired entry behaves exactly like
/// a missing one in every method. Each method is atomic on its own; a sequence of calls is
/// not. The trait is dyn-compatible (`Arc<dyn KeyValue>`); typed JSON helpers are in
/// [`crate::KeyValueJson`] and the lock in `LockExt`.
///
/// Others may implement it: a method added later comes with a default body. The futures are
/// `Send` on every target, so on `wasm32` a store over JavaScript promises needs a wrapper
/// that makes them so.
///
/// Limits on keys, values and TTLs are listed in the [crate documentation](crate).
#[async_trait]
pub trait KeyValue: Send + Sync {
    /// The value of a live entry.
    ///
    /// # Errors
    /// The key is out of limits, or the backend failed.
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;

    /// Stores a value, replacing any entry, to expire after `ttl`.
    ///
    /// # Errors
    /// The key, value or TTL is out of limits, or the backend failed.
    async fn set_for(&self, key: &str, value: &[u8], ttl: Duration) -> Result<()>;

    /// Stores a value only if there is no live entry, and says whether it did. Of any number
    /// of concurrent calls for one absent key, exactly one gets `true`.
    ///
    /// # Errors
    /// The key, value or TTL is out of limits, or the backend failed.
    async fn set_if_absent(&self, key: &str, value: &[u8], ttl: Duration) -> Result<bool>;

    /// Removes an entry; `true` if a live one was there.
    ///
    /// # Errors
    /// The key is out of limits, or the backend failed.
    async fn delete(&self, key: &str) -> Result<bool>;

    /// Removes a live entry only if its value equals `expected`; `true` if it did. Of any
    /// number of concurrent calls, at most one gets `true`, so it can consume a one-time token.
    ///
    /// # Errors
    /// The key or `expected` is out of limits, or the backend failed.
    async fn delete_if(&self, key: &str, expected: &[u8]) -> Result<bool>;

    /// Gives a live entry a new time to live, counted from now; `false` if there is none.
    ///
    /// # Errors
    /// The key or TTL is out of limits, or the backend failed.
    async fn expire(&self, key: &str, ttl: Duration) -> Result<bool>;

    /// [`KeyValue::expire`] only if the value equals `expected`: how a lock holder renews
    /// without touching a lock that has since passed to someone else.
    ///
    /// # Errors
    /// The key, `expected` or TTL is out of limits, or the backend failed.
    async fn expire_if(&self, key: &str, expected: &[u8], ttl: Duration) -> Result<bool>;

    /// Time left on a live entry, to the millisecond (rounded up).
    ///
    /// # Errors
    /// The key is out of limits, or the backend failed.
    async fn ttl(&self, key: &str) -> Result<Option<Duration>>;

    /// Adds `by` (which may be negative) to the counter at `key` and returns the new total.
    ///
    /// Without a live entry the counter starts at `by` and expires after `ttl`. Later calls
    /// keep that expiry: `ttl` applies to the first write only. The value is stored as decimal
    /// text, so [`KeyValue::get`] reads it as such.
    ///
    /// # Errors
    /// The key or TTL is out of limits; [`crate::KvError::NotAnInteger`] if the live value is
    /// not an optional `-` and 1 to 19 digits; [`crate::KvError::Overflow`] outside `i64`; or
    /// the backend failed. A failed call changes nothing.
    async fn incr(&self, key: &str, by: i64, ttl: Duration) -> Result<i64>;

    /// Deletes up to `limit` expired entries, the oldest first, and returns how many. Live
    /// entries are never touched. Call it periodically with a limit above zero, again while it
    /// returns `limit`.
    ///
    /// # Errors
    /// The backend failed.
    async fn sweep(&self, limit: u32) -> Result<u64>;
}
