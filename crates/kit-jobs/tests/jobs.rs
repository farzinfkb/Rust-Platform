//! The queue against a real database: claims, retries, leases and archiving.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{TimeZone, Utc};
use common::{TestDb, count, fast_worker, wait_for};
use kit_jobs::{
    Backoff, CancellationToken, Job, JobCtx, JobError, JobStatus, Worker, archive_done,
    discard_dead, enqueue, enqueue_many, get_job, hand_over, reap_expired, requeue_dead,
    requeue_dead_key,
};
use serde_json::json;
use uuid::Uuid;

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
async fn a_huge_error_is_cut() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("k", json!({})).max_attempts(1))
        .await
        .unwrap()
        .unwrap();
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool).register("k", |_c, _p| async {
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
async fn a_zero_lease_does_not_panic() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("k", json!({})).max_attempts(1))
        .await
        .unwrap()
        .unwrap();
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool)
        .lease(Duration::ZERO)
        .register("k", |_c, _p| async { Ok(()) });
    let h = tokio::spawn(w.run(cancel.clone()));
    let pool = db.pool.clone();
    // On a busy machine so short a lease may end before the outcome is stored: dead is fine, too.
    wait_for("an end", || async {
        let status = get_job(&pool, id).await.unwrap().unwrap().status;
        matches!(status, JobStatus::Done | JobStatus::Dead)
    })
    .await;
    cancel.cancel();
    h.await.expect("no panic");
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

#[tokio::test]
async fn a_nul_byte_in_an_error_keeps_the_backoff_and_the_fatal_mark() {
    let db = TestDb::new().await;
    let retry = enqueue(&db.pool, Job::new("retry", json!({})))
        .await
        .unwrap()
        .unwrap();
    let fatal = enqueue(&db.pool, Job::new("fatal", json!({})))
        .await
        .unwrap()
        .unwrap();
    let cancel = CancellationToken::new();
    let w = Worker::new(db.pool.clone())
        .poll_interval(Duration::from_millis(20))
        .backoff(Backoff {
            base: Duration::from_secs(600),
            max: Duration::from_secs(600),
        })
        .register("retry", |_c, _p| async { Err(JobError::retry("a\0b")) })
        .register("fatal", |_c, _p| async { Err(JobError::fatal("a\0b")) });
    let h = tokio::spawn(w.run(cancel.clone()));
    let pool = db.pool.clone();
    wait_for("both outcomes", || async {
        get_job(&pool, retry).await.unwrap().unwrap().status == JobStatus::Failed
            && get_job(&pool, fatal).await.unwrap().unwrap().status == JobStatus::Dead
    })
    .await;
    cancel.cancel();
    h.await.unwrap();
    let rec = get_job(&db.pool, retry).await.unwrap().unwrap();
    assert!(rec.last_error.unwrap().contains("a\u{fffd}b"));
    assert!(rec.run_at > Utc::now() + chrono::Duration::seconds(60));
    db.drop_db().await;
}

#[tokio::test]
async fn a_dead_job_holds_its_key_until_requeued_or_discarded() {
    let db = TestDb::new().await;
    let job = || {
        Job::new("k", json!({"n": 1}))
            .max_attempts(3)
            .dedupe_key("x")
    };
    let id = enqueue(&db.pool, job()).await.unwrap().unwrap();
    // Only dead jobs are touched.
    assert!(!requeue_dead(&db.pool, id, 3).await.unwrap());
    assert!(!discard_dead(&db.pool, id).await.unwrap());
    let kill = async || {
        sqlx::query("UPDATE kit_jobs.jobs SET status = 'dead', attempts = max_attempts")
            .execute(&db.pool)
            .await
            .unwrap();
    };
    kill().await;
    assert!(enqueue(&db.pool, job()).await.unwrap().is_none());

    assert!(requeue_dead(&db.pool, id, 2).await.unwrap());
    let rec = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!(rec.status, JobStatus::Queued);
    // The count goes on, so a worker that lost the lease of attempt 3 stays recognisable.
    assert_eq!((rec.attempts, rec.max_attempts), (3, 5));
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool).register("k", |_c, _p| async { Ok(()) });
    let h = tokio::spawn(w.run(cancel.clone()));
    let pool = db.pool.clone();
    wait_for("requeued job done", || async {
        get_job(&pool, id).await.unwrap().unwrap().status == JobStatus::Done
    })
    .await;
    cancel.cancel();
    h.await.unwrap();

    kill().await;
    // Works inside the caller's transaction too.
    let mut tx = db.pool.begin().await.unwrap();
    assert!(discard_dead(&mut *tx, id).await.unwrap());
    assert!(enqueue(&mut *tx, job()).await.unwrap().is_some());
    tx.commit().await.unwrap();
    let archived: (String, Option<String>) =
        sqlx::query_as("SELECT status, dedupe_key FROM kit_jobs.jobs_archive WHERE id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(archived, ("dead".to_owned(), Some("x".to_owned())));
    db.drop_db().await;
}

#[tokio::test]
async fn many_jobs_are_enqueued_like_single_ones() {
    let db = TestDb::new().await;
    assert_eq!(enqueue_many(&db.pool, &[]).await.unwrap(), 0);
    enqueue(&db.pool, Job::new("k", json!(0)).dedupe_key("taken"))
        .await
        .unwrap();
    let at = Utc.with_ymd_and_hms(2031, 1, 2, 3, 4, 5).unwrap();
    let jobs = [
        Job::new("plain", json!({"n": [1, 2]})),
        Job::new("k", json!(1)).dedupe_key("taken"),
        Job::new("k", json!(2)).dedupe_key("twice"),
        Job::new("k", json!(3)).dedupe_key("twice"),
        Job::new("at", json!(4)).run_at(at).max_attempts(7),
        Job::new("later", json!(5)).delay(Duration::from_secs(3600)),
    ];
    // Part of the caller's transaction, like `enqueue`.
    let mut tx = db.pool.begin().await.unwrap();
    assert_eq!(enqueue_many(&mut *tx, &jobs).await.unwrap(), 4);
    tx.rollback().await.unwrap();
    assert_eq!(count(&db.pool, "true").await, 1);

    assert_eq!(enqueue_many(&db.pool, &jobs).await.unwrap(), 4);
    for filter in [
        "kind = 'plain' AND payload = '{\"n\": [1, 2]}' AND run_at = created_at
             AND dedupe_key IS NULL AND status = 'queued'",
        "dedupe_key = 'taken' AND payload = '0'",
        "dedupe_key = 'twice'",
        "kind = 'at' AND max_attempts = 7 AND run_at = '2031-01-02 03:04:05Z'",
        "kind = 'later' AND run_at = created_at + interval '1 hour'",
    ] {
        assert_eq!(count(&db.pool, filter).await, 1, "{filter}");
    }
    db.drop_db().await;
}

#[tokio::test]
async fn batches_with_the_same_keys_in_another_order_do_not_deadlock() {
    let db = TestDb::new().await;
    let keys: Vec<String> = (0..200).map(|n| format!("k{n:03}")).collect();
    let batch = |keys: Vec<String>| -> Vec<Job> {
        keys.into_iter()
            .map(|k| Job::new("t", json!({})).dedupe_key(k))
            .collect()
    };
    let up = batch(keys.clone());
    let down = batch(keys.into_iter().rev().collect());
    for _ in 0..10 {
        let (a, b) = tokio::join!(enqueue_many(&db.pool, &up), enqueue_many(&db.pool, &down));
        assert_eq!(a.unwrap() + b.unwrap(), 200);
        sqlx::query("DELETE FROM kit_jobs.jobs")
            .execute(&db.pool)
            .await
            .unwrap();
    }
    // Of two jobs with one key the earlier one is kept.
    let twice = [
        Job::new("first", json!({})).dedupe_key("same"),
        Job::new("second", json!({})).dedupe_key("same"),
    ];
    assert_eq!(enqueue_many(&db.pool, &twice).await.unwrap(), 1);
    let kind: String = sqlx::query_scalar("SELECT kind FROM kit_jobs.jobs")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(kind, "first");
    db.drop_db().await;
}

#[tokio::test]
async fn many_expired_leases_are_reclaimed_and_a_locked_one_is_left() {
    let db = TestDb::new().await;
    sqlx::query(
        "INSERT INTO kit_jobs.jobs (id, kind, status, attempts, locked_until)
         SELECT gen_random_uuid(), 'k', 'running', 1, now() - interval '1 s' FROM generate_series(1, 2101)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    // Another worker is at one of them.
    let mut other = db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM kit_jobs.jobs LIMIT 1 FOR UPDATE")
        .execute(&mut *other)
        .await
        .unwrap();
    let reclaimed = tokio::time::timeout(Duration::from_secs(20), reap_expired(&db.pool));
    assert_eq!(reclaimed.await.unwrap().unwrap(), 2100);
    other.rollback().await.unwrap();
    assert_eq!(reap_expired(&db.pool).await.unwrap(), 1);
    db.drop_db().await;
}

#[tokio::test]
async fn the_stored_error_of_a_failed_statement_holds_no_value() {
    let db = TestDb::new().await;
    let failed = sqlx::query("SELECT $1::text::int").bind("hunter2");
    let error = JobError::from(failed.execute(&db.pool).await.unwrap_err());
    assert_eq!(error.to_string(), "database error 22P02");
    // Nor when an error of the caller wraps it.
    let failed = sqlx::query("SELECT $1::text::int").bind("hunter2");
    let wrapped = kit_db::Error::from(failed.execute(&db.pool).await.unwrap_err());
    assert!(wrapped.to_string().contains("hunter2"));
    assert_eq!(JobError::from(wrapped).to_string(), "database error 22P02");
    // Nor when the value arrives and does not fit its type.
    let text = || sqlx::query_scalar::<_, sqlx::types::Json<u8>>("SELECT '\"hunter2\"'::jsonb");
    let misfit = text().fetch_one(&db.pool).await.unwrap_err();
    assert!(misfit.to_string().contains("hunter2"));
    assert!(!JobError::from(misfit).to_string().contains("hunter2"));
    let wrapped = kit_db::Error::from(text().fetch_one(&db.pool).await.unwrap_err());
    assert!(!JobError::from(wrapped).to_string().contains("hunter2"));
    db.drop_db().await;
}

#[tokio::test]
async fn only_the_first_waiting_job_of_the_kind_is_made_due() {
    let db = TestDb::new().await;
    let hour = Duration::from_secs(3600);
    let mut ids = Vec::new();
    for (kind, delay) in [("other", hour), ("encode", hour * 3), ("encode", hour * 2)] {
        let job = Job::new(kind, json!({})).delay(delay);
        ids.push(kit_jobs::enqueue(&db.pool, job).await.unwrap().unwrap());
    }
    assert!(kit_jobs::run_next(&db.pool, "encode").await.unwrap());
    let due: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM kit_jobs.jobs WHERE run_at <= now()")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(due, [ids[2]]);
    // A failed job waits for its backoff.
    sqlx::query("UPDATE kit_jobs.jobs SET status = 'failed' WHERE id = $1")
        .bind(ids[1])
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(!kit_jobs::run_next(&db.pool, "encode").await.unwrap());
    db.drop_db().await;
}

#[tokio::test]
async fn migrating_again_does_not_lock_the_table_and_completes_an_older_schema() {
    let db = TestDb::new().await;
    let mut busy = db.pool.begin().await.unwrap();
    // Conflicts with an index build and with a change of the settings.
    sqlx::query("LOCK TABLE kit_jobs.jobs IN SHARE UPDATE EXCLUSIVE MODE")
        .execute(&mut *busy)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), kit_jobs::migrate(&db.pool))
        .await
        .expect("waits for no lock")
        .unwrap();
    busy.rollback().await.unwrap();

    // As the second migration left it.
    sqlx::raw_sql(
        "ALTER TABLE kit_jobs.jobs RESET (autovacuum_vacuum_scale_factor, autovacuum_vacuum_threshold)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::raw_sql(kit_jobs::MIGRATION_SQL)
        .execute(&db.pool)
        .await
        .unwrap();
    kit_jobs::migrate(&db.pool).await.unwrap();
    let (old_index, options): (bool, i32) = sqlx::query_as(
        "SELECT to_regclass('kit_jobs.jobs_claim_idx') IS NOT NULL,
                (SELECT cardinality(reloptions) FROM pg_class WHERE oid = 'kit_jobs.jobs'::regclass)",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!((old_index, options), (false, 2));
    db.drop_db().await;
}

#[tokio::test]
async fn a_job_hands_the_rest_over_to_a_successor_with_its_key() {
    let db = TestDb::new().await;
    let job = |part: i32| Job::new("send", json!({ "part": part })).dedupe_key("send:1");
    let first = enqueue(&db.pool, job(1)).await.unwrap().unwrap();
    let ctx = |attempt: i32| JobCtx {
        id: first,
        queue: "default".into(),
        kind: "send".into(),
        attempt,
        max_attempts: 20,
        pool: db.pool.clone(),
        shutdown: CancellationToken::new(),
    };
    assert!(!hand_over(&ctx(1), job(2)).await.unwrap(), "not running");

    // A second worker has it since the lease of the first expired.
    sqlx::query(
        "UPDATE kit_jobs.jobs SET status = 'running', attempts = 2,
                locked_until = now() - interval '1 second' WHERE id = $1",
    )
    .bind(first)
    .execute(&db.pool)
    .await
    .unwrap();
    assert!(!hand_over(&ctx(1), job(2)).await.unwrap(), "lost");
    let other_key = Job::new("send", json!({})).dedupe_key("send:2");
    assert!(!hand_over(&ctx(2), other_key).await.unwrap());
    assert!(
        !hand_over(&ctx(2), Job::new("send", json!({})))
            .await
            .unwrap()
    );
    assert_eq!(count(&db.pool, "dedupe_key = 'send:1'").await, 1);
    assert_eq!(count(&db.pool, "true").await, 1);

    assert!(hand_over(&ctx(2), job(2)).await.unwrap());
    let waiting = "status = 'queued' AND dedupe_key = 'send:1' AND attempts = 0";
    assert_eq!(count(&db.pool, waiting).await, 1);

    // The process of the first one died: it must not run beside its successor.
    assert_eq!(reap_expired(&db.pool).await.unwrap(), 1);
    let first = get_job(&db.pool, first).await.unwrap().unwrap();
    assert_eq!(first.status, JobStatus::Dead);
}

#[tokio::test]
async fn a_dead_job_is_requeued_by_its_key() {
    let db = TestDb::new().await;
    let job = || Job::new("send", json!({})).dedupe_key("send:1");
    let id = enqueue(&db.pool, job()).await.unwrap().unwrap();
    assert!(
        !requeue_dead_key(&db.pool, "send:1", 3).await.unwrap(),
        "waiting"
    );
    sqlx::query("UPDATE kit_jobs.jobs SET status = 'dead', attempts = 5, max_attempts = 5")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(!requeue_dead_key(&db.pool, "send:2", 3).await.unwrap());
    assert!(requeue_dead_key(&db.pool, "send:1", 3).await.unwrap());
    let job = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!((job.status, job.max_attempts), (JobStatus::Queued, 8));
}
