//! A small key-value store where every entry has a time to live, plus a distributed lock.
//!
//! It is meant for caches, short-lived flags, one-time tokens, counters and locks. Two stores
//! implement the same [`KeyValue`] trait with the same behaviour:
//!
//! - `PgKeyValue` (not on `wasm32`): a Postgres `UNLOGGED` table, shared by every process that
//!   uses the database. Expiry follows the **database clock**, never the caller's.
//! - [`MemoryKeyValue`]: one process, for tests and `wasm32`, with an injectable [`Clock`].
//!
//! Rate limiting is not here: use `kit_db::ratelimit`.
//!
//! # The data is disposable
//!
//! The Postgres table is `UNLOGGED`. Its contents are **lost after a crash or an unclean
//! shutdown**, and are **not replicated**: a standby cannot read the table, and a promoted
//! standby starts empty. Never store anything here that cannot be rebuilt or done without,
//! and decide what an empty store means for each use (a lost "already used" flag, for
//! example, lets the action run again).
//!
//! # Backups
//!
//! There is nothing worth restoring, so leave the rows out of dumps:
//!
//! ```text
//! pg_dump --no-unlogged-table-data ...
//! ```
//!
//! # Set-up
//!
//! Register `MIGRATIONS` (schema `kit_kv`) with the other modules of the application, then
//! call [`KeyValue::sweep`] from a periodic job. Expired entries read as absent at once, but
//! their rows stay until swept or overwritten.
//!
//! ```no_run
//! # #[cfg(not(target_arch = "wasm32"))]
//! # async fn set_up(db: kit_db::Db) -> Result<(), Box<dyn std::error::Error>> {
//! kit_db::migrate(&db, &[&kit_kv::MIGRATIONS]).await?;
//! let store = std::sync::Arc::new(kit_kv::PgKeyValue::new(db));
//! # Ok(())
//! # }
//! ```
//!
//! # Keys, values and time to live
//!
//! A key is 1 to [`MAX_KEY_BYTES`] bytes of UTF-8 without NUL; a value is at most
//! [`MAX_VALUE_BYTES`] bytes; a TTL is above zero and at most [`MAX_TTL`], counted in whole
//! milliseconds (a finer remainder rounds up). All callers share one key space, so prefix
//! keys by purpose (`cache:user:42`). Keys are stored as written: put a hash of a secret
//! token in a key, not the token.
//!
//! # Example
//!
//! ```
//! use std::time::Duration;
//! use kit_kv::{KeyValue, ManualClock, MemoryKeyValue};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), kit_kv::KvError> {
//! let clock = ManualClock::new();
//! let store = MemoryKeyValue::with_clock(clock.clone());
//!
//! store.set_for("greeting", b"hello", Duration::from_secs(60)).await?;
//! assert_eq!(store.get("greeting").await?.as_deref(), Some(&b"hello"[..]));
//!
//! clock.advance(Duration::from_secs(60));
//! assert_eq!(store.get("greeting").await?, None);
//! # Ok(())
//! # }
//! ```
//!
//! # Locks
//!
//! `LockExt::lock` (not on `wasm32`) takes a named lock and keeps it alive in a background
//! task for as long as the guard lives. See `Lock` for what it does and does not guarantee:
//! in short, it is **advisory** and carries **no fencing token**.
//!
//! `once_per` (not on `wasm32`) runs housekeeping once per interval, however many processes ask for it.

mod clock;
mod error;
mod json;
mod limits;
#[cfg(not(target_arch = "wasm32"))]
mod lock;
mod memory;
#[cfg(not(target_arch = "wasm32"))]
mod once;
#[cfg(not(target_arch = "wasm32"))]
mod pg;
mod store;

#[cfg(not(target_arch = "wasm32"))]
pub use clock::SystemClock;
pub use clock::{Clock, ManualClock};
pub use error::{KvError, Result};
pub use json::KeyValueJson;
pub use limits::{MAX_KEY_BYTES, MAX_TTL, MAX_VALUE_BYTES};
#[cfg(not(target_arch = "wasm32"))]
pub use lock::{Lock, LockExt, MIN_LOCK_TTL};
pub use memory::MemoryKeyValue;
#[cfg(not(target_arch = "wasm32"))]
pub use once::{AfterError, Once, once_per};
#[cfg(not(target_arch = "wasm32"))]
pub use pg::{MIGRATIONS, PgKeyValue};
pub use store::KeyValue;
