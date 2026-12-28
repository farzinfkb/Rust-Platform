//! Keys that a job holds only while it waits or runs.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use common::{TestDb, count, fast_worker, wait_for};
use kit_jobs::{
    CancellationToken, Job, JobError, cancel_waiting, enqueue, enqueue_many, reap_expired,
    requeue_dead,
};
use serde_json::json;
use tokio::sync::Semaphore;
use uuid::Uuid;

const HOUR: Duration = Duration::from_secs(3600);

fn job() -> Job {
    Job::new("k", json!({}))
}

async fn set(db: &TestDb, change: &str) {
    let sql = format!("UPDATE kit_jobs.jobs SET {change}");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(&db.pool)
        .await
        .unwrap();
}

async fn add(db: &TestDb, job: Job) -> Option<Uuid> {
    enqueue(&db.pool, job).await.unwrap()
}

#[tokio::test]
async fn an_active_key_is_free_once_the_job_has_ended() {
    let db = TestDb::new().await;
    let keyed = || job().dedupe_while_active("a");
    for (held, status) in [
        (true, "queued"),
        (true, "running"),
        (true, "failed"),
        (false, "done"),
        (false, "dead"),
    ] {
        sqlx::query("DELETE FROM kit_jobs.jobs")
            .execute(&db.pool)
            .await
            .unwrap();
        assert!(add(&db, keyed()).await.is_some());
        set(&db, &format!("status = '{status}'")).await;
        assert_eq!(add(&db, keyed()).await.is_none(), held, "{status}");
        assert_eq!(count(&db.pool, "rerun_at IS NOT NULL").await, 0);
    }
    assert!(add(&db, job().dedupe_while_active("b")).await.is_some());
    db.drop_db().await;
}

#[tokio::test]
async fn a_job_has_the_key_that_was_set_last() {
    let db = TestDb::new().await;
    add(&db, job().dedupe_key("a").coalesce("b")).await.unwrap();
    add(&db, job().coalesce("b").dedupe_key("a")).await.unwrap();
    let again = add(&db, job().coalesce("b").dedupe_key("a")).await;
    assert!(again.is_none(), "a duplicate and no error");
    assert!(
        add(&db, job().dedupe_key("x").dedupe_while_active("b"))
            .await
            .is_none()
    );
    assert_eq!(
        count(&db.pool, "dedupe_key IS NULL OR active_key IS NULL").await,
        2
    );
    db.drop_db().await;
}

#[tokio::test]
async fn what_comes_while_a_job_runs_makes_it_run_once_more() {
    let db = TestDb::new().await;
    let started = Arc::new(AtomicI32::new(0));
    let go = Arc::new(Semaphore::new(0));
    let w = {
        let (started, go) = (Arc::clone(&started), Arc::clone(&go));
        fast_worker(&db.pool).register("k", move |ctx, _| {
            let (started, go) = (Arc::clone(&started), Arc::clone(&go));
            async move {
                assert_eq!(ctx.state::<i32>().await?, None, "each run starts afresh");
                ctx.save_state(&1).await?;
                started.fetch_add(1, Ordering::SeqCst);
                go.acquire().await.unwrap().forget();
                Ok(())
            }
        })
    };
    let keyed = || job().coalesce("a").max_attempts(3);
    // Two that wait are one.
    assert!(add(&db, keyed()).await.is_some());
    assert!(add(&db, keyed()).await.is_none());
    let cancel = CancellationToken::new();
    let running = tokio::spawn(w.run(cancel.clone()));
    let runs = |n: i32| {
        let started = Arc::clone(&started);
        move || {
            let now = started.load(Ordering::SeqCst);
            async move { now == n }
        }
    };
    wait_for("the first run", runs(1)).await;
    // Three while it runs are one more run, with the most attempts of them.
    for attempts in [9, 1, 3] {
        assert!(add(&db, keyed().max_attempts(attempts)).await.is_none());
    }
    go.add_permits(1);
    wait_for("the second run", runs(2)).await;
    assert_eq!(
        count(
            &db.pool,
            "attempts = 2 AND put_offs = 1 AND max_attempts = 10"
        )
        .await,
        1
    );
    go.add_permits(1);
    wait_for("the end", || async {
        count(&db.pool, "status = 'done'").await == 1
    })
    .await;
    assert_eq!(
        count(&db.pool, "rerun_at IS NULL AND attempts = 2").await,
        1
    );
    assert!(add(&db, keyed()).await.is_some(), "the key is free");
    go.add_permits(1);
    wait_for("the new job", || async {
        count(&db.pool, "status = 'done'").await == 2
    })
    .await;
    cancel.cancel();
    running.await.unwrap();
    db.drop_db().await;
}

#[tokio::test]
async fn a_job_starts_after_the_change_it_was_enqueued_with() {
    let db = TestDb::new().await;
    add(&db, job().coalesce("a")).await.unwrap();
    let mut change = db.pool.begin().await.unwrap();
    let joined = enqueue(&mut *change, job().coalesce("a")).await.unwrap();
    assert!(joined.is_none());
    let w = fast_worker(&db.pool).register("k", |_, _| async { Ok(()) });
    let cancel = CancellationToken::new();
    let running = tokio::spawn(w.run(cancel.clone()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(count(&db.pool, "attempts = 0").await, 1);
    change.commit().await.unwrap();
    wait_for("the job", || async {
        count(&db.pool, "status = 'done' AND attempts = 1").await == 1
    })
    .await;
    cancel.cancel();
    running.await.unwrap();
    db.drop_db().await;
}

#[tokio::test]
async fn a_joined_job_runs_again_instead_of_dying() {
    let db = TestDb::new().await;
    for (name, fatal, max_attempts) in [("fatal", true, 5), ("last", false, 1)] {
        let pool = db.pool.clone();
        let w = fast_worker(&db.pool).register("k", move |ctx, _| {
            let pool = pool.clone();
            async move {
                if ctx.attempt > 1 {
                    return Ok(());
                }
                ctx.save_state(&1).await?;
                enqueue(&pool, job().coalesce(name).max_attempts(7)).await?;
                Err(if fatal {
                    JobError::fatal("no")
                } else {
                    JobError::retry("no")
                })
            }
        });
        let id = add(&db, job().coalesce(name).max_attempts(max_attempts))
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let running = tokio::spawn(w.run(cancel.clone()));
        let done = format!(
            "id = '{id}' AND status = 'done' AND attempts = 2 AND put_offs = 1
             AND max_attempts = 8 AND state IS NULL"
        );
        wait_for(name, || async { count(&db.pool, &done).await == 1 }).await;
        cancel.cancel();
        running.await.unwrap();
    }
    db.drop_db().await;
}

#[tokio::test]
async fn a_retry_is_the_run_that_was_asked_for() {
    let db = TestDb::new().await;
    let pool = db.pool.clone();
    let w = fast_worker(&db.pool).register("k", move |ctx, _| {
        let pool = pool.clone();
        async move {
            if ctx.attempt > 1 {
                return Ok(());
            }
            enqueue(&pool, job().coalesce("a")).await?;
            Err(JobError::retry("no"))
        }
    });
    add(&db, job().coalesce("a")).await.unwrap();
    let cancel = CancellationToken::new();
    let running = tokio::spawn(w.run(cancel.clone()));
    wait_for("the retry", || async {
        count(
            &db.pool,
            "status = 'done' AND attempts = 2 AND max_attempts = 6",
        )
        .await
            == 1
    })
    .await;
    cancel.cancel();
    running.await.unwrap();
    db.drop_db().await;
}

#[tokio::test]
async fn a_change_has_its_attempts_whenever_it_comes() {
    let db = TestDb::new().await;
    // One attempt is left, and then the change comes.
    for (when, fails, expected) in [
        (
            "waits",
            true,
            "attempts = 4 AND max_attempts = 9 AND put_offs = 0",
        ),
        (
            "fails",
            true,
            "attempts = 4 AND max_attempts = 9 AND put_offs = 0",
        ),
        (
            "puts off",
            false,
            "attempts = 4 AND max_attempts = 9 AND put_offs = 1",
        ),
    ] {
        let id = add(&db, job().coalesce(when)).await.unwrap();
        let this = |change: &str| format!("{change} WHERE id = '{id}'");
        if when == "waits" {
            set(
                &db,
                &this("status = 'failed', attempts = 4, run_at = now() + interval '1 hour'"),
            )
            .await;
            assert!(add(&db, job().coalesce(when)).await.is_none());
        } else {
            set(&db, &this("attempts = 3")).await;
            let pool = db.pool.clone();
            let w = fast_worker(&db.pool)
                .backoff(kit_jobs::Backoff {
                    base: HOUR,
                    max: HOUR,
                })
                .register("k", move |ctx, _| {
                    let pool = pool.clone();
                    async move {
                        enqueue(&pool, job().coalesce(when)).await?;
                        if fails {
                            return Err(JobError::retry("no"));
                        }
                        ctx.put_off(HOUR).await?;
                        Ok(())
                    }
                });
            let cancel = CancellationToken::new();
            let running = tokio::spawn(w.run(cancel.clone()));
            let ended = format!("id = '{id}' AND attempts = 4 AND status <> 'running'");
            wait_for(when, || async { count(&db.pool, &ended).await == 1 }).await;
            cancel.cancel();
            running.await.unwrap();
        }
        let expected = format!("id = '{id}' AND {expected} AND run_at > now()");
        assert_eq!(count(&db.pool, &expected).await, 1, "{when}");
    }
    db.drop_db().await;
}

#[tokio::test]
async fn a_job_that_was_joined_forgets_how_far_it_got() {
    let db = TestDb::new().await;
    for (name, puts_off) in [("fails", false), ("puts off", true)] {
        let pool = db.pool.clone();
        let w = fast_worker(&db.pool).register("k", move |ctx, _| {
            let pool = pool.clone();
            async move {
                let state = ctx.state::<i32>().await?;
                if ctx.attempt > 1 {
                    return match state {
                        None => Ok(()),
                        Some(_) => Err(JobError::fatal("it would miss the change")),
                    };
                }
                ctx.save_state(&500).await?;
                enqueue(&pool, job().coalesce(name)).await?;
                if puts_off {
                    ctx.put_off(Duration::ZERO).await?;
                    return Ok(());
                }
                Err(JobError::retry("no"))
            }
        });
        let id = add(&db, job().coalesce(name)).await.unwrap();
        let cancel = CancellationToken::new();
        let running = tokio::spawn(w.run(cancel.clone()));
        let ended = format!("id = '{id}' AND status IN ('done', 'dead')");
        wait_for(name, || async { count(&db.pool, &ended).await == 1 }).await;
        let done = format!("id = '{id}' AND status = 'done' AND attempts = 2");
        assert_eq!(count(&db.pool, &done).await, 1, "{name}");
        cancel.cancel();
        running.await.unwrap();
    }
    // One that waits forgets it at once.
    add(&db, job().coalesce("waits").delay(HOUR)).await.unwrap();
    set(&db, "state = '500'").await;
    assert!(add(&db, job().coalesce("waits")).await.is_none());
    assert_eq!(
        count(
            &db.pool,
            "active_key = 'waits' AND state IS NULL AND run_at > now() AND rerun_at IS NULL"
        )
        .await,
        1
    );
    db.drop_db().await;
}

#[tokio::test]
async fn a_running_job_ends_after_the_change_that_joined_it() {
    let db = TestDb::new().await;
    let go = Arc::new(Semaphore::new(0));
    let w = {
        let go = Arc::clone(&go);
        fast_worker(&db.pool).register("k", move |_, _| {
            let go = Arc::clone(&go);
            async move {
                go.acquire().await.unwrap().forget();
                Ok(())
            }
        })
    };
    add(&db, job().coalesce("a")).await.unwrap();
    let cancel = CancellationToken::new();
    let running = tokio::spawn(w.run(cancel.clone()));
    wait_for("the start", || async {
        count(&db.pool, "status = 'running'").await == 1
    })
    .await;
    let mut change = db.pool.begin().await.unwrap();
    enqueue(&mut *change, job().coalesce("a")).await.unwrap();
    go.add_permits(2);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(count(&db.pool, "status = 'running'").await, 1);
    change.commit().await.unwrap();
    wait_for("both runs", || async {
        count(&db.pool, "status = 'done' AND attempts = 2").await == 1
    })
    .await;
    cancel.cancel();
    running.await.unwrap();
    db.drop_db().await;
}

#[tokio::test]
async fn a_joined_job_whose_worker_died_runs_again() {
    let db = TestDb::new().await;
    for (name, attempts) in [("some left", 1), ("none left", 2)] {
        add(&db, job().coalesce(name).max_attempts(2))
            .await
            .unwrap();
        set(
            &db,
            &format!(
                "status = 'running', attempts = {attempts}, state = '1', locked_until = now() - interval '1 s'"
            ),
        )
        .await;
        assert!(add(&db, job().coalesce(name).delay(HOUR)).await.is_none());
        assert_eq!(count(&db.pool, "rerun_at > now()").await, 1);
        reap_expired(&db.pool).await.unwrap();
        let expected = if attempts == 1 {
            "status = 'failed' AND run_at <= now() AND max_attempts = 6 AND put_offs = 0 AND state IS NULL"
        } else {
            "status = 'queued' AND run_at > now() AND max_attempts = 7 AND put_offs = 2 AND state IS NULL"
        };
        assert_eq!(count(&db.pool, expected).await, 1, "{name}");
        assert_eq!(count(&db.pool, "rerun_at IS NOT NULL").await, 0);
        assert!(cancel_waiting(&db.pool, name).await.unwrap());
    }
    db.drop_db().await;
}

#[tokio::test]
async fn many_jobs_at_once_follow_their_keys() {
    let db = TestDb::new().await;
    add(&db, job().coalesce("running")).await.unwrap();
    set(&db, "status = 'running', attempts = 1").await;
    let jobs = [
        job(),
        job(),
        job().dedupe_key("a"),
        job().dedupe_key("a"),
        job().dedupe_while_active("b"),
        job().dedupe_while_active("b"),
        job().coalesce("c"),
        job().coalesce("c"),
        // Under one key both ways: it coalesces, at the earliest time and with the most attempts.
        job().dedupe_while_active("running").delay(HOUR),
        job().coalesce("running").delay(HOUR).max_attempts(1),
        job().coalesce("running").max_attempts(8),
    ];
    assert_eq!(enqueue_many(&db.pool, &jobs).await.unwrap(), 5);
    assert_eq!(count(&db.pool, "status = 'queued'").await, 5);
    assert_eq!(
        count(
            &db.pool,
            "active_key = 'running' AND rerun_at <= now() AND rerun_max_attempts = 8"
        )
        .await,
        1
    );
    assert_eq!(enqueue_many(&db.pool, &jobs[2..]).await.unwrap(), 0);
    db.drop_db().await;
}

/// Something urgent does not wait behind what was not, and what is no longer urgent lets others go first.
#[tokio::test]
async fn a_job_takes_the_priority_of_those_that_join() {
    let db = TestDb::new().await;
    let with = |priority| job().coalesce("a").priority(priority);
    let now = async || -> i16 {
        sqlx::query_scalar("SELECT priority FROM kit_jobs.jobs")
            .fetch_one(&db.pool)
            .await
            .unwrap()
    };
    add(&db, with(200)).await.unwrap();
    for (joins, expected) in [(300, 200), (100, 100), (200, 100)] {
        assert!(add(&db, with(joins)).await.is_none());
        assert_eq!(now().await, expected);
    }
    set(&db, "status = 'running', attempts = 1").await;
    for (joins, expected) in [(200, 200), (300, 200), (150, 150)] {
        assert!(add(&db, with(joins)).await.is_none());
        assert_eq!(now().await, expected);
    }
    assert_eq!(
        enqueue_many(&db.pool, &[with(180), with(120)])
            .await
            .unwrap(),
        0
    );
    assert_eq!(now().await, 120);
    db.drop_db().await;
}

#[tokio::test]
async fn only_a_job_that_waits_is_cancelled() {
    let db = TestDb::new().await;
    for status in ["queued", "failed", "running"] {
        add(&db, job().dedupe_while_active(status)).await.unwrap();
        set(&db, &format!("status = '{status}', updated_at = now()")).await;
        let waits = status != "running";
        assert_eq!(cancel_waiting(&db.pool, status).await.unwrap(), waits);
        assert!(!cancel_waiting(&db.pool, status).await.unwrap());
    }
    let kept: Vec<(String, String)> =
        sqlx::query_as("SELECT active_key, status FROM kit_jobs.jobs_archive ORDER BY status")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    let same = |s: &str| (s.to_owned(), s.to_owned());
    assert_eq!(kept, [same("failed"), same("queued")]);
    assert_eq!(count(&db.pool, "TRUE").await, 1);
    db.drop_db().await;
}

#[tokio::test]
async fn a_dead_job_does_not_take_its_key_back() {
    let db = TestDb::new().await;
    let dead = add(&db, job().dedupe_while_active("a")).await.unwrap();
    set(&db, "status = 'dead', attempts = 5").await;
    add(&db, job().dedupe_while_active("a")).await.unwrap();
    assert!(!requeue_dead(&db.pool, dead, 1).await.unwrap());
    assert!(cancel_waiting(&db.pool, "a").await.unwrap());
    assert!(requeue_dead(&db.pool, dead, 1).await.unwrap());
    db.drop_db().await;
}

#[tokio::test]
async fn the_fifth_migration_is_added_to_the_fourth() {
    let db = TestDb::new().await;
    sqlx::raw_sql(
        "ALTER TABLE kit_jobs.jobs DROP active_key, DROP rerun_at, DROP rerun_max_attempts;
         ALTER TABLE kit_jobs.jobs_archive DROP active_key",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    for _ in 0..2 {
        kit_jobs::migrate(&db.pool).await.unwrap();
    }
    // One column alone is missed too.
    sqlx::raw_sql("ALTER TABLE kit_jobs.jobs DROP rerun_max_attempts")
        .execute(&db.pool)
        .await
        .unwrap();
    kit_jobs::migrate(&db.pool).await.unwrap();
    assert_eq!(count(&db.pool, "rerun_max_attempts IS NOT NULL").await, 0);
    // What a failed `CREATE INDEX CONCURRENTLY` leaves is built again.
    sqlx::raw_sql(
        "UPDATE pg_index SET indisvalid = false WHERE indexrelid = 'kit_jobs.jobs_active_key_uq'::regclass",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    kit_jobs::migrate(&db.pool).await.unwrap();
    let valid: bool = sqlx::query_scalar(
        "SELECT indisvalid FROM pg_index WHERE indexrelid = 'kit_jobs.jobs_active_key_uq'::regclass",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(valid);
    assert!(add(&db, job().coalesce("a")).await.is_some());
    assert!(add(&db, job().coalesce("a")).await.is_none());
    db.drop_db().await;
}
