//! Recording, consumers, repeats and the feed, on a real database.

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kit_db::sqlx::{self, AssertSqlSafe, PgConnection, PgPool};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use mod_events::core::{EventType, MAX_DATA_BYTES};
use mod_events::{Change, Events, EventsError, MIGRATIONS};
use ports::PortError;
use ports::events::{DomainEvent, EventConsumer};
use serde_json::{Value, json};

const PAID: &str = "order.paid";
const FLAGGED: &str = "order.flagged";

/// Wants what it is told to want, and writes down what it gets.
#[derive(Default)]
struct Listener {
    wants: Mutex<Vec<&'static str>>,
    fails: AtomicBool,
    got: Mutex<Vec<DomainEvent>>,
}

#[async_trait]
impl EventConsumer for Listener {
    async fn wants(&self, _: &mut PgConnection, _: ScopeId, kind: &str) -> Result<bool, PortError> {
        Ok(self.wants.lock().unwrap().contains(&kind))
    }

    async fn recorded(
        &self,
        _: &mut PgConnection,
        _: ScopeId,
        event: &DomainEvent,
    ) -> Result<(), PortError> {
        if self.fails.load(SeqCst) {
            return Err(PortError("full".into()));
        }
        self.got.lock().unwrap().push(event.clone());
        Ok(())
    }
}

struct World {
    test: TestDb,
    events: Events,
    listener: Arc<Listener>,
    scope: ScopeId,
}

impl World {
    async fn new(wants: &[&'static str]) -> Self {
        let test = TestDb::new(&[&MIGRATIONS]).await;
        let listener = Arc::new(Listener::default());
        listener.wants.lock().unwrap().extend(wants);
        let events = Events::new(&[EventType::public(PAID), EventType::internal(FLAGGED)])
            .consumer(listener.clone());
        Self {
            test,
            events,
            listener,
            scope: ScopeId::from_uuid(new_id()),
        }
    }

    fn pool(&self) -> &PgPool {
        self.test.db().pool()
    }

    async fn paid(&self, conn: &mut PgConnection, n: i64) -> Uuid {
        let data = json!({ "n": n });
        let recorded = self.events.record(conn, self.scope, PAID, None, data);
        recorded.await.unwrap().unwrap()
    }

    /// The numbers in the feed after a cursor, and the next cursor.
    async fn read(&self, cursor: i64, limit: i64) -> (Vec<i64>, i64, bool) {
        let mut conn = self.pool().acquire().await.unwrap();
        let page = self
            .events
            .read_after(&mut conn, self.scope, cursor, limit)
            .await
            .unwrap();
        let numbers = page.events.iter().map(|e| e.data["n"].as_i64().unwrap());
        (numbers.collect(), page.cursor, page.more)
    }

    async fn count(&self, table: &str) -> i64 {
        let sql = format!("SELECT count(*) FROM events.{table}");
        let count = sqlx::query_scalar(AssertSqlSafe(sql));
        count.fetch_one(self.pool()).await.unwrap()
    }

    async fn run(&self, sql: &'static str) {
        sqlx::raw_sql(sql).execute(self.pool()).await.unwrap();
    }
}

#[tokio::test]
async fn only_wanted_events_are_kept() {
    let w = World::new(&[PAID]).await;
    let mut conn = w.pool().acquire().await.unwrap();
    let subject = new_id();
    let data = json!({"name": "a\0b"});
    let kept = w
        .events
        .record(&mut conn, w.scope, PAID, Some(subject), data)
        .await
        .unwrap()
        .unwrap();
    let left = w
        .events
        .record(&mut conn, w.scope, FLAGGED, None, Value::Null)
        .await;
    assert_eq!(left.unwrap(), None);
    {
        let got = w.listener.got.lock().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].id, got[0].subject), (kept, Some(subject)));
        assert!(got[0].public);
        assert_eq!(got[0].data, json!({"name": "ab"}));
    }
    assert_eq!(w.count("events").await, 1);

    let unknown = w
        .events
        .record(&mut conn, w.scope, "order.lost", None, Value::Null)
        .await;
    assert!(matches!(unknown, Err(EventsError::UnknownKind(kind)) if kind == "order.lost"));

    let large = json!("x".repeat(MAX_DATA_BYTES - 1));
    let refused = w.events.record(&mut conn, w.scope, PAID, None, large).await;
    assert!(matches!(refused, Err(EventsError::TooLarge)));

    // From the moment on that somebody wants it.
    w.listener.wants.lock().unwrap().push(FLAGGED);
    let now = w
        .events
        .record(&mut conn, w.scope, FLAGGED, None, Value::Null)
        .await;
    assert!(now.unwrap().is_some());
    assert!(!w.listener.got.lock().unwrap()[1].public);
    drop(conn);
    w.test.cleanup().await;
}

#[tokio::test]
async fn an_event_shares_the_fate_of_its_change() {
    let w = World::new(&[PAID]).await;
    let mut tx = w.pool().begin().await.unwrap();
    w.paid(&mut tx, 1).await;
    tx.rollback().await.unwrap();
    assert_eq!(w.count("events").await, 0);

    w.listener.fails.store(true, SeqCst);
    let mut tx = w.pool().begin().await.unwrap();
    let failed = w
        .events
        .record(&mut tx, w.scope, PAID, None, json!({}))
        .await;
    assert!(matches!(failed, Err(EventsError::Consumer(PortError(why))) if why == "full"));
    drop(tx);
    w.test.cleanup().await;
}

#[tokio::test]
async fn an_event_that_says_the_same_is_left_out() {
    let w = World::new(&[]).await;
    let mut conn = w.pool().acquire().await.unwrap();
    let subject = new_id();
    let mut say = async |aspect: &str, now: &str| {
        let change = Change {
            aspect,
            now: now.as_bytes(),
        };
        w.events
            .record_change(&mut conn, w.scope, PAID, subject, change, json!({"n": 1}))
            .await
            .unwrap()
            .is_some()
    };
    // Nobody wants it, and that is no reason to leave the next one out.
    assert!(!say("status", "sent").await);
    w.listener.wants.lock().unwrap().push(PAID);
    assert!(say("status", "sent").await);
    assert!(!say("status", "sent").await);
    assert!(say("priority", "sent").await);
    assert!(say("status", "failed").await);
    assert!(say("status", "sent").await);
    // A change that nobody wanted to hear of counts: the next event says something new.
    let stop = |wants: bool| {
        let mut wanted = w.listener.wants.lock().unwrap();
        wanted.clear();
        wanted.extend(wants.then_some(PAID));
    };
    stop(false);
    assert!(!say("status", "sent").await);
    assert!(!say("priority", "high").await);
    stop(true);
    assert!(!say("status", "sent").await, "nothing changed");
    assert!(say("priority", "sent").await, "it was high meanwhile");
    // Known for as long as events are kept.
    w.run("UPDATE events.fingerprints SET set_at = now() - interval '7 days'")
        .await;
    assert!(say("status", "sent").await);
    assert!(!say("status", "sent").await);
    drop(conn);
    w.test.cleanup().await;
}

/// A change that nobody wants to hear of waits for an event that is not committed yet and says something else.
#[tokio::test]
async fn a_change_meets_an_event_that_is_not_committed() {
    let w = World::new(&[PAID]).await;
    let subject = new_id();
    let say = async |conn: &mut PgConnection, now: &str| {
        let change = Change {
            aspect: "status",
            now: now.as_bytes(),
        };
        w.events
            .record_change(conn, w.scope, PAID, subject, change, json!({"n": 1}))
            .await
            .unwrap()
            .is_some()
    };
    let mut first = w.pool().begin().await.unwrap();
    assert!(say(&mut first, "sent").await);
    w.listener.wants.lock().unwrap().clear();
    let mut second = w.pool().acquire().await.unwrap();
    let commit = async {
        w.test.wait_for_locks(1).await;
        first.commit().await.unwrap();
    };
    let (told, ()) = tokio::join!(say(&mut second, "failed"), commit);
    assert!(!told);
    w.listener.wants.lock().unwrap().push(PAID);
    assert!(say(&mut second, "sent").await, "it had failed meanwhile");
    drop(second);
    w.test.cleanup().await;
}

/// What cannot be recorded is not taken for the last event either, whatever the caller does with its transaction.
#[tokio::test]
async fn an_event_that_is_too_large_leaves_nothing() {
    let w = World::new(&[PAID]).await;
    let mut conn = w.pool().acquire().await.unwrap();
    let subject = new_id();
    let change = Change {
        aspect: "status",
        now: b"sent",
    };
    let mut say = async |data| {
        w.events
            .record_change(&mut conn, w.scope, PAID, subject, change, data)
            .await
    };
    let refused = say(json!("a".repeat(300_000))).await;
    assert!(matches!(refused, Err(EventsError::TooLarge)));
    assert!(say(json!({"n": 1})).await.unwrap().is_some());
    drop(conn);
    w.test.cleanup().await;
}

#[tokio::test]
async fn the_feed_skips_no_late_commit() {
    let w = World::new(&[PAID, FLAGGED]).await;
    let mut slow = w.pool().begin().await.unwrap();
    w.paid(&mut slow, 1).await;
    let mut quick = w.pool().begin().await.unwrap();
    w.paid(&mut quick, 2).await;
    w.events
        .record(&mut quick, w.scope, FLAGGED, None, json!({"n": 0}))
        .await
        .unwrap();
    quick.commit().await.unwrap();

    let (seen, cursor, more) = w.read(0, 10).await;
    assert_eq!((seen, more), (vec![2], false));
    slow.commit().await.unwrap();
    let (seen, cursor, _) = w.read(cursor, 10).await;
    assert_eq!(seen, [1]);
    assert_eq!(w.read(cursor, 10).await, (vec![], cursor, false));
    // Everybody sees the same order, and nobody the events of others.
    assert_eq!(w.read(0, 10).await.0, [2, 1]);
    let other = World {
        test: TestDb::new(&[]).await,
        scope: ScopeId::from_uuid(new_id()),
        events: w.events.clone(),
        listener: w.listener.clone(),
    };
    let mut conn = w.pool().acquire().await.unwrap();
    let page = other.events.read_after(&mut conn, other.scope, 0, 10).await;
    assert!(page.unwrap().events.is_empty());
    drop(conn);
    other.test.cleanup().await;
    w.test.cleanup().await;
}

#[tokio::test]
async fn pages_and_the_end_of_the_feed() {
    let w = World::new(&[PAID]).await;
    let mut conn = w.pool().acquire().await.unwrap();
    assert_eq!(w.events.end(&mut conn, w.scope).await.unwrap(), 0);
    for n in 1..=5 {
        w.paid(&mut conn, n).await;
    }
    let (first, cursor, more) = w.read(0, 2).await;
    assert_eq!((first, more), (vec![1, 2], true));
    let (second, _, more) = w.read(cursor, 3).await;
    assert_eq!((second, more), (vec![3, 4, 5], false));

    // Somebody new hears only of what comes, also when nobody has read for long.
    w.run(
        "INSERT INTO events.events (id, scope_id, kind, public, data)
         SELECT gen_random_uuid(), scope_id, 'order.paid', true, '{\"n\": 9}'
           FROM events.events, generate_series(1, 2000)",
    )
    .await;
    let end = w.events.end(&mut conn, w.scope).await.unwrap();
    assert_eq!(w.read(end, 10).await.0, [0; 0]);
    w.paid(&mut conn, 6).await;
    assert_eq!(w.read(end, 10).await.0, [6]);
    drop(conn);
    w.test.cleanup().await;
}

/// Two who say the same at the same time: one event.
#[tokio::test]
async fn a_change_is_told_once() {
    let w = World::new(&[PAID]).await;
    let subject = new_id();
    let change = Change {
        aspect: "status",
        now: b"sent",
    };
    let say = async || {
        let mut tx = w.pool().begin().await.unwrap();
        let said = w
            .events
            .record_change(&mut tx, w.scope, PAID, subject, change, json!({"n": 1}))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.commit().await.unwrap();
        said.is_some()
    };
    let (one, other) = tokio::join!(say(), say());
    assert!(one != other);
    assert_eq!(w.count("events").await, 1);
    w.test.cleanup().await;
}

/// Places that a reader took back are given again, and nobody misses an event.
#[tokio::test]
async fn a_page_that_is_rolled_back() {
    let w = World::new(&[PAID]).await;
    let mut conn = w.pool().acquire().await.unwrap();
    w.paid(&mut conn, 1).await;
    let mut tx = w.pool().begin().await.unwrap();
    let page = w.events.read_after(&mut tx, w.scope, 0, 10).await.unwrap();
    assert_eq!(page.events.len(), 1);
    tx.rollback().await.unwrap();
    w.paid(&mut conn, 2).await;
    let (seen, cursor, _) = w.read(0, 10).await;
    assert_eq!(seen, [1, 2]);
    assert!(cursor > page.cursor);

    // With a snapshot from before, a reader fails rather than to give a place twice.
    w.paid(&mut conn, 3).await;
    let mut old = w.pool().begin().await.unwrap();
    sqlx::raw_sql("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; SELECT 1")
        .execute(&mut *old)
        .await
        .unwrap();
    assert_eq!(w.read(cursor, 10).await.0, [3]);
    let refused = w.events.read_after(&mut old, w.scope, cursor, 10).await;
    assert!(matches!(refused, Err(EventsError::Db(_))));
    drop(old);
    drop(conn);
    w.test.cleanup().await;
}

/// Somebody deletes while others read: they take turns.
#[tokio::test]
async fn a_deletion_waits_for_a_reader() {
    let w = World::new(&[PAID]).await;
    let mut conn = w.pool().acquire().await.unwrap();
    let subject = new_id();
    let data = json!({"n": 1});
    let about = w
        .events
        .record(&mut conn, w.scope, PAID, Some(subject), data);
    about.await.unwrap();
    let mut reader = w.pool().begin().await.unwrap();
    let page = w.events.read_after(&mut reader, w.scope, 0, 10).await;
    assert_eq!(page.unwrap().events.len(), 1);
    let forget = w.events.forget(&mut conn, w.scope, subject);
    let commit = async {
        w.test.wait_for_locks(1).await;
        reader.commit().await.unwrap();
    };
    let (gone, ()) = tokio::join!(forget, commit);
    assert_eq!(gone.unwrap(), 1);
    drop(conn);
    w.test.cleanup().await;
}

/// Writers whose transactions overlap, and readers who go on from where they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_writers_and_readers() {
    const EACH: i64 = 40;
    let w = Arc::new(World::new(&[PAID]).await);
    let writers = [0, 1].map(|writer| {
        let w = w.clone();
        tokio::spawn(async move {
            for n in 0..EACH {
                let mut tx = w.pool().begin().await.unwrap();
                w.paid(&mut tx, writer * EACH + n).await;
                tokio::time::sleep(Duration::from_millis(if writer == 0 { 2 } else { 5 })).await;
                tx.commit().await.unwrap();
            }
        })
    });
    let readers = [3, 50].map(|limit| {
        let w = w.clone();
        tokio::spawn(async move {
            let (mut all, mut cursor) = (Vec::new(), 0);
            while all.len() < usize::try_from(2 * EACH).unwrap() {
                let (seen, next, _) = w.read(cursor, limit).await;
                all.extend(seen);
                cursor = next;
            }
            all
        })
    });
    for writer in writers {
        writer.await.unwrap();
    }
    let mut lists = Vec::new();
    for reader in readers {
        let read = tokio::time::timeout(Duration::from_secs(30), reader).await;
        lists.push(read.expect("an event was skipped").unwrap());
    }
    assert_eq!(lists[0], lists[1]);
    for writer in [0, 1] {
        // Each writer's own events stay in their order.
        let own = lists[0].iter().filter(|n| **n / EACH == writer).copied();
        assert!(own.eq(writer * EACH..(writer + 1) * EACH));
    }
    Arc::into_inner(w).unwrap().test.cleanup().await;
}

#[tokio::test]
async fn what_is_old_or_must_go_is_deleted() {
    let w = World::new(&[PAID]).await;
    let mut conn = w.pool().acquire().await.unwrap();
    let (gone, stays) = (new_id(), new_id());
    for subject in [gone, gone, stays] {
        let now = new_id();
        let change = Change {
            aspect: "status",
            now: now.as_bytes(),
        };
        w.events
            .record_change(&mut conn, w.scope, PAID, subject, change, json!({"n": 1}))
            .await
            .unwrap();
    }
    let elsewhere = ScopeId::from_uuid(new_id());
    let none = w.events.forget(&mut conn, elsewhere, gone).await;
    assert_eq!(none.unwrap(), 0);
    assert_eq!(w.events.forget(&mut conn, w.scope, gone).await.unwrap(), 2);
    assert_eq!(w.count("events").await, 1);
    assert_eq!(w.count("fingerprints").await, 1);

    assert_eq!(w.events.prune(w.pool(), 10).await.unwrap(), 0);
    w.run("UPDATE events.events SET created_at = now() - interval '8 days'")
        .await;
    w.run("UPDATE events.fingerprints SET set_at = now() - interval '8 days'")
        .await;
    let longer = w.events.clone().keep(Duration::from_hours(24 * 9));
    assert_eq!(longer.prune(w.pool(), 10).await.unwrap(), 0);
    assert_eq!(w.events.prune(w.pool(), 10).await.unwrap(), 2);

    for n in 0..3 {
        w.paid(&mut conn, n).await;
    }
    for gone in [2, 1, 0] {
        let some = w.events.delete_scope(&mut conn, w.scope, 2).await;
        assert_eq!(some.unwrap(), gone);
    }
    drop(conn);
    w.test.cleanup().await;
}

/// What is read does not grow with what is there.
#[tokio::test]
async fn the_queries_have_their_indexes() {
    let w = World::new(&[PAID]).await;
    let scope = w.scope.as_uuid();
    let many = format!(
        "INSERT INTO events.events (id, scope_id, kind, public, subject_id, data, seq)
         SELECT gen_random_uuid(), CASE WHEN i % 2 = 0 THEN '{scope}'::uuid ELSE gen_random_uuid() END,
                'order.paid', true, gen_random_uuid(), '{{}}', nextval('events.events_seq')
           FROM generate_series(1, 6000) i;
         ANALYZE events.events"
    );
    let many = sqlx::raw_sql(AssertSqlSafe(many));
    many.execute(w.pool()).await.unwrap();
    let mut tx = w.pool().begin().await.unwrap();
    w.paid(&mut tx, 1).await;
    let mut before = 0;
    for (what, most) in [
        ("a page", 60),
        ("the end", 10),
        ("a subject", 5),
        ("a workspace that is gone", 5),
    ] {
        match what {
            "a page" => {
                let page = w.events.read_after(&mut tx, w.scope, 5_000, 20).await;
                assert_eq!(page.unwrap().events.len(), 20);
            }
            "the end" => assert_eq!(w.events.end(&mut tx, w.scope).await.unwrap(), 6_001),
            "a workspace that is gone" => {
                let gone = ScopeId::from_uuid(new_id());
                let gone = w.events.delete_scope(&mut tx, gone, 100).await;
                assert_eq!(gone.unwrap(), 0);
            }
            _ => {
                let gone = w.events.forget(&mut tx, w.scope, new_id()).await;
                assert_eq!(gone.unwrap(), 0);
            }
        }
        let now: i64 = sqlx::query_scalar(
            "SELECT sum(seq_tup_read + COALESCE(idx_tup_fetch, 0))::bigint FROM pg_stat_xact_user_tables
              WHERE schemaname = 'events'",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert!(now - before <= most, "{what}: {} rows", now - before);
        before = now;
    }
    tx.rollback().await.unwrap();
    w.test.cleanup().await;
}
