//! Work that runs once per interval, on both stores.
#![allow(clippy::expect_used, reason = "a failing test is the point")]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use kit_db::testing::TestDb;
use kit_kv::{
    AfterError, KeyValue, KvError, MIGRATIONS, ManualClock, MemoryKeyValue, Once, PgKeyValue,
    once_per,
};

const KEY: &str = "once:work";
const HOUR: Duration = Duration::from_secs(3600);
const MINUTE: Duration = Duration::from_secs(60);

type Outcome = Once<&'static str, &'static str>;

async fn attempt(
    store: &dyn KeyValue,
    after_error: AfterError,
    result: Result<&'static str, &'static str>,
) -> Outcome {
    once_per(store, KEY, HOUR, after_error, || async { result })
        .await
        .expect("store")
}

#[tokio::test]
async fn work_that_succeeded_waits_for_its_interval() {
    let clock = ManualClock::new();
    let store = MemoryKeyValue::with_clock(clock.clone());
    let again = AfterError::RetryAtOnce;
    assert_eq!(attempt(&store, again, Ok("a")).await, Once::Ran("a"));
    clock.advance(HOUR - Duration::from_millis(1));
    assert_eq!(attempt(&store, again, Ok("b")).await, Once::Skipped);
    clock.advance(Duration::from_millis(1));
    assert_eq!(attempt(&store, again, Ok("c")).await, Once::Ran("c"));
}

#[tokio::test]
async fn work_that_failed_comes_sooner() {
    let clock = ManualClock::new();
    let store = MemoryKeyValue::with_clock(clock.clone());
    let soon = AfterError::RetryAfter(MINUTE);
    assert_eq!(attempt(&store, soon, Err("no")).await, Once::Failed("no"));
    assert_eq!(attempt(&store, soon, Ok("a")).await, Once::Skipped);
    clock.advance(MINUTE);
    let at_once = AfterError::RetryAtOnce;
    assert_eq!(
        attempt(&store, at_once, Err("no")).await,
        Once::Failed("no")
    );
    assert_eq!(attempt(&store, at_once, Ok("a")).await, Once::Ran("a"));
}

#[tokio::test]
async fn a_run_that_outlasts_its_interval_leaves_the_next_one_alone() {
    for after_error in [AfterError::RetryAtOnce, AfterError::RetryAfter(MINUTE)] {
        let clock = ManualClock::new();
        let store = MemoryKeyValue::with_clock(clock.clone());
        let slow = once_per(&store, KEY, HOUR, after_error, || async {
            clock.advance(HOUR);
            assert_eq!(
                attempt(&store, after_error, Ok("next")).await,
                Once::Ran("next")
            );
            Err::<(), _>("late")
        })
        .await
        .expect("store");
        assert_eq!(slow, Once::Failed("late"));
        assert_eq!(store.ttl(KEY).await.expect("ttl"), Some(HOUR));
    }
}

#[tokio::test]
async fn work_that_fails_after_its_interval_still_pauses() {
    let clock = ManualClock::new();
    let store = MemoryKeyValue::with_clock(clock.clone());
    let pause = AfterError::RetryAfter(2 * HOUR);
    let slow = once_per(&store, KEY, HOUR, pause, || async {
        clock.advance(2 * HOUR);
        Err::<(), _>("late")
    })
    .await
    .expect("store");
    assert_eq!(slow, Once::Failed("late"));
    assert_eq!(store.ttl(KEY).await.expect("ttl"), Some(2 * HOUR));
    assert_eq!(attempt(&store, pause, Ok("a")).await, Once::Skipped);
}

/// Stores the entry, but the answer is lost.
struct LostAnswer(MemoryKeyValue);

#[async_trait]
impl KeyValue for LostAnswer {
    async fn get(&self, key: &str) -> kit_kv::Result<Option<Vec<u8>>> {
        self.0.get(key).await
    }
    async fn set_for(&self, key: &str, value: &[u8], ttl: Duration) -> kit_kv::Result<()> {
        self.0.set_for(key, value, ttl).await
    }
    async fn set_if_absent(&self, key: &str, value: &[u8], ttl: Duration) -> kit_kv::Result<bool> {
        self.0.set_if_absent(key, value, ttl).await?;
        Err(KvError::Backend("cut off".into()))
    }
    async fn delete(&self, key: &str) -> kit_kv::Result<bool> {
        self.0.delete(key).await
    }
    async fn delete_if(&self, key: &str, expected: &[u8]) -> kit_kv::Result<bool> {
        self.0.delete_if(key, expected).await
    }
    async fn expire(&self, key: &str, ttl: Duration) -> kit_kv::Result<bool> {
        self.0.expire(key, ttl).await
    }
    async fn expire_if(&self, key: &str, expected: &[u8], ttl: Duration) -> kit_kv::Result<bool> {
        self.0.expire_if(key, expected, ttl).await
    }
    async fn ttl(&self, key: &str) -> kit_kv::Result<Option<Duration>> {
        self.0.ttl(key).await
    }
    async fn incr(&self, key: &str, by: i64, ttl: Duration) -> kit_kv::Result<i64> {
        self.0.incr(key, by, ttl).await
    }
    async fn sweep(&self, limit: u32) -> kit_kv::Result<u64> {
        self.0.sweep(limit).await
    }
}

#[tokio::test]
async fn an_answer_that_is_lost_does_not_use_up_the_interval() {
    let store = LostAnswer(MemoryKeyValue::new());
    let refused = once_per(&store, KEY, HOUR, AfterError::RetryAtOnce, || async {
        Ok::<_, ()>(())
    })
    .await;
    assert!(matches!(refused, Err(KvError::Backend(_))));
    assert_eq!(store.get(KEY).await.expect("get"), None);
}

#[tokio::test]
async fn times_out_of_limits_are_refused_before_the_work() {
    let store = MemoryKeyValue::new();
    let ok = AfterError::RetryAtOnce;
    let zero = AfterError::RetryAfter(Duration::ZERO);
    for (interval, after_error) in [(Duration::ZERO, ok), (HOUR, zero)] {
        let refused = once_per(&store, KEY, interval, after_error, || async {
            unreachable!("the work must not run");
            #[expect(unreachable_code, reason = "gives the closure its type")]
            Ok::<(), ()>(())
        })
        .await;
        assert!(matches!(refused, Err(KvError::InvalidTtl)));
        assert_eq!(store.get(KEY).await.expect("get"), None);
    }
}

/// It can run inside a spawned task, such as the handler of a job.
#[test]
fn its_future_is_send() {
    fn send<T: Send>(_: T) {}
    let store: Arc<dyn KeyValue> = Arc::new(MemoryKeyValue::new());
    send(async move {
        let name = String::from(KEY);
        once_per(&*store, &name, HOUR, AfterError::RetryAtOnce, || async {
            tokio::task::yield_now().await;
            Ok::<_, String>(name.len())
        })
        .await
    });
}

#[tokio::test]
async fn one_of_many_processes_does_the_work() {
    let db = TestDb::new(&[&MIGRATIONS]).await;
    let store = Arc::new(PgKeyValue::new(db.db().clone()));
    let runs = Arc::new(AtomicU32::new(0));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let (store, runs) = (Arc::clone(&store), Arc::clone(&runs));
        tasks.spawn(async move {
            once_per(&*store, KEY, HOUR, AfterError::RetryAtOnce, || async {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(())
            })
            .await
            .expect("store")
        });
    }
    let done = tasks.join_all().await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(done.iter().filter(|o| **o == Once::Skipped).count(), 19);
}
