use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use uuid::Uuid;

use crate::{KeyValue, KvError, Result};

/// Shortest TTL a lock accepts: below it, renewal cannot keep up reliably.
pub const MIN_LOCK_TTL: Duration = Duration::from_millis(100);

/// Until when the lock is known to be ours; `None` once it is lost.
type Deadline = Arc<Mutex<Option<Instant>>>;

/// Takes locks on any [`KeyValue`] held in an [`Arc`]. Not available on `wasm32`.
#[async_trait]
pub trait LockExt: KeyValue + 'static {
    /// Tries once to take the lock `key`; `None` if someone else holds it.
    ///
    /// The lock is an entry holding a random token, expiring after `ttl`. While the returned
    /// [`Lock`] lives, a task renews it every `ttl / 3`, and tries again soon after a renewal
    /// that failed or took longer than `ttl / 6`: choose a TTL that leaves the store that time
    /// also when it is busy. A caller that wants to wait retries on its own schedule. Use a key
    /// prefix that nothing else writes, such as `lock:`.
    ///
    /// If this future is dropped part-way, the entry may have been written: it then expires by
    /// itself after `ttl`.
    ///
    /// # Errors
    /// [`KvError::InvalidTtl`] below [`MIN_LOCK_TTL`] or above [`crate::MAX_TTL`]; the key is
    /// out of limits; [`KvError::TooSlow`] if the store took so long that the lock could not be
    /// known to be held; or the backend failed.
    ///
    /// # Panics
    /// Outside a Tokio runtime with time enabled. Nothing is written then.
    ///
    /// # Example
    /// ```
    /// use std::{sync::Arc, time::Duration};
    /// use kit_kv::{LockExt, MemoryKeyValue};
    ///
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), kit_kv::KvError> {
    /// let store = Arc::new(MemoryKeyValue::new());
    /// let ttl = Duration::from_secs(30);
    ///
    /// let guard = store.lock("lock:report", ttl).await?.expect("free");
    /// assert!(store.lock("lock:report", ttl).await?.is_none());
    ///
    /// // ... the work, checking `guard.is_lost()` before anything irreversible ...
    /// assert!(guard.release().await?);
    /// # Ok(())
    /// # }
    /// ```
    async fn lock(self: &Arc<Self>, key: &str, ttl: Duration) -> Result<Option<Lock<Self>>> {
        if ttl < MIN_LOCK_TTL {
            return Err(KvError::InvalidTtl);
        }
        // Without a runtime that could renew the lock, this panics before the entry is written.
        drop(sleep(Duration::ZERO));
        let token = Uuid::new_v4().into_bytes();
        // Counted from before the write, so that it never outlives the stored expiry.
        let mut started = Instant::now();
        if !self.set_if_absent(key, &token, ttl).await? {
            return Ok(None);
        }
        // The wait for a connection counts too: do not hand out a lock that is almost over, nor one
        // of a store that is too slow for its renewals.
        if started.elapsed() > call_limit(ttl) {
            started = Instant::now();
            let renewed = self.expire_if(key, &token, ttl).await;
            if !matches!(renewed, Ok(true)) || started.elapsed() > call_limit(ttl) {
                // Best effort: the entry also expires by itself.
                let _ = self.delete_if(key, &token).await;
                return renewed.and(Err(KvError::TooSlow));
            }
        }
        let deadline: Deadline = Arc::new(Mutex::new(Some(started + ttl)));
        let renewal = tokio::spawn(renew(
            Arc::clone(self),
            key.to_owned(),
            token,
            ttl,
            started,
            Arc::clone(&deadline),
        ));
        Ok(Some(Lock {
            store: Arc::clone(self),
            key: key.to_owned(),
            token,
            deadline,
            renewal,
        }))
    }
}

impl<K: KeyValue + ?Sized + 'static> LockExt for K {}

/// A held lock. Call [`Lock::release`] when the work is done.
///
/// # Dropping
/// `Drop` cannot await, so it only **stops the renewal**; it does not delete the entry. The
/// lock stays taken until its TTL runs out, at most `ttl` after the last renewal. This also
/// covers a panic, a cancelled future and a process that dies: no lock outlives its holder by
/// more than its TTL.
///
/// # What it guarantees, and what it does not
/// - It is **advisory**: it excludes only code that takes the same key in the same store.
///   Anyone can still delete or overwrite the entry.
/// - A holder can lose it without noticing in time: a stalled process or a partition longer
///   than the TTL, a database crash or failover (the table is emptied), or a manual delete.
///   Another process may then run at the same time.
/// - The entry expires by the clock of the store, the guard by the clock of this process. If the
///   database's clock jumps forward, or this machine sleeps, [`Lock::is_lost`] notices only at
///   the next renewal.
/// - On Postgres, renewal takes connections from the pool of the store. If the work under the
///   locks can use up that pool, the renewals wait with everyone else and the locks are lost:
///   give the locks a store with a pool of its own, of at least two connections, since one can
///   hang.
/// - There is **no fencing token**. Where an overlap would be harmful, protect the write
///   itself (a unique constraint, a version check, a row lock) and treat this lock as an
///   optimisation that avoids duplicate work.
#[must_use = "dropping the guard stops renewal, so the lock expires"]
pub struct Lock<K: KeyValue + ?Sized> {
    store: Arc<K>,
    key: String,
    token: [u8; 16],
    deadline: Deadline,
    renewal: JoinHandle<()>,
}

impl<K: KeyValue + ?Sized> Lock<K> {
    /// Best-effort sign that the lock is no longer ours: a renewal found it gone or taken, or
    /// none succeeded for a whole TTL. Once `true` it stays `true`. `false` is no proof of
    /// ownership (see the type's limits).
    #[must_use]
    pub fn is_lost(&self) -> bool {
        let deadline = *self.deadline.lock().unwrap_or_else(PoisonError::into_inner);
        deadline.is_none_or(|d| Instant::now() >= d)
    }

    /// Stops renewing and deletes the entry, only if it still holds this lock's token.
    /// `false` means the lock had already expired or passed to someone else, so the work may
    /// have overlapped with another holder.
    ///
    /// # Errors
    /// The backend failed; the entry then expires by itself after its TTL.
    pub async fn release(self) -> Result<bool> {
        self.renewal.abort();
        self.store.delete_if(&self.key, &self.token).await
    }
}

impl<K: KeyValue + ?Sized> Drop for Lock<K> {
    fn drop(&mut self) {
        self.renewal.abort();
    }
}

impl<K: KeyValue + ?Sized> fmt::Debug for Lock<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The token is the right to release the lock: never print it.
        f.debug_struct("Lock")
            .field("lost", &self.is_lost())
            .finish_non_exhaustive()
    }
}

/// How long one call to the store may take. After a renewal that hangs, two more fit into the TTL.
fn call_limit(ttl: Duration) -> Duration {
    ttl / 6
}

/// Renews until the lock is lost; the guard aborts it on release or drop.
async fn renew<K: KeyValue + ?Sized>(
    store: Arc<K>,
    key: String,
    token: [u8; 16],
    ttl: Duration,
    taken: Instant,
    deadline: Deadline,
) {
    let open = || deadline.lock().unwrap_or_else(PoisonError::into_inner);
    let mut next = taken + ttl / 3;
    loop {
        sleep_until(next).await;
        let started = Instant::now();
        if open().is_none_or(|d| started >= d) {
            break;
        }
        match timeout(call_limit(ttl), store.expire_if(&key, &token, ttl)).await {
            Ok(Ok(true)) => {
                // Checked and moved under one guard: a lock once seen as lost stays lost.
                let mut until = open();
                if until.is_none_or(|d| Instant::now() >= d) {
                    break;
                }
                *until = Some(started + ttl);
                next = started + ttl / 3;
                continue;
            }
            Ok(Ok(false)) => break,
            Ok(Err(error)) => {
                let error = kit_db::describe(&error);
                tracing::warn!(error, "lock renewal failed, will retry");
            }
            Err(_) => tracing::warn!("lock renewal timed out, will retry"),
        }
        next = Instant::now() + ttl / 12;
    }
    *open() = None;
    tracing::warn!("lock lost before it was released");
}
