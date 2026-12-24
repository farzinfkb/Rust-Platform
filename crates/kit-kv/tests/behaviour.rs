//! One behaviour suite, run against the memory store and the Postgres store.
#![allow(clippy::expect_used, reason = "a failing test is the point")]

use std::sync::Arc;
use std::time::Duration;

use kit_db::testing::TestDb;
use kit_kv::{
    KeyValue, KeyValueJson, KvError, MAX_KEY_BYTES, MAX_TTL, MAX_VALUE_BYTES, MIGRATIONS,
    ManualClock, MemoryKeyValue, PgKeyValue,
};

const LONG: Duration = Duration::from_secs(60);
const SHORT: Duration = Duration::from_secs(2);
/// More than half of `SHORT`, less than all of it.
const PART: Duration = Duration::from_millis(1100);
/// Surely past `SHORT`.
const PAST: Duration = Duration::from_millis(2100);

/// How time passes: by hand for the memory store, for real for Postgres.
enum Time {
    Manual(ManualClock),
    Real,
}

impl Time {
    async fn pass(&self, d: Duration) {
        match self {
            Self::Manual(clock) => clock.advance(d),
            Self::Real => tokio::time::sleep(d).await,
        }
    }
}

async fn values_and_delete(s: &dyn KeyValue) {
    assert_eq!(s.get("a").await.expect("get"), None);
    s.set_for("a", b"1", LONG).await.expect("set");
    s.set_for("a", &[0, 255, 92], LONG)
        .await
        .expect("overwrite");
    assert_eq!(s.get("a").await.expect("get"), Some(vec![0, 255, 92]));
    s.set_for("empty", b"", LONG).await.expect("set empty");
    assert_eq!(s.get("empty").await.expect("get"), Some(Vec::new()));
    assert!(s.delete("a").await.expect("delete"));
    assert!(!s.delete("a").await.expect("delete again"));
    assert_eq!(s.get("a").await.expect("get"), None);
}

async fn compare_operations(s: &dyn KeyValue) {
    assert!(s.set_if_absent("n", b"mine", LONG).await.expect("nx"));
    assert!(!s.set_if_absent("n", b"other", LONG).await.expect("nx"));
    assert!(!s.delete_if("n", b"other").await.expect("delete_if"));
    assert!(!s.expire_if("n", b"other", LONG).await.expect("expire_if"));
    assert_eq!(s.get("n").await.expect("get"), Some(b"mine".to_vec()));
    assert!(s.expire_if("n", b"mine", LONG).await.expect("expire_if"));
    assert!(s.delete_if("n", b"mine").await.expect("delete_if"));
    assert!(!s.delete_if("n", b"mine").await.expect("only once"));
}

async fn expiry(s: &dyn KeyValue, time: &Time) {
    for key in ["get", "nx", "del", "cad", "exp", "cae"] {
        s.set_for(key, b"old", SHORT).await.expect("set");
    }
    let left = s.ttl("get").await.expect("ttl").expect("live");
    assert!(left > Duration::ZERO && left <= SHORT, "{left:?}");
    time.pass(PAST).await;
    assert_eq!(s.get("get").await.expect("get"), None);
    assert_eq!(s.ttl("get").await.expect("ttl"), None);
    assert!(!s.delete("del").await.expect("delete"));
    assert!(!s.delete_if("cad", b"old").await.expect("delete_if"));
    assert!(!s.expire("exp", LONG).await.expect("expire"));
    assert!(!s.expire_if("cae", b"old", LONG).await.expect("expire_if"));
    assert_eq!(s.get("exp").await.expect("not revived"), None);
    assert!(s.set_if_absent("nx", b"new", LONG).await.expect("nx"));
    assert_eq!(s.get("nx").await.expect("get"), Some(b"new".to_vec()));
}

async fn touch(s: &dyn KeyValue, time: &Time) {
    assert!(!s.expire("t", LONG).await.expect("missing"));
    s.set_for("t", b"v", SHORT).await.expect("set");
    assert!(s.expire("t", LONG).await.expect("expire"));
    time.pass(PAST).await;
    assert_eq!(s.get("t").await.expect("get"), Some(b"v".to_vec()));
    let left = s.ttl("t").await.expect("ttl").expect("live");
    assert!(left > SHORT && left <= LONG, "{left:?}");
}

async fn counters(s: &dyn KeyValue, time: &Time) {
    assert_eq!(s.incr("c", 5, SHORT).await.expect("first"), 5);
    time.pass(PART).await;
    // A later, longer TTL must not move the expiry set by the first write.
    assert_eq!(s.incr("c", -7, LONG).await.expect("second"), -2);
    assert_eq!(s.get("c").await.expect("get"), Some(b"-2".to_vec()));
    time.pass(PART).await;
    assert_eq!(s.incr("c", 1, LONG).await.expect("new window"), 1);

    for bad in [
        &b"x"[..],
        b"",
        b"1.5",
        b" 1",
        b"+1",
        b"0x1",
        b"1\n",
        &[0, 255],
        b"-",
        b"00000000000000000001",
    ] {
        s.set_for("bad", bad, LONG).await.expect("set");
        let got = s.incr("bad", 1, LONG).await;
        assert!(
            matches!(got, Err(KvError::NotAnInteger)),
            "{bad:?}: {got:?}"
        );
        assert_eq!(s.get("bad").await.expect("unchanged"), Some(bad.to_vec()));
    }
    for (value, by) in [
        (i64::MAX.to_string(), 1),
        (i64::MIN.to_string(), -1),
        ("9999999999999999999".to_owned(), -1),
    ] {
        s.set_for("big", value.as_bytes(), LONG).await.expect("set");
        let got = s.incr("big", by, LONG).await;
        assert!(matches!(got, Err(KvError::Overflow)), "{value}: {got:?}");
        assert_eq!(s.get("big").await.expect("unchanged"), Some(value.into()));
    }
}

async fn one_winner(s: Arc<dyn KeyValue>, time: &Time) {
    // Once on a missing key, once on an expired one.
    for key in ["race", "stale"] {
        if key == "stale" {
            s.set_for(key, b"old", SHORT).await.expect("set");
            time.pass(PAST).await;
        }
        let tasks: Vec<_> = (0..20u8)
            .map(|i| {
                let s = Arc::clone(&s);
                tokio::spawn(async move { s.set_if_absent(key, &[i], LONG).await.expect("nx") })
            })
            .collect();
        let mut winners = Vec::new();
        for (i, task) in (0..20u8).zip(tasks) {
            if task.await.expect("join") {
                winners.push(i);
            }
        }
        assert_eq!(winners.len(), 1, "{key}: {winners:?}");
        assert_eq!(s.get(key).await.expect("get"), Some(winners));
    }
    let tasks: Vec<_> = (0..20)
        .map(|_| {
            let s = Arc::clone(&s);
            tokio::spawn(async move { s.incr("sum", 1, LONG).await.expect("incr") })
        })
        .collect();
    for task in tasks {
        task.await.expect("join");
    }
    assert_eq!(s.get("sum").await.expect("get"), Some(b"20".to_vec()));
}

async fn one_consumer(s: Arc<dyn KeyValue>) {
    s.set_for("token", b"once", LONG).await.expect("set");
    let tasks: Vec<_> = (0..20)
        .map(|_| {
            let s = Arc::clone(&s);
            tokio::spawn(async move { s.delete_if("token", b"once").await.expect("delete_if") })
        })
        .collect();
    let mut consumed = 0;
    for task in tasks {
        consumed += u32::from(task.await.expect("join"));
    }
    assert_eq!(consumed, 1);
}

/// Entries written again while two sweepers run: none of them may disappear.
async fn sweeping_spares_rewritten_entries(s: Arc<dyn KeyValue>, time: &Time) {
    let keys: Vec<String> = (0..40).map(|i| format!("again{i}")).collect();
    for key in &keys {
        s.set_for(key, b"old", SHORT).await.expect("set");
    }
    time.pass(PAST).await;
    let sweepers: Vec<_> = (0..2)
        .map(|_| {
            let s = Arc::clone(&s);
            tokio::spawn(async move {
                for _ in 0..20 {
                    s.sweep(3).await.expect("sweep");
                }
            })
        })
        .collect();
    for key in &keys {
        s.set_for(key, b"new", LONG).await.expect("rewrite");
    }
    for sweeper in sweepers {
        sweeper.await.expect("join");
    }
    for key in &keys {
        assert_eq!(s.get(key).await.expect("get"), Some(b"new".to_vec()));
    }
}

async fn sweeping(s: &dyn KeyValue, time: &Time) {
    s.sweep(u32::MAX).await.expect("start clean");
    for key in ["s1", "s2", "s3"] {
        s.set_for(key, b"v", SHORT).await.expect("set");
    }
    s.set_for("keep", b"v", LONG).await.expect("set");
    assert_eq!(s.sweep(100).await.expect("nothing expired"), 0);
    s.set_for("deleted", b"v", SHORT).await.expect("set");
    time.pass(PAST).await;
    // Removed although it had expired, so the sweeps below do not find it.
    assert!(!s.delete("deleted").await.expect("delete"));
    assert_eq!(s.sweep(0).await.expect("zero"), 0);
    assert_eq!(s.sweep(2).await.expect("batch"), 2);
    assert_eq!(s.sweep(2).await.expect("rest"), 1);
    assert_eq!(s.sweep(2).await.expect("done"), 0);
    assert_eq!(s.get("keep").await.expect("kept"), Some(b"v".to_vec()));
}

async fn json(s: &dyn KeyValue) {
    s.set_json_for("j", &vec![1_u32, 2], LONG)
        .await
        .expect("set");
    let got: Option<Vec<u32>> = s.get_json("j").await.expect("get");
    assert_eq!(got, Some(vec![1, 2]));
    assert_eq!(s.get_json::<u32>("absent").await.expect("get"), None);
    s.set_for("j", b"\"private-text\"", LONG)
        .await
        .expect("set");
    let error = s.get_json::<u32>("j").await.expect_err("wrong type");
    assert!(matches!(error, KvError::Json { .. }));
    assert!(!format!("{error} {error:?}").contains("private-text"));
}

async fn limits(s: &dyn KeyValue) {
    let long_key = "k".repeat(MAX_KEY_BYTES + 1);
    let big = vec![0; MAX_VALUE_BYTES + 1];
    for key in ["", "a\0b", long_key.as_str()] {
        assert!(s.get(key).await.is_err());
        assert!(s.set_for(key, b"v", LONG).await.is_err());
        assert!(s.set_if_absent(key, b"v", LONG).await.is_err());
        assert!(s.delete(key).await.is_err());
        assert!(s.delete_if(key, b"v").await.is_err());
        assert!(s.expire(key, LONG).await.is_err());
        assert!(s.expire_if(key, b"v", LONG).await.is_err());
        assert!(s.ttl(key).await.is_err());
        assert!(s.incr(key, 1, LONG).await.is_err());
    }
    assert!(matches!(
        s.set_for("k", &big, LONG).await,
        Err(KvError::ValueTooLarge { .. })
    ));
    assert!(s.set_if_absent("k", &big, LONG).await.is_err());
    assert!(s.delete_if("k", &big).await.is_err());
    assert!(s.expire_if("k", &big, LONG).await.is_err());
    for ttl in [Duration::ZERO, MAX_TTL + Duration::from_millis(1)] {
        assert!(matches!(
            s.set_for("k", b"v", ttl).await,
            Err(KvError::InvalidTtl)
        ));
        assert!(s.set_if_absent("k", b"v", ttl).await.is_err());
        assert!(s.expire("k", ttl).await.is_err());
        assert!(s.expire_if("k", b"v", ttl).await.is_err());
        assert!(s.incr("k", 1, ttl).await.is_err());
    }
    assert_eq!(s.get("k").await.expect("nothing written"), None);
    // The largest accepted inputs also pass the table's own checks.
    let key = "k".repeat(MAX_KEY_BYTES);
    s.set_for(&key, &vec![0; MAX_VALUE_BYTES], MAX_TTL)
        .await
        .expect("maximum");
    assert!(s.delete(&key).await.expect("delete"));
}

async fn suite(store: Arc<dyn KeyValue>, time: Time) {
    let s = &*store;
    values_and_delete(s).await;
    compare_operations(s).await;
    expiry(s, &time).await;
    touch(s, &time).await;
    counters(s, &time).await;
    sweeping(s, &time).await;
    json(s).await;
    limits(s).await;
    one_winner(Arc::clone(&store), &time).await;
    one_consumer(Arc::clone(&store)).await;
    sweeping_spares_rewritten_entries(store, &time).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_store_behaves() {
    let clock = ManualClock::new();
    let store = Arc::new(MemoryKeyValue::with_clock(clock.clone()));
    suite(store, Time::Manual(clock)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_store_behaves() {
    let t = TestDb::new(&[&MIGRATIONS]).await;
    suite(Arc::new(PgKeyValue::new(t.db().clone())), Time::Real).await;
    t.cleanup().await;
}

#[tokio::test]
async fn postgres_table_is_unlogged_and_migrations_rerun() {
    let t = TestDb::new(&[&MIGRATIONS]).await;
    kit_db::migrate(t.db(), &[&MIGRATIONS])
        .await
        .expect("idempotent");
    let persistence: String = kit_db::sqlx::query_scalar(
        "SELECT relpersistence::text FROM pg_class WHERE oid = 'kit_kv.entries'::regclass",
    )
    .fetch_one(t.db().pool())
    .await
    .expect("catalog");
    assert_eq!(persistence, "u");
    t.cleanup().await;
}

#[tokio::test]
async fn memory_ttl_is_exact_to_the_millisecond() {
    let clock = ManualClock::new();
    let s = MemoryKeyValue::with_clock(clock.clone());
    s.set_for("k", b"v", Duration::from_millis(5))
        .await
        .expect("set");
    clock.advance(Duration::from_millis(4));
    assert_eq!(
        s.ttl("k").await.expect("ttl"),
        Some(Duration::from_millis(1))
    );
    clock.advance(Duration::from_millis(1));
    assert_eq!(s.get("k").await.expect("get"), None);
}

#[tokio::test]
async fn debug_output_hides_entries() {
    let s = MemoryKeyValue::new();
    s.set_for("secret-key", b"secret-value", LONG)
        .await
        .expect("set");
    assert!(!format!("{s:?}").contains("secret"));
}
