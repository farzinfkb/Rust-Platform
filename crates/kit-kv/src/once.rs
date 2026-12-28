use std::time::Duration;

use uuid::Uuid;

use crate::{KeyValue, Result, limits};

/// What [`once_per`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Once<T, E> {
    /// The work ran and succeeded.
    Ran(T),
    /// It ran less than an interval ago, here or in another process, or runs right now.
    Skipped,
    /// The work ran and failed.
    Failed(E),
}

/// When [`once_per`] may run work again that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterError {
    /// At the next call.
    RetryAtOnce,
    /// This long after the failure, whatever is left of the interval.
    RetryAfter(Duration),
}

/// Runs `work` unless it has started less than `interval` ago in any process that uses the store: for housekeeping
/// that every instance asks for on a short tick. Not available on `wasm32`.
///
/// The entry at `key` marks the interval, which begins when the work starts. Use a prefix that nothing else writes, such
/// as `once:`.
///
/// This saves work, it does not guarantee anything: work that takes longer than `interval` can run twice at the same
/// time, and a store that lost its data runs it again early. Choose work that may be repeated. If the work panics or its
/// future is dropped, the next run is after `interval`.
///
/// # Errors
/// The key, `interval` or the time of `after_error` is out of limits, or the backend failed; the work has not run then.
/// If the backend failed only after it had stored the entry, the next run can be as late as after `interval`.
/// A backend that fails after the work is only logged: the next run is then after `interval`, or at the next call if
/// the work took longer than that.
///
/// # Example
/// ```
/// use std::time::Duration;
/// use kit_kv::{AfterError, MemoryKeyValue, Once, once_per};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), kit_kv::KvError> {
/// let store = MemoryKeyValue::new();
/// let six_hours = Duration::from_secs(6 * 3600);
/// let retry = AfterError::RetryAfter(Duration::from_secs(600));
/// let clean_up = || async { Ok::<_, std::io::Error>(42) };
///
/// let first = once_per(&store, "once:clean-up", six_hours, retry, clean_up).await?;
/// assert!(matches!(first, Once::Ran(42)));
/// let second = once_per(&store, "once:clean-up", six_hours, retry, clean_up).await?;
/// assert!(matches!(second, Once::Skipped));
/// # Ok(())
/// # }
/// ```
pub async fn once_per<K, F, Fut, T, E>(
    store: &K,
    key: &str,
    interval: Duration,
    after_error: AfterError,
    work: F,
) -> Result<Once<T, E>>
where
    K: KeyValue + ?Sized,
    F: FnOnce() -> Fut,
    Fut: Future<Output = std::result::Result<T, E>>,
{
    if let AfterError::RetryAfter(pause) = after_error {
        limits::ttl_millis(pause)?;
    }
    // Tells this run from a later one, which may have begun before this one ends.
    let token = Uuid::new_v4().into_bytes();
    match store.set_if_absent(key, &token, interval).await {
        Ok(true) => {}
        Ok(false) => return Ok(Once::Skipped),
        Err(e) => {
            // The answer may be lost and the entry stored. Best effort: it would hold up everybody for nothing.
            let _ = store.delete_if(key, &token).await;
            return Err(e);
        }
    }
    let error = match work().await {
        Ok(done) => return Ok(Once::Ran(done)),
        Err(error) => error,
    };
    let freed = match after_error {
        AfterError::RetryAtOnce => store.delete_if(key, &token).await,
        AfterError::RetryAfter(pause) => match store.expire_if(key, &token, pause).await {
            // The interval ended before the work did, and perhaps the next run has begun: then this does nothing.
            Ok(false) => store.set_if_absent(key, &token, pause).await,
            kept => kept,
        },
    };
    if let Err(e) = freed {
        tracing::warn!(key, error = %e, "the work failed and the pause before its next run could not be set");
    }
    Ok(Once::Failed(error))
}
