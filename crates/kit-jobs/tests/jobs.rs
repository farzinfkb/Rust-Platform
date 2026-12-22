#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{TimeZone, Utc};
use kit_jobs::{
    Backoff, CancellationToken, Job, JobError, JobStatus, Scheduler, Worker, archive_done, enqueue,
    get_job, reap_expired,
};
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgPool, Row};
use uuid::Uuid;

struct TestDb {
    pool: PgPool,
    admin: PgPool,
    name: String,
}

impl TestDb {
    async fn new() -> Self {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://app:app_dev@127.0.0.1:5432/app_dev".into());
        let opts = PgConnectOptions::from_str(&url).unwrap();
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(opts.clone())
            .await
            .unwrap();
        let name = format!("kit_jobs_test_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(16)
            .connect_with(opts.database(&name))
            .await
            .unwrap();
        kit_jobs::migrate(&pool).await.unwrap();
        // Idempotent.
        kit_jobs::migrate(&pool).await.unwrap();
        Self { pool, admin, name }
    }

    async fn drop_db(self) {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        )))
        .execute(&self.admin)
        .await
        .unwrap();
    }
}

async fn count(pool: &PgPool, filter: &str) -> i64 {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM kit_jobs.jobs WHERE {filter}"
    )))
    .fetch_one(pool)
    .await
    .unwrap()
    .get(0)
}

async fn wait_for<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..200 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

fn fast_worker(pool: &PgPool) -> Worker {
    Worker::new(pool.clone())
        .poll_interval(Duration::from_millis(20))
        .reap_interval(Duration::from_millis(100))
        .backoff(Backoff {
            base: Duration::from_millis(10),
            max: Duration::from_millis(40),
        })
        .shutdown_grace(Duration::from_secs(5))
}

#[tokio::test]
async fn outbox_rollback_leaves_no_job() {
    let db = TestDb::new().await;

    let mut tx = db.pool.begin().await.unwrap();
    enqueue(&mut *tx, Job::new("mail", json!({"to": "a"})))
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(count(&db.pool, "true").await, 0);

    let mut tx = db.pool.begin().await.unwrap();
    let id = enqueue(&mut *tx, Job::new("mail", json!({"to": "b"})))
        .await
        .unwrap()
        .unwrap();
    // Not visible to others before commit.
    assert_eq!(count(&db.pool, "true").await, 0);
    tx.commit().await.unwrap();
    let rec = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!(rec.status, JobStatus::Queued);
    assert_eq!(rec.payload, json!({"to": "b"}));
    db.drop_db().await;
}

#[tokio::test]
async fn dedupe_key_is_unique_when_present() {
    let db = TestDb::new().await;
    let a = enqueue(&db.pool, Job::new("k", json!({})).dedupe_key("x"))
        .await
        .unwrap();
    let b = enqueue(&db.pool, Job::new("k", json!({})).dedupe_key("x"))
        .await
        .unwrap();
    assert!(a.is_some());
    assert!(b.is_none());
    // Without key, duplicates are fine.
    enqueue(&db.pool, Job::new("k", json!({})))
        .await
        .unwrap()
        .unwrap();
    enqueue(&db.pool, Job::new("k", json!({})))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count(&db.pool, "true").await, 3);
    db.drop_db().await;
}

#[tokio::test]
async fn delayed_job_waits_for_run_at() {
    let db = TestDb::new().await;
    let id = enqueue(
        &db.pool,
        Job::new("k", json!({})).delay(Duration::from_millis(600)),
    )
    .await
    .unwrap()
    .unwrap();
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool).register("k", |_c, _p| async { Ok(()) });
    let h = tokio::spawn(w.run(cancel.clone()));
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        get_job(&db.pool, id).await.unwrap().unwrap().status,
        JobStatus::Queued
    );
    let pool = db.pool.clone();
    wait_for("delayed job done", || async {
        get_job(&pool, id).await.unwrap().unwrap().status == JobStatus::Done
    })
    .await;
    cancel.cancel();
    h.await.unwrap();
    db.drop_db().await;
}

#[tokio::test]
async fn retries_with_backoff_then_dead() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("boom", json!({})).max_attempts(3))
        .await
        .unwrap()
        .unwrap();
    let fatal = enqueue(&db.pool, Job::new("fatal", json!({})).max_attempts(3))
        .await
        .unwrap()
        .unwrap();
    let panics = enqueue(&db.pool, Job::new("panic", json!({})).max_attempts(2))
        .await
        .unwrap()
        .unwrap();

    let calls = Arc::new(Mutex::new(Vec::<i32>::new()));
    let c2 = Arc::clone(&calls);
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool)
        .register("boom", move |ctx, _| {
            let c = Arc::clone(&c2);
            async move {
                c.lock().unwrap().push(ctx.attempt);
                Err(JobError::retry("nope"))
            }
        })
        .register("fatal", |_c, _p| async {
            Err(JobError::fatal("bad payload"))
        })
        .register("panic", |_c, _p| async { panic!("kaboom") });
    let h = tokio::spawn(w.run(cancel.clone()));

    let pool = db.pool.clone();
    wait_for("all dead", || async {
        count(&pool, "status = 'dead'").await == 3
    })
    .await;
    cancel.cancel();
    h.await.unwrap();

    let r = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!((r.attempts, r.status), (3, JobStatus::Dead));
    assert_eq!(r.last_error.as_deref(), Some("nope"));
    assert_eq!(*calls.lock().unwrap(), vec![1, 2, 3]);
    let r = get_job(&db.pool, fatal).await.unwrap().unwrap();
    assert_eq!((r.attempts, r.status), (1, JobStatus::Dead));
    let r = get_job(&db.pool, panics).await.unwrap().unwrap();
    assert_eq!((r.attempts, r.status), (2, JobStatus::Dead));
    assert_eq!(r.last_error.as_deref(), Some("handler panicked"));
    db.drop_db().await;
}

#[tokio::test]
async fn failed_job_is_delayed_by_backoff() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("boom", json!({})))
        .await
        .unwrap()
        .unwrap();
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool)
        .backoff(Backoff {
            base: Duration::from_secs(30),
            max: Duration::from_secs(60),
        })
        .register("boom", |_c, _p| async { Err(JobError::retry("x")) });
    let h = tokio::spawn(w.run(cancel.clone()));
    let pool = db.pool.clone();
    wait_for("failed", || async {
        get_job(&pool, id).await.unwrap().unwrap().status == JobStatus::Failed
    })
    .await;
    let r = get_job(&db.pool, id).await.unwrap().unwrap();
    assert!(
        r.run_at > Utc::now() + chrono::Duration::seconds(10),
        "run_at {:?}",
        r.run_at
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(get_job(&db.pool, id).await.unwrap().unwrap().attempts, 1);
    cancel.cancel();
    h.await.unwrap();
    db.drop_db().await;
}

#[test]
fn backoff_grows_and_is_capped() {
    let b = Backoff {
        base: Duration::from_secs(5),
        max: Duration::from_secs(60),
    };
    assert_eq!(b.ceiling(1), Duration::from_secs(5));
    assert_eq!(b.ceiling(2), Duration::from_secs(10));
    assert_eq!(b.ceiling(3), Duration::from_secs(20));
    assert_eq!(b.ceiling(10), Duration::from_secs(60));
    assert_eq!(b.ceiling(500), Duration::from_secs(60));
    for _ in 0..100 {
        let d = b.delay(3);
        assert!(d >= Duration::from_secs(10) && d <= Duration::from_secs(20));
    }
}

#[tokio::test]
async fn two_workers_never_run_same_job() {
    let db = TestDb::new().await;
    let mut ids = Vec::new();
    for i in 0..60 {
        ids.push(
            enqueue(&db.pool, Job::new("work", json!({"i": i})))
                .await
                .unwrap()
                .unwrap(),
        );
    }
    let seen: Arc<Mutex<HashMap<Uuid, u32>>> = Arc::default();
    let cancel = CancellationToken::new();
    let mut handles = Vec::new();
    for _ in 0..2 {
        let seen = Arc::clone(&seen);
        let w = fast_worker(&db.pool)
            .concurrency(6)
            .register("work", move |ctx, _| {
                let seen = Arc::clone(&seen);
                async move {
                    *seen.lock().unwrap().entry(ctx.id).or_default() += 1;
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    Ok(())
                }
            });
        handles.push(tokio::spawn(w.run(cancel.clone())));
    }
    let pool = db.pool.clone();
    wait_for("all done", || async {
        count(&pool, "status = 'done'").await == 60
    })
    .await;
    cancel.cancel();
    for h in handles {
        h.await.unwrap();
    }
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 60);
        assert!(seen.values().all(|&n| n == 1), "a job ran more than once");
    }
    assert_eq!(count(&db.pool, "attempts <> 1").await, 0);
    db.drop_db().await;
}

#[tokio::test]
async fn expired_lease_is_reclaimed() {
    let db = TestDb::new().await;
    // Simulate a crashed worker: running, attempt 1 consumed, lease already expired.
    let id = enqueue(&db.pool, Job::new("work", json!({})))
        .await
        .unwrap()
        .unwrap();
    sqlx::query(
        "UPDATE kit_jobs.jobs SET status='running', attempts=1,
         locked_until = now() - interval '1 minute' WHERE id=$1",
    )
    .bind(id)
    .execute(&db.pool)
    .await
    .unwrap();
    // Exhausted + expired -> dead, not retried forever.
    let doomed = enqueue(&db.pool, Job::new("work", json!({})).max_attempts(1))
        .await
        .unwrap()
        .unwrap();
    sqlx::query(
        "UPDATE kit_jobs.jobs SET status='running', attempts=1,
         locked_until = now() - interval '1 minute' WHERE id=$1",
    )
    .bind(doomed)
    .execute(&db.pool)
    .await
    .unwrap();
    // A live lease must be left alone.
    let live = enqueue(&db.pool, Job::new("work", json!({})))
        .await
        .unwrap()
        .unwrap();
    sqlx::query(
        "UPDATE kit_jobs.jobs SET status='running', attempts=1,
         locked_until = now() + interval '1 hour' WHERE id=$1",
    )
    .bind(live)
    .execute(&db.pool)
    .await
    .unwrap();

    assert_eq!(reap_expired(&db.pool).await.unwrap(), 2);
    assert_eq!(
        get_job(&db.pool, doomed).await.unwrap().unwrap().status,
        JobStatus::Dead
    );
    assert_eq!(
        get_job(&db.pool, live).await.unwrap().unwrap().status,
        JobStatus::Running
    );

    let cancel = CancellationToken::new();
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let a2 = Arc::clone(&attempts);
    let w = fast_worker(&db.pool).register("work", move |ctx, _| {
        let a = Arc::clone(&a2);
        async move {
            a.lock().unwrap().push((ctx.id, ctx.attempt));
            Ok(())
        }
    });
    let h = tokio::spawn(w.run(cancel.clone()));
    let pool = db.pool.clone();
    wait_for("reclaimed job done", || async {
        get_job(&pool, id).await.unwrap().unwrap().status == JobStatus::Done
    })
    .await;
    cancel.cancel();
    h.await.unwrap();
    assert_eq!(*attempts.lock().unwrap(), vec![(id, 2)]);
    db.drop_db().await;
}

#[tokio::test]
async fn long_job_keeps_lease_via_heartbeat() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("slow", json!({})))
        .await
        .unwrap()
        .unwrap();
    let runs = Arc::new(Mutex::new(0u32));
    let cancel = CancellationToken::new();
    let mut handles = Vec::new();
    for _ in 0..2 {
        let runs = Arc::clone(&runs);
        let w = fast_worker(&db.pool)
            // The job outlives 2.5 leases; renewals come every lease/3, so only a heartbeat more
            // than a whole lease late (seen with 300 ms under a loaded gate) loses it.
            .lease(Duration::from_millis(1000))
            .reap_interval(Duration::from_millis(50))
            .register("slow", move |_c, _p| {
                let runs = Arc::clone(&runs);
                async move {
                    *runs.lock().unwrap() += 1;
                    tokio::time::sleep(Duration::from_millis(2500)).await;
                    Ok(())
                }
            });
        handles.push(tokio::spawn(w.run(cancel.clone())));
    }
    let pool = db.pool.clone();
    wait_for("slow done", || async {
        get_job(&pool, id).await.unwrap().unwrap().status == JobStatus::Done
    })
    .await;
    cancel.cancel();
    for h in handles {
        h.await.unwrap();
    }
    assert_eq!(*runs.lock().unwrap(), 1);
    assert_eq!(get_job(&db.pool, id).await.unwrap().unwrap().attempts, 1);
    db.drop_db().await;
}

#[tokio::test]
async fn graceful_shutdown_waits_for_inflight() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("slow", json!({})))
        .await
        .unwrap()
        .unwrap();
    let cancel = CancellationToken::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let s2 = Arc::clone(&started);
    let w = fast_worker(&db.pool).register("slow", move |_c, _p| {
        let s = Arc::clone(&s2);
        async move {
            s.notify_one();
            tokio::time::sleep(Duration::from_millis(400)).await;
            Ok(())
        }
    });
    let h = tokio::spawn(w.run(cancel.clone()));
    started.notified().await;
    cancel.cancel();
    h.await.unwrap();
    assert_eq!(
        get_job(&db.pool, id).await.unwrap().unwrap().status,
        JobStatus::Done
    );
    db.drop_db().await;
}

#[tokio::test]
async fn worker_ignores_unregistered_kinds() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("other", json!({})))
        .await
        .unwrap()
        .unwrap();
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool).register("mine", |_c, _p| async { Ok(()) });
    let h = tokio::spawn(w.run(cancel.clone()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    cancel.cancel();
    h.await.unwrap();
    let r = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!((r.status, r.attempts), (JobStatus::Queued, 0));
    db.drop_db().await;
}

#[tokio::test]
async fn schedulers_dedupe_across_instances() {
    let db = TestDb::new().await;
    let s1 = Scheduler::new(db.pool.clone())
        .cron("report", "*/5 * * * *")
        .unwrap();
    let s2 = Scheduler::new(db.pool.clone())
        .cron("report", "*/5 * * * *")
        .unwrap();
    let at = Utc.with_ymd_and_hms(2030, 1, 1, 12, 0, 0).unwrap();
    let (a, b) = tokio::join!(s1.fire("report", at), s2.fire("report", at));
    let got = [a.unwrap(), b.unwrap()].concat();
    assert_eq!(
        got.iter().flatten().count(),
        1,
        "exactly one instance enqueues the tick"
    );
    let next = at + chrono::Duration::minutes(5);
    assert!(s1.fire("report", next).await.unwrap()[0].is_some());
    assert_eq!(count(&db.pool, "kind = 'report'").await, 2);
    let key: String =
        sqlx::query_scalar("SELECT dedupe_key FROM kit_jobs.jobs ORDER BY run_at LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(key, format!("sched:report:{}", at.timestamp_millis()));
    db.drop_db().await;
}

#[tokio::test]
async fn running_schedulers_never_double_enqueue() {
    let db = TestDb::new().await;
    let cancel = CancellationToken::new();
    let mut handles = Vec::new();
    for _ in 0..2 {
        let s = Scheduler::new(db.pool.clone())
            .every("tick", Duration::from_millis(100))
            .unwrap();
        handles.push(tokio::spawn(s.run(cancel.clone())));
    }
    tokio::time::sleep(Duration::from_millis(1100)).await;
    cancel.cancel();
    for h in handles {
        h.await.unwrap();
    }
    let total = count(&db.pool, "kind = 'tick'").await;
    let distinct: i64 = sqlx::query_scalar("SELECT count(DISTINCT run_at) FROM kit_jobs.jobs")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(total >= 5, "expected several ticks, got {total}");
    assert_eq!(
        total, distinct,
        "each scheduled instant has exactly one job"
    );
    db.drop_db().await;
}

#[tokio::test]
async fn scheduler_rejects_bad_input() {
    let db = TestDb::new().await;
    assert!(
        Scheduler::new(db.pool.clone())
            .cron("x", "not a cron")
            .is_err()
    );
    assert!(
        Scheduler::new(db.pool.clone())
            .every("x", Duration::ZERO)
            .is_err()
    );
    assert!(
        Scheduler::new(db.pool.clone())
            .cron("x", "0 0 3 * * *")
            .is_ok()
    );
    db.drop_db().await;
}

#[tokio::test]
async fn archive_moves_old_done_jobs_only() {
    let db = TestDb::new().await;
    let old = enqueue(&db.pool, Job::new("k", json!({})).dedupe_key("old"))
        .await
        .unwrap()
        .unwrap();
    let fresh = enqueue(&db.pool, Job::new("k", json!({})))
        .await
        .unwrap()
        .unwrap();
    let pending = enqueue(&db.pool, Job::new("k", json!({})))
        .await
        .unwrap()
        .unwrap();
    sqlx::query("UPDATE kit_jobs.jobs SET status='done', updated_at = now() - interval '40 days' WHERE id=$1")
        .bind(old)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE kit_jobs.jobs SET status='done' WHERE id=$1")
        .bind(fresh)
        .execute(&db.pool)
        .await
        .unwrap();
    let moved = archive_done(&db.pool, Duration::from_secs(30 * 86400))
        .await
        .unwrap();
    assert_eq!(moved, 1);
    assert!(get_job(&db.pool, old).await.unwrap().is_none());
    assert!(get_job(&db.pool, fresh).await.unwrap().is_some());
    assert!(get_job(&db.pool, pending).await.unwrap().is_some());
    let archived: i64 =
        sqlx::query_scalar("SELECT count(*) FROM kit_jobs.jobs_archive WHERE id=$1")
            .bind(old)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(archived, 1);
    db.drop_db().await;
}

#[tokio::test]
async fn a_handler_that_lost_its_lease_is_stopped() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("slow", json!({})))
        .await
        .unwrap()
        .unwrap();
    let finished = Arc::new(Mutex::new(false));
    let f2 = Arc::clone(&finished);
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool)
        .lease(Duration::from_millis(300))
        .reap_interval(Duration::from_secs(60))
        .register("slow", move |_c, _p| {
            let f = Arc::clone(&f2);
            async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                *f.lock().unwrap() = true;
                Ok(())
            }
        });
    let h = tokio::spawn(w.run(cancel.clone()));
    let pool = db.pool.clone();
    wait_for("running", || async {
        get_job(&pool, id).await.unwrap().unwrap().status == JobStatus::Running
    })
    .await;
    // Another worker reclaimed it and is on attempt 2.
    sqlx::query(
        "UPDATE kit_jobs.jobs SET attempts = 2, locked_until = now() + interval '1 hour'
          WHERE id = $1",
    )
    .bind(id)
    .execute(&db.pool)
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert!(!*finished.lock().unwrap(), "the stale copy kept running");
    let job = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!((job.status, job.attempts), (JobStatus::Running, 2));
    cancel.cancel();
    h.await.unwrap();
    db.drop_db().await;
}

#[tokio::test]
async fn a_huge_error_is_cut_and_a_zero_lease_does_not_panic() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("k", json!({})).max_attempts(1))
        .await
        .unwrap()
        .unwrap();
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool)
        .lease(Duration::ZERO)
        .register("k", |_c, _p| async {
            Err(JobError::fatal("\u{e9}".repeat(1_000_000)))
        });
    let h = tokio::spawn(w.run(cancel.clone()));
    let pool = db.pool.clone();
    wait_for("dead", || async {
        get_job(&pool, id).await.unwrap().unwrap().status == JobStatus::Dead
    })
    .await;
    cancel.cancel();
    h.await.unwrap();
    let len: i32 = sqlx::query_scalar("SELECT char_length(last_error) FROM kit_jobs.jobs")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(len, 4_000);
    db.drop_db().await;
}

#[tokio::test]
async fn two_tasks_of_one_kind_both_get_their_tick() {
    let db = TestDb::new().await;
    let make = || {
        Scheduler::new(db.pool.clone())
            .cron_with("report", "0 * * * *", json!({"of": "sales"}))
            .unwrap()
            .cron_with("report", "0 * * * *", json!({"of": "stock"}))
            .unwrap()
    };
    let at = Utc.with_ymd_and_hms(2030, 1, 1, 12, 0, 0).unwrap();
    assert_eq!(
        make()
            .fire("report", at)
            .await
            .unwrap()
            .iter()
            .flatten()
            .count(),
        2
    );
    assert_eq!(
        make()
            .fire("report", at)
            .await
            .unwrap()
            .iter()
            .flatten()
            .count(),
        0
    );
    db.drop_db().await;
}

#[tokio::test]
async fn archiving_works_through_more_than_one_batch() {
    let db = TestDb::new().await;
    sqlx::query(
        "INSERT INTO kit_jobs.jobs (id, kind, status, updated_at)
         SELECT gen_random_uuid(), 'k', 'done', now() - interval '40 days'
           FROM generate_series(1, 2500)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let moved = archive_done(&db.pool, Duration::from_secs(30 * 86400))
        .await
        .unwrap();
    assert_eq!(moved, 2500);
    assert_eq!(count(&db.pool, "true").await, 0);
    db.drop_db().await;
}
