//! The worker's edges against a real database: lost attempts, panics, queues, shutdown, statistics and
//! the cost of a claim.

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
    CancellationToken, Job, JobError, JobStatus, Worker, enqueue, get_job, queue_stats,
    reap_expired,
};
use serde_json::json;

#[tokio::test]
async fn an_outcome_of_a_lost_attempt_is_not_recorded() {
    let db = TestDb::new().await;
    let ok = enqueue(&db.pool, Job::new("ok", json!({}))).await.unwrap();
    let err = enqueue(&db.pool, Job::new("err", json!({}))).await.unwrap();
    // What another worker does that reclaimed the job; the lease is long, so no renewal notices.
    async fn reclaim(ctx: &kit_jobs::JobCtx) {
        sqlx::query("UPDATE kit_jobs.jobs SET attempts = attempts + 1 WHERE id = $1")
            .bind(ctx.id)
            .execute(&ctx.pool)
            .await
            .unwrap();
    }
    let returned = Arc::new(Mutex::new(0));
    let (r1, r2) = (Arc::clone(&returned), Arc::clone(&returned));
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool)
        .register("ok", move |ctx, _| {
            let returned = Arc::clone(&r1);
            async move {
                reclaim(&ctx).await;
                *returned.lock().unwrap() += 1;
                Ok(())
            }
        })
        .register("err", move |ctx, _| {
            let returned = Arc::clone(&r2);
            async move {
                reclaim(&ctx).await;
                *returned.lock().unwrap() += 1;
                Err(JobError::fatal("late"))
            }
        });
    let h = tokio::spawn(w.run(cancel.clone()));
    wait_for("both handlers", || async { *returned.lock().unwrap() == 2 }).await;
    // The drain waits until the outcomes are stored or refused.
    cancel.cancel();
    h.await.unwrap();
    for id in [ok, err] {
        let job = get_job(&db.pool, id.unwrap()).await.unwrap().unwrap();
        assert_eq!(
            (job.status, job.attempts, job.last_error.as_deref()),
            (JobStatus::Running, 2, None),
            "{}",
            job.kind
        );
        assert!(job.locked_until.is_some());
    }
    db.drop_db().await;
}

#[tokio::test]
async fn a_panic_before_the_handlers_future_is_a_failure_too() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("k", json!({})).max_attempts(1))
        .await
        .unwrap()
        .unwrap();
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool).register("k", |_ctx, payload| {
        let n = payload["n"].as_i64().expect("no n");
        async move {
            if n > 0 {
                Ok(())
            } else {
                Err(JobError::fatal("n"))
            }
        }
    });
    let h = tokio::spawn(w.run(cancel.clone()));
    let pool = db.pool.clone();
    wait_for("dead", || async {
        get_job(&pool, id).await.unwrap().unwrap().status == JobStatus::Dead
    })
    .await;
    cancel.cancel();
    h.await.unwrap();
    let job = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!(job.last_error.as_deref(), Some("handler panicked"));
    db.drop_db().await;
}

#[tokio::test]
async fn a_worker_claims_from_its_own_queues_only() {
    let db = TestDb::new().await;
    for queue in ["mail", "bulk", "other"] {
        enqueue(&db.pool, Job::new("k", json!({})).queue(queue))
            .await
            .unwrap();
    }
    enqueue(&db.pool, Job::new("k", json!({}))).await.unwrap();
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool)
        .queues(["mail", "bulk"])
        .register("k", |ctx, _| async move {
            if ctx.queue == "mail" || ctx.queue == "bulk" {
                Ok(())
            } else {
                Err(JobError::fatal("foreign queue"))
            }
        });
    let h = tokio::spawn(w.run(cancel.clone()));
    let pool = db.pool.clone();
    wait_for("both queues", || async {
        count(&pool, "status = 'done'").await == 2
    })
    .await;
    // Time for some more polls.
    tokio::time::sleep(Duration::from_millis(200)).await;
    cancel.cancel();
    h.await.unwrap();
    let untouched = "queue IN ('default', 'other') AND status = 'queued' AND attempts = 0";
    assert_eq!(count(&db.pool, untouched).await, 2);
    db.drop_db().await;
}

#[tokio::test]
async fn a_job_that_outlasts_the_shutdown_grace_is_abandoned_and_retried() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("slow", json!({})))
        .await
        .unwrap()
        .unwrap();
    let cancel = CancellationToken::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let s2 = Arc::clone(&started);
    let finished = Arc::new(Mutex::new(false));
    let f2 = Arc::clone(&finished);
    let w = fast_worker(&db.pool)
        .shutdown_grace(Duration::from_millis(100))
        .register("slow", move |_c, _p| {
            let (started, finished) = (Arc::clone(&s2), Arc::clone(&f2));
            async move {
                started.notify_one();
                tokio::time::sleep(Duration::from_secs(3)).await;
                *finished.lock().unwrap() = true;
                Ok(())
            }
        });
    let h = tokio::spawn(w.run(cancel.clone()));
    started.notified().await;
    cancel.cancel();
    h.await.unwrap();
    let job = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!((job.status, job.attempts), (JobStatus::Running, 1));
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert!(!*finished.lock().unwrap(), "the handler went on");
    // The lease runs out, and the job is due again.
    sqlx::query("UPDATE kit_jobs.jobs SET locked_until = now() - interval '1 s'")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(reap_expired(&db.pool).await.unwrap(), 1);
    let job = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!(job.status, JobStatus::Failed);
    db.drop_db().await;
}

#[tokio::test]
async fn stats_count_unfinished_jobs_per_kind_and_status() {
    let db = TestDb::new().await;
    assert!(queue_stats(&db.pool).await.unwrap().is_empty());
    sqlx::query(
        "INSERT INTO kit_jobs.jobs (id, kind, status)
         SELECT gen_random_uuid(), k, s FROM (VALUES
             ('a', 'queued'), ('a', 'queued'), ('a', 'failed'), ('a', 'done'),
             ('b', 'running'), ('b', 'dead'), ('b', 'dead'), ('c', 'done')) v (k, s)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let stats = queue_stats(&db.pool).await.unwrap();
    let want = [
        ("a", "failed", 1),
        ("a", "queued", 2),
        ("b", "dead", 2),
        ("b", "running", 1),
    ];
    assert_eq!(stats, want.map(|(k, s, n)| (k.to_owned(), s.to_owned(), n)));
    db.drop_db().await;
}

/// Table rows and index entries read by finished statements.
async fn read_so_far(pool: &sqlx::PgPool) -> i64 {
    so_far(pool, "tuples_returned").await
}

async fn blocks_so_far(pool: &sqlx::PgPool) -> i64 {
    so_far(pool, "blocks_fetched").await
}

async fn so_far(pool: &sqlx::PgPool, what: &str) -> i64 {
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(pool)
        .await
        .unwrap();
    let sql = format!(
        "SELECT sum(pg_stat_get_{what}(c.oid))::bigint FROM pg_class c
          WHERE c.relnamespace = 'kit_jobs'::regnamespace AND c.relname LIKE 'jobs%'"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_claim_does_not_read_the_whole_backlog() {
    let db = TestDb::new().await;
    for sql in [
        "INSERT INTO kit_jobs.jobs (id, queue, kind, run_at, status)
         SELECT gen_random_uuid(), (ARRAY['default', 'mail', 'bulk'])[1 + n % 3], 'k' || n % 20,
                now() - interval '1 day' + n * interval '1 s',
                CASE WHEN n % 10 = 0 THEN 'failed' ELSE 'queued' END
           FROM generate_series(1, 20000) n",
        // An earlier priority whose jobs all wait for a later time is not read through.
        "INSERT INTO kit_jobs.jobs (id, kind, priority, run_at)
         SELECT gen_random_uuid(), 'k1', 1 + n % 3, now() + interval '1 day' FROM generate_series(1, 20000) n",
        "VACUUM ANALYZE kit_jobs.jobs",
    ] {
        sqlx::query(sql).execute(&db.pool).await.unwrap();
    }
    // Also what Postgres may settle on for a prepared statement that runs often.
    for mode in ["force_custom_plan", "force_generic_plan"] {
        // One connection, so its statistics can be flushed.
        let options = (*db.pool.connect_options()).clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.options([("plan_cache_mode", mode)]))
            .await
            .unwrap();
        let before = read_so_far(&pool).await;
        let cancel = CancellationToken::new();
        let started = Arc::new(Mutex::new(0));
        let mut w = Worker::new(pool.clone())
            .queues(["default", "mail"])
            .concurrency(4);
        for kind in ["k1", "k2", "k3", "k4"] {
            let started = Arc::clone(&started);
            // Holds its place until the shutdown, so there is one claim only.
            w = w.register(kind, move |ctx, _| {
                let started = Arc::clone(&started);
                async move {
                    *started.lock().unwrap() += 1;
                    ctx.shutdown.cancelled().await;
                    Ok(())
                }
            });
        }
        let h = tokio::spawn(w.run(cancel.clone()));
        wait_for("a full worker", || async { *started.lock().unwrap() == 4 }).await;
        cancel.cancel();
        h.await.unwrap();
        let read = read_so_far(&pool).await - before;
        assert!(read < 200, "{mode}: {read} of 40000 jobs read");
        pool.close().await;
    }
    db.drop_db().await;
}

#[tokio::test]
async fn waking_the_next_job_does_not_read_the_whole_backlog() {
    let db = TestDb::new().await;
    for sql in [
        "INSERT INTO kit_jobs.jobs (id, kind, priority, run_at)
         SELECT gen_random_uuid(), 'k', n % 3,
                now() + (CASE WHEN n % 2 = 0 THEN -1 ELSE 1 END) * n * interval '1 minute'
           FROM generate_series(1, 20000) n",
        "VACUUM ANALYZE kit_jobs.jobs",
    ] {
        sqlx::query(sql).execute(&db.pool).await.unwrap();
    }
    for mode in ["force_custom_plan", "force_generic_plan"] {
        let options = (*db.pool.connect_options()).clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.options([("plan_cache_mode", mode)]))
            .await
            .unwrap();
        let first = "SELECT id FROM kit_jobs.jobs WHERE run_at > now() ORDER BY run_at LIMIT 1";
        let first: uuid::Uuid = sqlx::query_scalar(first).fetch_one(&pool).await.unwrap();
        let before = read_so_far(&pool).await;
        assert!(kit_jobs::run_next(&pool, "k").await.unwrap());
        let read = read_so_far(&pool).await - before;
        assert!(read < 50, "{mode}: {read} of 20000 jobs read");
        let job = kit_jobs::get_job(&pool, first).await.unwrap().unwrap();
        assert!(
            job.run_at <= chrono::Utc::now(),
            "{mode}: the first of all priorities"
        );
        // That none of a kind waits takes one look through the index, as long as the backlog, and not a second one.
        let before = blocks_so_far(&pool).await;
        assert!(!kit_jobs::run_next(&pool, "other").await.unwrap());
        let read = blocks_so_far(&pool).await - before;
        assert!(read < 270, "{mode}: {read} blocks read");
        pool.close().await;
    }
    db.drop_db().await;
}

#[tokio::test]
async fn archiving_does_not_read_the_whole_table_per_batch() {
    let db = TestDb::new().await;
    for sql in [
        "INSERT INTO kit_jobs.jobs (id, queue, kind, status, updated_at)
         SELECT gen_random_uuid(), 'default', 'k', CASE WHEN n <= 1500 THEN 'done' ELSE 'queued' END,
                now() - interval '60 days'
           FROM generate_series(1, 30000) n",
        "VACUUM ANALYZE kit_jobs.jobs",
    ] {
        sqlx::query(sql).execute(&db.pool).await.unwrap();
    }
    let options = (*db.pool.connect_options()).clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.options([("plan_cache_mode", "force_generic_plan")]))
        .await
        .unwrap();
    let before = read_so_far(&pool).await;
    let moved = kit_jobs::archive_done(&pool, Duration::from_secs(30 * 86_400)).await;
    assert_eq!(moved.unwrap(), 1500);
    let read = read_so_far(&pool).await - before;
    assert!(read < 10_000, "{read} read for 1500 of 30000 jobs");
    pool.close().await;
    db.drop_db().await;
}

#[tokio::test]
async fn a_handler_stops_when_its_lease_cannot_be_renewed() {
    struct Stopped(Arc<Mutex<bool>>);
    impl Drop for Stopped {
        fn drop(&mut self) {
            *self.0.lock().unwrap() = true;
        }
    }
    let db = TestDb::new().await;
    enqueue(&db.pool, Job::new("k", json!({}))).await.unwrap();
    let (started, stopped) = (Arc::new(Mutex::new(false)), Arc::new(Mutex::new(false)));
    let (s1, s2) = (Arc::clone(&started), Arc::clone(&stopped));
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool)
        .lease(Duration::from_millis(600))
        .register("k", move |_, _| {
            let guard = Stopped(Arc::clone(&s2));
            let started = Arc::clone(&s1);
            async move {
                *started.lock().unwrap() = true;
                std::future::pending::<()>().await;
                drop(guard);
                Ok(())
            }
        });
    // The renewal waits for this lock, as it would for a database that does not answer.
    let mut tx = db.pool.begin().await.unwrap();
    let h = tokio::spawn(w.run(cancel.clone()));
    wait_for("the handler", || async { *started.lock().unwrap() }).await;
    sqlx::query("SELECT 1 FROM kit_jobs.jobs FOR UPDATE")
        .execute(&mut *tx)
        .await
        .unwrap();
    wait_for("the handler to stop", || async { *stopped.lock().unwrap() }).await;
    cancel.cancel();
    drop(tx);
    h.await.unwrap();
    db.drop_db().await;
}

#[tokio::test]
async fn a_database_that_does_not_answer_does_not_hold_the_shutdown_up() {
    let db = TestDb::new().await;
    let mut tx = db.pool.begin().await.unwrap();
    // The reaper and the claim wait for this lock.
    sqlx::query("LOCK TABLE kit_jobs.jobs IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    for reap in [Duration::from_millis(100), Duration::from_secs(3600)] {
        let cancel = CancellationToken::new();
        let w = fast_worker(&db.pool)
            .reap_interval(reap)
            .shutdown_grace(Duration::from_millis(300))
            .register("k", |_, _| async { Ok(()) });
        let h = tokio::spawn(w.run(cancel.clone()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .expect("the worker returns")
            .unwrap();
    }
    drop(tx);
    db.drop_db().await;
}

#[tokio::test]
async fn a_claim_answered_after_its_lease_is_not_run() {
    let db = TestDb::new().await;
    enqueue(&db.pool, Job::new("k", json!({}))).await.unwrap();
    // The claim takes longer than the lease it asks for.
    sqlx::raw_sql(
        "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN IF NEW.status = 'running' THEN PERFORM pg_sleep(0.5); END IF; RETURN NEW; END $$;
         CREATE TRIGGER slow BEFORE UPDATE ON kit_jobs.jobs FOR EACH ROW EXECUTE FUNCTION slow();",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let ran = Arc::new(Mutex::new(false));
    let seen = Arc::clone(&ran);
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool)
        .lease(Duration::from_millis(200))
        .register("k", move |_, _| {
            *seen.lock().unwrap() = true;
            async { Ok(()) }
        });
    let h = tokio::spawn(w.run(cancel.clone()));
    wait_for("a claim", || async {
        count(&db.pool, "attempts > 0").await == 1
    })
    .await;
    cancel.cancel();
    h.await.unwrap();
    assert!(!*ran.lock().unwrap());
    db.drop_db().await;
}

#[tokio::test]
async fn a_slow_claim_leaves_time_to_renew_the_lease() {
    let db = TestDb::new().await;
    let id = enqueue(&db.pool, Job::new("k", json!({})))
        .await
        .unwrap()
        .unwrap();
    // The claim uses up most of its lease, the job needs longer than the rest.
    sqlx::raw_sql(
        "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN IF OLD.status <> 'running' AND NEW.status = 'running' THEN PERFORM pg_sleep(3.5); END IF;
            RETURN NEW; END $$;
         CREATE TRIGGER slow BEFORE UPDATE ON kit_jobs.jobs FOR EACH ROW EXECUTE FUNCTION slow();",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let cancel = CancellationToken::new();
    let w = fast_worker(&db.pool)
        .lease(Duration::from_secs(5))
        .register("k", |_, _| async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Ok(())
        });
    let h = tokio::spawn(w.run(cancel.clone()));
    wait_for("the job", || async {
        count(&db.pool, "status = 'done'").await == 1
    })
    .await;
    cancel.cancel();
    h.await.unwrap();
    let job = get_job(&db.pool, id).await.unwrap().unwrap();
    assert_eq!(job.attempts, 1, "{job:?}");
    db.drop_db().await;
}
