//! The lock, on the memory store (paused Tokio time) and on Postgres (real time).
#![allow(clippy::expect_used, reason = "a failing test is the point")]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kit_db::testing::TestDb;
use kit_kv::{
    Clock, KeyValue, KvError, LockExt, MIGRATIONS, MIN_LOCK_TTL, MemoryKeyValue, PgKeyValue, Result,
};
use tokio::time::{Instant, sleep};

const TTL: Duration = Duration::from_millis(900);
const KEY: &str = "lock:job";

/// Follows Tokio's clock, so a paused runtime drives renewal and expiry together.
struct TokioClock(Instant);

impl Clock for TokioClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

fn memory() -> Arc<dyn KeyValue> {
    Arc::new(MemoryKeyValue::with_clock(TokioClock(Instant::now())))
}

/// What happens to a call before it reaches the store.
enum Fault {
    Slow(Duration),
    Fail,
}

/// A memory store whose next calls that take or renew a lock meet the given faults, in order.
struct Faulty {
    inner: Arc<dyn KeyValue>,
    faults: Mutex<VecDeque<Fault>>,
}

impl Faulty {
    fn new(faults: impl IntoIterator<Item = Fault>) -> Arc<Self> {
        Arc::new(Self {
            inner: memory(),
            faults: Mutex::new(faults.into_iter().collect()),
        })
    }

    async fn meet_fault(&self) -> Result<()> {
        let fault = self.faults.lock().expect("faults").pop_front();
        match fault {
            Some(Fault::Slow(time)) => sleep(time).await,
            Some(Fault::Fail) => return Err(KvError::Backend("down".into())),
            None => {}
        }
        Ok(())
    }
}

#[async_trait]
impl KeyValue for Faulty {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.inner.get(key).await
    }
    async fn set_for(&self, key: &str, value: &[u8], ttl: Duration) -> Result<()> {
        self.inner.set_for(key, value, ttl).await
    }
    async fn set_if_absent(&self, key: &str, value: &[u8], ttl: Duration) -> Result<bool> {
        self.meet_fault().await?;
        self.inner.set_if_absent(key, value, ttl).await
    }
    async fn delete(&self, key: &str) -> Result<bool> {
        self.inner.delete(key).await
    }
    async fn delete_if(&self, key: &str, expected: &[u8]) -> Result<bool> {
        self.inner.delete_if(key, expected).await
    }
    async fn expire(&self, key: &str, ttl: Duration) -> Result<bool> {
        self.inner.expire(key, ttl).await
    }
    async fn expire_if(&self, key: &str, expected: &[u8], ttl: Duration) -> Result<bool> {
        self.meet_fault().await?;
        self.inner.expire_if(key, expected, ttl).await
    }
    async fn ttl(&self, key: &str) -> Result<Option<Duration>> {
        self.inner.ttl(key).await
    }
    async fn incr(&self, key: &str, by: i64, ttl: Duration) -> Result<i64> {
        self.inner.incr(key, by, ttl).await
    }
    async fn sweep(&self, limit: u32) -> Result<u64> {
        self.inner.sweep(limit).await
    }
}

async fn exclusive<K: KeyValue + ?Sized + 'static>(s: Arc<K>) {
    let held = s.lock(KEY, TTL).await.expect("lock").expect("free");
    assert!(s.lock(KEY, TTL).await.expect("lock").is_none());
    assert!(s.lock("lock:other", TTL).await.expect("lock").is_some());
    assert!(held.release().await.expect("release"));
    assert!(s.lock(KEY, TTL).await.expect("lock").is_some());
}

async fn renewal_then_drop<K: KeyValue + ?Sized + 'static>(s: Arc<K>) {
    let held = s.lock(KEY, TTL).await.expect("lock").expect("free");
    sleep(TTL * 5 / 2).await;
    assert!(!held.is_lost());
    assert!(s.lock(KEY, TTL).await.expect("lock").is_none());
    drop(held);
    sleep(TTL + Duration::from_millis(300)).await;
    assert_eq!(s.get(KEY).await.expect("get"), None, "renewed after drop");
    assert!(s.lock(KEY, TTL).await.expect("lock").is_some());
}

async fn taken_over<K: KeyValue + ?Sized + 'static>(s: Arc<K>) {
    let first = s.lock(KEY, TTL).await.expect("lock").expect("free");
    // The entry disappears under the first holder and a second one takes the lock.
    assert!(s.delete(KEY).await.expect("delete"));
    let second = s.lock(KEY, TTL).await.expect("lock").expect("free");
    let token = s.get(KEY).await.expect("get").expect("held");
    let noticed = async {
        while !first.is_lost() {
            sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(TTL * 5, noticed)
        .await
        .expect("notices the takeover");
    assert!(!first.release().await.expect("release"));
    assert_eq!(s.get(KEY).await.expect("get"), Some(token));
    assert!(!second.is_lost());
    assert!(second.release().await.expect("release"));
}

async fn release_before_noticing<K: KeyValue + ?Sized + 'static>(s: Arc<K>) {
    let first = s.lock(KEY, TTL).await.expect("lock").expect("free");
    s.set_for(KEY, b"someone-else", Duration::from_secs(30))
        .await
        .expect("set");
    assert!(!first.release().await.expect("release"));
    assert_eq!(
        s.get(KEY).await.expect("get"),
        Some(b"someone-else".to_vec())
    );
}

#[tokio::test(start_paused = true)]
async fn memory_lock_is_exclusive() {
    exclusive(memory()).await;
}

#[tokio::test(start_paused = true)]
async fn memory_lock_renews_until_dropped() {
    renewal_then_drop(memory()).await;
}

#[tokio::test(start_paused = true)]
async fn memory_lock_notices_a_takeover() {
    taken_over(memory()).await;
}

#[tokio::test(start_paused = true)]
async fn memory_release_spares_another_holder() {
    release_before_noticing(memory()).await;
}

#[tokio::test]
async fn postgres_locks() {
    let t = TestDb::new(&[&MIGRATIONS]).await;
    let s = Arc::new(PgKeyValue::new(t.db().clone()));
    exclusive(Arc::clone(&s)).await;
    s.delete(KEY).await.expect("reset");
    renewal_then_drop(Arc::clone(&s)).await;
    s.delete(KEY).await.expect("reset");
    taken_over(Arc::clone(&s)).await;
    release_before_noticing(s).await;
    t.cleanup().await;
}

#[tokio::test]
async fn a_failing_backend_loses_the_lock_after_a_ttl() {
    let t = TestDb::new(&[&MIGRATIONS]).await;
    // Break the backend under a held lock.
    let s = Arc::new(PgKeyValue::new(t.db().clone()));
    let held = s.lock(KEY, TTL).await.expect("lock").expect("free");
    t.db().close().await;
    sleep(TTL + Duration::from_millis(100)).await;
    assert!(held.is_lost());
    assert!(matches!(held.release().await, Err(KvError::Backend(_))));
    t.cleanup().await;
}

#[tokio::test]
async fn lock_refuses_bad_input_and_hides_its_token() {
    let s = memory();
    for ttl in [
        Duration::ZERO,
        MIN_LOCK_TTL.saturating_sub(Duration::from_millis(1)),
    ] {
        assert!(matches!(s.lock(KEY, ttl).await, Err(KvError::InvalidTtl)));
    }
    assert!(matches!(s.lock("", TTL).await, Err(KvError::EmptyKey)));
    let held = s.lock(KEY, TTL).await.expect("lock").expect("free");
    assert_eq!(format!("{held:?}"), "Lock { lost: false, .. }");
}

#[tokio::test(start_paused = true)]
async fn a_lock_outlives_a_renewal_that_hangs_and_one_that_fails() {
    let hang = Fault::Slow(TTL * 100);
    let s = Faulty::new([Fault::Slow(Duration::ZERO), hang, Fault::Fail]);
    let held = s.lock(KEY, TTL).await.expect("lock").expect("free");
    for _ in 0..30 {
        sleep(TTL / 10).await;
        assert!(!held.is_lost());
    }
    assert!(held.release().await.expect("release"));
}

#[tokio::test(start_paused = true)]
async fn a_slow_start_never_hands_out_a_dying_lock() {
    // The wait before the write used up most of the time: renewed before it is handed out.
    let s = Faulty::new([Fault::Slow(TTL * 9 / 10)]);
    let held = s.lock(KEY, TTL).await.expect("lock").expect("free");
    sleep(TTL * 3).await;
    assert!(!held.is_lost());
    assert!(held.release().await.expect("release"));

    let s = Faulty::new([Fault::Slow(TTL * 2), Fault::Slow(TTL / 2)]);
    assert!(matches!(s.lock(KEY, TTL).await, Err(KvError::TooSlow)));
    assert_eq!(s.get(KEY).await.expect("get"), None, "left behind");

    let s = Faulty::new([Fault::Slow(TTL / 2), Fault::Fail]);
    assert!(matches!(s.lock(KEY, TTL).await, Err(KvError::Backend(_))));
    assert_eq!(s.get(KEY).await.expect("get"), None, "left behind");
}

#[test]
fn a_runtime_without_time_leaves_no_entry() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let s = Arc::new(MemoryKeyValue::new());
    let taker = Arc::clone(&s);
    let taken = runtime
        .block_on(runtime.spawn(async move { taker.lock(KEY, TTL).await.map(|l| l.is_some()) }));
    assert!(taken.expect_err("panicked").is_panic());
    assert_eq!(runtime.block_on(s.get(KEY)).expect("get"), None);
}

#[tokio::test]
async fn debug_output_of_a_backend_error_quotes_no_row() {
    let t = TestDb::new(&[&MIGRATIONS]).await;
    let refused =
        kit_db::sqlx::query("INSERT INTO kit_kv.entries VALUES ('private-text', '', NULL)")
            .execute(t.db().pool())
            .await
            .expect_err("no expiry");
    assert!(format!("{refused:?}").contains("private-text"));
    let error = KvError::Backend(Box::new(refused));
    assert!(!format!("{error} {error:?}").contains("private-text"));
    t.cleanup().await;
}

/// A renewal that waited for a newer one counts from the moment it is written.
#[tokio::test]
async fn a_renewal_held_up_by_another_write_does_not_shorten_the_entry() {
    let t = TestDb::new(&[&MIGRATIONS]).await;
    let pool = t.db().pool();
    let s = PgKeyValue::new(t.db().clone());
    let long = Duration::from_secs(20);
    s.set_for(KEY, b"token", long).await.expect("set");
    let mut newer = pool.begin().await.expect("begin");
    kit_db::sqlx::query("UPDATE kit_kv.entries SET expires_at = now() + interval '20 seconds'")
        .execute(&mut *newer)
        .await
        .expect("newer renewal");
    let release = async {
        let waiting = "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                        WHERE datname = current_database() AND wait_event_type = 'Lock')";
        while !kit_db::sqlx::query_scalar::<_, bool>(waiting)
            .fetch_one(pool)
            .await
            .expect("activity")
        {
            sleep(Duration::from_millis(10)).await;
        }
        sleep(Duration::from_secs(2)).await;
        newer.commit().await.expect("commit");
    };
    let (renewed, ()) = tokio::join!(s.expire_if(KEY, b"token", long), release);
    assert!(renewed.expect("renewed"));
    let left = s.ttl(KEY).await.expect("ttl").expect("live");
    assert!(left > Duration::from_secs(18), "{left:?}");
    t.cleanup().await;
}
