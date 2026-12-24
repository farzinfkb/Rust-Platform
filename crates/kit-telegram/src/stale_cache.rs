//! A value read from the database and kept for a short TTL, refreshed by one caller at a time.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

struct State<T> {
    value: Option<(Instant, Arc<T>)>,
    /// The value is known to be out of date: it is served only if it cannot be loaded again.
    outdated: bool,
    /// Counts [`StaleCache::invalidate`]: a load that began before one is not kept.
    generation: u64,
    failures: u64,
}

/// While one caller reloads a value that went stale, the others are served the previous copy.
/// Only callers without a copy to use (the first use, or after [`StaleCache::invalidate`])
/// wait, and they share the one load.
pub struct StaleCache<T> {
    ttl: Duration,
    state: Mutex<State<T>>,
    refresh: tokio::sync::Mutex<()>,
}

impl<T: Default> StaleCache<T> {
    /// An empty cache whose values are fresh for `ttl`.
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            state: Mutex::new(State {
                value: None,
                outdated: false,
                generation: 0,
                failures: 0,
            }),
            refresh: tokio::sync::Mutex::new(()),
        }
    }

    fn state(&self) -> MutexGuard<'_, State<T>> {
        // Every value behind the lock is whole after any step.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Marks the copy as out of date: the next caller reads the value again and waits for it. The copy is
    /// served only if that fails.
    pub fn invalidate(&self) {
        let mut s = self.state();
        s.outdated = true;
        s.generation += 1;
    }

    fn fresh(&self, s: &State<T>) -> Option<Arc<T>> {
        let (at, v) = s.value.as_ref()?;
        (!s.outdated && at.elapsed() < self.ttl).then(|| v.clone())
    }

    /// The cached value, else what `load` returns. When `load` fails the previous copy is
    /// served, else the default; `failed` gets the error.
    pub async fn get<E>(
        &self,
        load: impl Future<Output = Result<T, E>>,
        failed: impl FnOnce(E),
    ) -> Arc<T> {
        let (stale, failures) = {
            let s = self.state();
            if let Some(v) = self.fresh(&s) {
                return v;
            }
            let stale = s.value.as_ref().filter(|_| !s.outdated);
            (stale.map(|(_, v)| v.clone()), s.failures)
        };
        let _turn = match stale {
            Some(stale) => match self.refresh.try_lock() {
                Ok(turn) => turn,
                Err(_) => return stale,
            },
            None => self.refresh.lock().await,
        };
        let generation = {
            let s = self.state();
            if let Some(v) = self.fresh(&s) {
                return v;
            }
            // A load failed while this caller waited: do not queue up behind a dead database.
            if s.failures != failures {
                return s.value.as_ref().map(|(_, v)| v.clone()).unwrap_or_default();
            }
            s.generation
        };
        match load.await {
            Ok(v) => {
                let v = Arc::new(v);
                let mut s = self.state();
                if s.generation == generation {
                    s.value = Some((Instant::now(), v.clone()));
                    s.outdated = false;
                }
                v
            }
            Err(e) => {
                failed(e);
                let mut s = self.state();
                s.failures += 1;
                s.value.as_ref().map(|(_, v)| v.clone()).unwrap_or_default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    async fn load(loads: &AtomicUsize, gate: &Semaphore, v: u32) -> Result<u32, ()> {
        loads.fetch_add(1, Ordering::SeqCst);
        gate.acquire().await.map_err(|_| ())?.forget();
        if v == 0 { Err(()) } else { Ok(v) }
    }

    fn spawn(
        cache: &Arc<StaleCache<u32>>,
        loads: &Arc<AtomicUsize>,
        gate: &Arc<Semaphore>,
        v: u32,
    ) -> tokio::task::JoinHandle<u32> {
        let (c, l, g) = (cache.clone(), loads.clone(), gate.clone());
        tokio::spawn(async move { *c.get(load(&l, &g, v), |()| {}).await })
    }

    const PATIENCE: Duration = Duration::from_secs(5);

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    fn parts(ttl: Duration) -> (Arc<StaleCache<u32>>, Arc<AtomicUsize>, Arc<Semaphore>) {
        (
            Arc::new(StaleCache::new(ttl)),
            Arc::default(),
            Arc::new(Semaphore::new(0)),
        )
    }

    #[tokio::test]
    async fn one_refresh_runs_while_the_others_get_the_old_copy() {
        let (cache, loads, gate) = parts(Duration::from_millis(20));
        gate.add_permits(1);
        assert_eq!(spawn(&cache, &loads, &gate, 1).await.ok(), Some(1));
        tokio::time::sleep(Duration::from_millis(30)).await;
        let first = spawn(&cache, &loads, &gate, 2);
        settle().await;
        for _ in 0..5 {
            let other = tokio::time::timeout(PATIENCE, spawn(&cache, &loads, &gate, 3));
            assert_eq!(other.await.ok().and_then(Result::ok), Some(1));
        }
        assert_eq!(loads.load(Ordering::SeqCst), 2);
        gate.add_permits(1);
        assert_eq!(first.await.ok(), Some(2));
    }

    #[tokio::test]
    async fn callers_of_an_empty_cache_share_one_load_even_when_it_fails() {
        for (value, got) in [(7, 7), (0, 0)] {
            let (cache, loads, gate) = parts(Duration::from_secs(60));
            let all: Vec<_> = (0..5)
                .map(|_| spawn(&cache, &loads, &gate, value))
                .collect();
            settle().await;
            gate.add_permits(5);
            for h in all {
                assert_eq!(h.await.ok(), Some(got));
            }
            assert_eq!(loads.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn a_load_that_began_before_an_invalidation_is_not_kept() {
        let (cache, loads, gate) = parts(Duration::from_secs(60));
        let old = spawn(&cache, &loads, &gate, 1);
        settle().await;
        cache.invalidate();
        let new = spawn(&cache, &loads, &gate, 2);
        settle().await;
        gate.add_permits(2);
        assert_eq!(old.await.ok(), Some(1));
        assert_eq!(new.await.ok(), Some(2));
        assert_eq!(spawn(&cache, &loads, &gate, 3).await.ok(), Some(2));
    }

    #[tokio::test]
    async fn after_an_invalidation_the_old_copy_is_only_the_last_resort() {
        let (cache, loads, gate) = parts(Duration::from_secs(60));
        gate.add_permits(3);
        assert_eq!(spawn(&cache, &loads, &gate, 1).await.ok(), Some(1));
        cache.invalidate();
        assert_eq!(spawn(&cache, &loads, &gate, 0).await.ok(), Some(1));
        // The failure did not make it good again.
        assert_eq!(spawn(&cache, &loads, &gate, 2).await.ok(), Some(2));
    }
}
