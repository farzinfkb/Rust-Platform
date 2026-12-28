//! Which job goes first, and jobs that are put off or remember how far they got.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{TestDb, count, fast_worker, wait_for};
use kit_jobs::{
    Backoff, CancellationToken, Job, JobCtx, JobError, JobStatus, Worker, archive_done,
    discard_dead, enqueue, enqueue_many, get_job, hand_over, reap_expired, requeue_dead, run_next,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// Runs `worker` until `done` holds.
async fn run_until<F, Fut>(worker: Worker, what: &str, done: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let cancel = CancellationToken::new();
    let running = tokio::spawn(worker.run(cancel.clone()));
    wait_for(what, done).await;
    cancel.cancel();
    running.await.unwrap();
}

/// The first attempt of a new job, as a worker would start it.
async fn started(db: &TestDb, job: Job) -> JobCtx {
    let kind = "k".to_owned();
    let id = enqueue(&db.pool, job).await.unwrap().unwrap();
    set(
        db,
        id,
        "status = 'running', attempts = 1, locked_until = now() + interval '1 minute'",
    )
    .await;
    JobCtx {
        id,
        queue: "default".into(),
        kind,
        attempt: 1,
        max_attempts: 5,
        pool: db.pool.clone(),
        shutdown: CancellationToken::new(),
    }
}

async fn set(db: &TestDb, id: Uuid, change: &str) {
    let sql = format!("UPDATE kit_jobs.jobs SET {change} WHERE id = $1");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .execute(&db.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_lowest_priority_that_is_due_goes_first() {
    let db = TestDb::new().await;
    let job = |name: &str| Job::new("k", json!(name));
    let hour = Duration::from_secs(3600);
    enqueue(&db.pool, job("default")).await.unwrap();
    enqueue(&db.pool, job("last").priority(i16::MAX))
        .await
        .unwrap();
    let many = [
        job("later").priority(1).delay(hour),
        job("fifth").priority(5),
        job("second").priority(2),
        job("other queue").priority(1).queue("other"),
        job("first").priority(i16::MIN),
    ];
    assert_eq!(enqueue_many(&db.pool, &many).await.unwrap(), 5);
    // Within a priority the one due first, however late it was enqueued.
    let early = chrono::Utc::now() - chrono::Duration::hours(1);
    let early = job("second, due earlier").priority(2).run_at(early);
    enqueue(&db.pool, early).await.unwrap();

    let order = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&order);
    let w = fast_worker(&db.pool)
        .concurrency(1)
        .register("k", move |_, p: Value| {
            seen.lock().unwrap().push(p.as_str().unwrap().to_owned());
            async { Ok(()) }
        });
    run_until(w, "six jobs", || async {
        count(&db.pool, "status = 'done'").await == 6
    })
    .await;
    let want = [
        "first",
        "second, due earlier",
        "second",
        "fifth",
        "default",
        "last",
    ];
    assert_eq!(*order.lock().unwrap(), want);
    db.drop_db().await;
}

#[tokio::test]
async fn a_claim_takes_no_more_than_there_is_room_for_over_all_priorities() {
    let db = TestDb::new().await;
    let jobs: Vec<Job> = (0..12)
        .map(|n| Job::new("k", json!({})).priority(n % 3))
        .collect();
    enqueue_many(&db.pool, &jobs).await.unwrap();
    let w = fast_worker(&db.pool)
        .concurrency(5)
        .register("k", |ctx, _| async move {
            ctx.shutdown.cancelled().await;
            Ok(())
        });
    let cancel = CancellationToken::new();
    let running = tokio::spawn(w.run(cancel.clone()));
    wait_for("a full worker", || async {
        count(&db.pool, "status = 'running'").await >= 5
    })
    .await;
    assert_eq!(
        count(&db.pool, "status = 'running' AND priority = 0").await,
        4
    );
    assert_eq!(
        count(&db.pool, "status = 'running' AND priority = 1").await,
        1
    );
    assert_eq!(count(&db.pool, "status = 'queued'").await, 7);
    cancel.cancel();
    running.await.unwrap();
    db.drop_db().await;
}

#[tokio::test]
async fn workers_beside_each_other_do_not_take_each_others_places() {
    let db = TestDb::new().await;
    for _ in 0..3 {
        enqueue(&db.pool, Job::new("slow", json!({})))
            .await
            .unwrap();
    }
    enqueue(&db.pool, Job::new("mail", json!({})).queue("mail"))
        .await
        .unwrap();
    let slow = fast_worker(&db.pool)
        .concurrency(1)
        .register("slow", |ctx, _| async move {
            ctx.shutdown.cancelled().await;
            Ok(())
        });
    let mail = fast_worker(&db.pool)
        .queues(["mail"])
        .register("mail", |_, _| async { Ok(()) });
    let cancel = CancellationToken::new();
    let running = tokio::spawn({
        let cancel = cancel.clone();
        async move { tokio::join!(slow.run(cancel.clone()), mail.run(cancel)) }
    });
    wait_for("the mail", || async {
        count(&db.pool, "kind = 'mail' AND status = 'done'").await == 1
    })
    .await;
    wait_for("a slow job", || async {
        count(&db.pool, "status = 'running'").await == 1
    })
    .await;
    assert_eq!(
        count(&db.pool, "kind = 'slow' AND status = 'queued'").await,
        2
    );
    cancel.cancel();
    running.await.unwrap();
    db.drop_db().await;
}

#[tokio::test]
async fn a_job_that_is_put_off_spends_no_attempt() {
    let db = TestDb::new().await;
    let job = Job::new("k", json!({})).max_attempts(1).dedupe_key("one");
    let id = enqueue(&db.pool, job).await.unwrap().unwrap();
    let w = fast_worker(&db.pool).register("k", |ctx, _| async move {
        if ctx.attempt < 4 {
            // The later call counts.
            assert!(ctx.put_off(Duration::from_secs(3600)).await?);
            assert!(ctx.put_off(Duration::from_millis(20)).await?);
        }
        Ok(())
    });
    run_until(w, "the job", || async {
        count(&db.pool, "status = 'done'").await == 1
    })
    .await;
    let job = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!((job.attempts, job.max_attempts), (4, 4));
    assert_eq!(
        count(&db.pool, "put_offs = 3 AND put_off_until IS NULL").await,
        1
    );
    db.drop_db().await;
}

#[tokio::test]
async fn a_job_waits_as_long_as_it_was_put_off() {
    let db = TestDb::new().await;
    enqueue(&db.pool, Job::new("k", json!({}))).await.unwrap();
    let w = fast_worker(&db.pool).register("k", |ctx, _| async move {
        ctx.put_off(Duration::from_secs(300)).await?;
        Ok(())
    });
    run_until(w, "the attempt", || async {
        count(&db.pool, "put_offs = 1").await == 1
    })
    .await;
    let waits = "status = 'queued' AND locked_until IS NULL AND last_error IS NULL
                 AND run_at BETWEEN now() + interval '4 minutes' AND now() + interval '5 minutes'";
    assert_eq!(count(&db.pool, waits).await, 1);
    db.drop_db().await;
}

#[tokio::test]
async fn an_attempt_that_fails_or_dies_after_putting_off_counts_as_that() {
    let db = TestDb::new().await;
    let job = || Job::new("k", json!({})).max_attempts(2);
    let hour = Duration::from_secs(3600);
    // Its process dies.
    let dead = started(&db, job()).await;
    assert!(dead.put_off(hour).await.unwrap());
    set(&db, dead.id, "locked_until = now() - interval '1 second'").await;
    assert_eq!(reap_expired(&db.pool).await.unwrap(), 1);
    // The next attempt ends well, and what the first one asked for is forgotten.
    let w = fast_worker(&db.pool).register("k", |_, _| async { Ok(()) });
    run_until(w, "the job", || async {
        count(&db.pool, "status = 'done'").await == 1
    })
    .await;

    let id = enqueue(&db.pool, job()).await.unwrap().unwrap();
    let w = fast_worker(&db.pool).register("k", move |ctx, _| async move {
        ctx.put_off(hour).await?;
        Err(JobError::retry("no"))
    });
    run_until(w, "the failures", || async {
        count(&db.pool, "status = 'dead'").await == 1
    })
    .await;
    let job = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!((job.attempts, job.max_attempts), (2, 2));
    db.drop_db().await;
}

#[tokio::test]
async fn putting_off_does_not_lengthen_the_backoff() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("k", json!({})))
        .await
        .unwrap()
        .unwrap();
    // Ten attempts that were put off: the eleventh is the first to fail.
    set(&db, id, "attempts = 10, max_attempts = 15, put_offs = 10").await;
    let w = fast_worker(&db.pool)
        .backoff(Backoff {
            base: Duration::from_secs(60),
            max: Duration::from_secs(86_400),
        })
        .register("k", |_, _| async { Err(JobError::retry("no")) });
    run_until(w, "a failure", || async {
        count(&db.pool, "status = 'failed'").await == 1
    })
    .await;
    assert_eq!(
        count(&db.pool, "run_at < now() + interval '61 seconds'").await,
        1
    );
    db.drop_db().await;
}

#[tokio::test]
async fn a_job_that_is_handed_over_is_not_put_off_too() {
    let db = TestDb::new().await;
    for put_off_first in [true, false] {
        let job =
            move |part: i32| Job::new("k", json!(part)).dedupe_key(format!("{put_off_first}"));
        enqueue(&db.pool, job(1)).await.unwrap();
        let w = fast_worker(&db.pool).register("k", move |ctx, part: Value| async move {
            if part == 1 {
                assert_eq!(
                    put_off_first,
                    put_off_first && ctx.put_off(Duration::ZERO).await?
                );
                assert!(hand_over(&ctx, job(2)).await?);
                assert!(!ctx.put_off(Duration::ZERO).await?);
            }
            Ok(())
        });
        let done = if put_off_first { 2 } else { 4 };
        run_until(w, "both", || async {
            count(&db.pool, "status = 'done'").await == done
        })
        .await;
    }
    assert_eq!(count(&db.pool, "attempts = 1 AND put_offs = 0").await, 4);
    db.drop_db().await;
}

#[tokio::test]
async fn a_job_that_was_put_off_is_woken_and_requeued_like_others() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("k", json!({})).max_attempts(1))
        .await
        .unwrap()
        .unwrap();
    let w = fast_worker(&db.pool).register("k", |ctx, _| async move {
        match ctx.attempt {
            1 => {
                ctx.put_off(Duration::from_secs(3600)).await?;
                Ok(())
            }
            2 => Err(JobError::retry("no")),
            _ => Ok(()),
        }
    });
    let cancel = CancellationToken::new();
    let running = tokio::spawn(w.run(cancel.clone()));
    wait_for("the first attempt", || async {
        count(&db.pool, "put_offs = 1").await == 1
    })
    .await;
    assert!(run_next(&db.pool, "k").await.unwrap());
    wait_for("the second", || async {
        count(&db.pool, "status = 'dead'").await == 1
    })
    .await;
    assert!(requeue_dead(&db.pool, id, 1).await.unwrap());
    wait_for("the third", || async {
        count(&db.pool, "status = 'done'").await == 1
    })
    .await;
    assert_eq!(
        count(
            &db.pool,
            "attempts = 3 AND max_attempts = 3 AND put_offs = 1"
        )
        .await,
        1
    );
    cancel.cancel();
    running.await.unwrap();
    db.drop_db().await;
}

#[tokio::test]
async fn calls_at_the_same_time_wake_a_job_each() {
    let db = TestDb::new().await;
    for priority in [1, 2] {
        let job = Job::new("k", json!({}))
            .priority(priority)
            .delay(Duration::from_secs(3600));
        enqueue(&db.pool, job).await.unwrap();
    }
    let mut first = db.pool.begin().await.unwrap();
    assert!(run_next(&mut *first, "k").await.unwrap());
    assert!(
        run_next(&db.pool, "k").await.unwrap(),
        "the first call holds only its own job"
    );
    assert!(!run_next(&db.pool, "k").await.unwrap());
    first.commit().await.unwrap();
    assert_eq!(count(&db.pool, "run_at <= now()").await, 2);
    db.drop_db().await;
}

#[tokio::test]
async fn a_job_woken_since_the_transaction_began_is_not_woken_again() {
    let db = TestDb::new().await;
    for hours in [1, 2] {
        let job = Job::new("k", json!({})).delay(Duration::from_secs(hours * 3600));
        enqueue(&db.pool, job).await.unwrap();
    }
    let mut tx = db.pool.begin().await.unwrap();
    // The transaction has its time from here.
    sqlx::query("SELECT now()").execute(&mut *tx).await.unwrap();
    assert!(run_next(&db.pool, "k").await.unwrap());
    assert!(run_next(&mut *tx, "k").await.unwrap());
    tx.commit().await.unwrap();
    assert_eq!(count(&db.pool, "run_at <= now()").await, 2);
    db.drop_db().await;
}

#[tokio::test]
async fn many_workers_run_each_job_of_every_priority_once() {
    let db = TestDb::new().await;
    let jobs: Vec<Job> = (0..300)
        .map(|n| Job::new("k", json!({})).priority(n % 5))
        .collect();
    enqueue_many(&db.pool, &jobs).await.unwrap();
    let runs = Arc::new(Mutex::new(0));
    let cancel = CancellationToken::new();
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let runs = Arc::clone(&runs);
            let w = fast_worker(&db.pool)
                .concurrency(8)
                .register("k", move |_, _| {
                    *runs.lock().unwrap() += 1;
                    async { Ok(()) }
                });
            tokio::spawn(w.run(cancel.clone()))
        })
        .collect();
    wait_for("all jobs", || async {
        count(&db.pool, "status = 'done'").await == 300
    })
    .await;
    cancel.cancel();
    for w in workers {
        w.await.unwrap();
    }
    assert_eq!(*runs.lock().unwrap(), 300);
    assert_eq!(count(&db.pool, "attempts = 1").await, 300);
    db.drop_db().await;
}

#[tokio::test]
async fn a_state_is_there_for_the_next_attempt() {
    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Sent {
        id: Option<String>,
    }
    let db = TestDb::new().await;
    enqueue(&db.pool, Job::new("send", json!({})))
        .await
        .unwrap();
    let sent = Arc::new(Mutex::new(0));
    let sends = Arc::clone(&sent);
    let w = fast_worker(&db.pool).register("send", move |ctx, _| {
        let sends = Arc::clone(&sends);
        async move {
            match ctx.state::<Sent>().await? {
                None => ctx.save_state(&Sent { id: None }).await?,
                Some(Sent { id: Some(id) }) if id == "m1" => return Ok(()),
                Some(other) => return Err(JobError::fatal(format!("{other:?}"))),
            }
            *sends.lock().unwrap() += 1;
            ctx.save_state(&Sent {
                id: Some("m1".into()),
            })
            .await?;
            Err(JobError::retry("the process stumbles after the send"))
        }
    });
    run_until(w, "the job", || async {
        count(&db.pool, "status = 'done'").await == 1
    })
    .await;
    assert_eq!(*sent.lock().unwrap(), 1);
    assert_eq!(count(&db.pool, "attempts = 2").await, 1);
    db.drop_db().await;
}

#[tokio::test]
async fn an_attempt_that_lost_its_job_changes_nothing() {
    let db = TestDb::new().await;
    let first = started(&db, Job::new("k", json!({}))).await;
    first.save_state(&json!("first")).await.unwrap();
    assert_eq!(
        first.state::<String>().await.unwrap().as_deref(),
        Some("first")
    );
    assert!(first.state::<i32>().await.is_err(), "of another type");
    set(&db, first.id, "attempts = 2").await;
    assert!(!first.put_off(Duration::ZERO).await.unwrap());
    assert!(first.save_state(&json!("late")).await.is_err());
    assert!(first.state::<String>().await.is_err());
    let unchanged = r#"state = '"first"' AND put_off_until IS NULL"#;
    assert_eq!(count(&db.pool, unchanged).await, 1);
    db.drop_db().await;
}

#[tokio::test]
async fn an_archived_job_keeps_its_priority_and_state() {
    let db = TestDb::new().await;
    let change = |status: &str| {
        format!(
            "status = '{status}', priority = 7, state = '[1]', put_offs = 3, updated_at = now() - interval '1 day'"
        )
    };
    let done = enqueue(&db.pool, Job::new("k", json!({})))
        .await
        .unwrap()
        .unwrap();
    set(&db, done, &change("done")).await;
    let dead = enqueue(&db.pool, Job::new("k", json!({})))
        .await
        .unwrap()
        .unwrap();
    set(&db, dead, &change("dead")).await;
    assert_eq!(
        archive_done(&db.pool, Duration::from_secs(60))
            .await
            .unwrap(),
        1
    );
    assert!(discard_dead(&db.pool, dead).await.unwrap());
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM kit_jobs.jobs_archive WHERE priority = 7 AND state = '[1]' AND put_offs = 3",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(kept, 2);
    db.drop_db().await;
}

#[tokio::test]
async fn the_fourth_migration_keeps_the_jobs_that_wait() {
    let db = TestDb::new().await;
    // As the third migration left it, with a job.
    sqlx::raw_sql(
        "ALTER TABLE kit_jobs.jobs DROP priority, DROP state, DROP put_off_until, DROP put_offs;
         ALTER TABLE kit_jobs.jobs_archive DROP priority, DROP state, DROP put_offs;
         CREATE INDEX jobs_due_idx ON kit_jobs.jobs (run_at, id, queue, kind)
          WHERE status IN ('queued', 'failed');
         INSERT INTO kit_jobs.jobs (id, kind) VALUES (gen_random_uuid(), 'k')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    kit_jobs::migrate(&db.pool).await.unwrap();
    assert_eq!(count(&db.pool, "priority = 100 AND put_offs = 0").await, 1);
    let indexes = async || -> (bool, bool, bool) {
        sqlx::query_as(
            "SELECT to_regclass('kit_jobs.jobs_claim_idx') IS NOT NULL,
                    to_regclass('kit_jobs.jobs_due_idx') IS NOT NULL,
                    to_regclass('kit_jobs.jobs_next_idx') IS NOT NULL",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap()
    };
    assert_eq!(indexes().await, (false, false, true));
    // An earlier version that starts beside this one misses its index and builds the old ones.
    for sql in [kit_jobs::MIGRATION_SQL, kit_jobs::MIGRATION_2_SQL] {
        sqlx::raw_sql(sql).execute(&db.pool).await.unwrap();
    }
    assert!(indexes().await.1);
    kit_jobs::migrate(&db.pool).await.unwrap();
    assert_eq!(indexes().await, (false, false, true));
    // What a failed `CREATE INDEX CONCURRENTLY` leaves is built again.
    let valid = "indexrelid = 'kit_jobs.jobs_next_idx'::regclass";
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "UPDATE pg_index SET indisvalid = false WHERE {valid}"
    )))
    .execute(&db.pool)
    .await
    .unwrap();
    kit_jobs::migrate(&db.pool).await.unwrap();
    let valid: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT indisvalid FROM pg_index WHERE {valid}"
    )))
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(valid);
    let w = fast_worker(&db.pool).register("k", |_, _| async { Ok(()) });
    run_until(w, "the job", || async {
        count(&db.pool, "status = 'done'").await == 1
    })
    .await;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM kit_jobs.jobs")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        get_job(&db.pool, id).await.unwrap().unwrap().status,
        JobStatus::Done
    );
    db.drop_db().await;
}
