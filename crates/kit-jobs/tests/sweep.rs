//! The sweep over rows that are due.

#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use common::{TestDb, count, fast_worker, wait_for};
use kit_jobs::{CancellationToken, DueSweep, Job, JobError, Scheduler, Swept, enqueue_many};
use serde_json::json;
use sqlx::PgPool;

/// Takes from `left` what the limit allows.
fn stock(left: i64) -> impl Fn(i64) -> std::future::Ready<Result<u64, JobError>> {
    let left = AtomicI64::new(left);
    move |limit| {
        let had = left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                Some((n - limit).max(0))
            })
            .unwrap();
        std::future::ready(Ok(had.min(limit).unsigned_abs()))
    }
}

fn brief(done: &[Swept]) -> Vec<(&str, u64, bool, bool)> {
    done.iter()
        .map(|s| (s.source.as_str(), s.claimed, s.more, s.error.is_some()))
        .collect()
}

#[tokio::test]
async fn a_source_is_asked_again_within_its_rounds_and_none_stops_another() {
    let asked = Arc::new(AtomicI64::new(0));
    let sweep = DueSweep::new()
        .limit(10)
        .rounds(3)
        .source("fails", move |_| {
            let first = asked.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                if first {
                    Ok(10)
                } else {
                    Err(JobError::retry("no"))
                }
            }
        })
        .source("panics", |_| async { panic!("on purpose") })
        .source("many", stock(35))
        .source("few", stock(12))
        .source("none", stock(0));
    assert_eq!(
        brief(&sweep.run_once().await),
        [
            ("fails", 10, false, true),
            ("panics", 0, false, true),
            ("many", 30, true, false),
            ("few", 12, false, false),
            ("none", 0, false, false),
        ]
    );
    // The next sweep goes on where this one stopped.
    assert_eq!(brief(&sweep.run_once().await)[2], ("many", 5, false, false));
}

#[tokio::test]
async fn a_slow_source_holds_up_no_other_and_stops_with_the_sweep() {
    let (began, reached) = (Arc::new(AtomicI64::new(0)), Arc::new(AtomicI64::new(0)));
    let sweep = {
        let (began, reached, quick) =
            (Arc::clone(&began), Arc::clone(&reached), Arc::clone(&began));
        DueSweep::new()
            .source("slow", move |_| {
                began.fetch_add(1, Ordering::SeqCst);
                let reached = Arc::clone(&reached);
                async move {
                    tokio::time::sleep(Duration::from_millis(900)).await;
                    reached.fetch_add(1, Ordering::SeqCst);
                    Ok(0)
                }
            })
            .source("quick", move |_| {
                quick.fetch_add(10, Ordering::SeqCst);
                async { Ok(0) }
            })
    };
    let cut = tokio::time::timeout(Duration::from_millis(300), sweep.run_once()).await;
    assert!(cut.is_err());
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(began.load(Ordering::SeqCst), 11);
    assert_eq!(reached.load(Ordering::SeqCst), 0);
}

/// Claims as the documentation shows.
async fn claim(pool: PgPool, limit: i64) -> Result<u64, JobError> {
    let run = async {
        let mut tx = pool.begin().await?;
        let due: Vec<i32> = sqlx::query_scalar(
            "UPDATE items SET due_at = now() + interval '1 hour' WHERE id = ANY (ARRAY(
                 SELECT id FROM items WHERE due_at <= now() ORDER BY due_at LIMIT $1
                 FOR UPDATE SKIP LOCKED)) RETURNING id",
        )
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        let jobs: Vec<Job> = due.iter().map(|id| Job::new("item", json!(id))).collect();
        enqueue_many(&mut *tx, &jobs).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(due.len() as u64)
    };
    run.await.map_err(|e| JobError::retry(e.to_string()))
}

#[tokio::test]
async fn sweeps_at_the_same_time_take_each_row_once() {
    let db = TestDb::new().await;
    sqlx::raw_sql(
        "CREATE TABLE items (id int PRIMARY KEY, due_at timestamptz NOT NULL);
         INSERT INTO items SELECT n, now() - interval '1 minute' FROM generate_series(1, 300) n;
         INSERT INTO items VALUES (1000, now() + interval '1 hour')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let pool = db.pool.clone();
    let sweep = DueSweep::new()
        .limit(20)
        .rounds(50)
        .source("items", move |limit| claim(pool.clone(), limit));
    let done = tokio::join!(sweep.run_once(), sweep.run_once(), sweep.run_once());
    let claimed = [&done.0, &done.1, &done.2].map(|s| s[0].claimed);
    assert!(claimed.iter().sum::<u64>() <= 300);
    // A round is short when others hold the rows, and the sweep ends; the next one takes the rest.
    sweep.run_once().await;
    assert_eq!(count(&db.pool, "kind = 'item'").await, 300);
    let distinct: i64 = sqlx::query_scalar("SELECT count(DISTINCT payload) FROM kit_jobs.jobs")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(distinct, 300);
    db.drop_db().await;
}

#[tokio::test]
async fn a_tick_sweeps_once_and_a_failing_source_leaves_no_dead_job() {
    let db = TestDb::new().await;
    let sweeps = Arc::new(AtomicI64::new(0));
    let seen = Arc::clone(&sweeps);
    let worker = DueSweep::new()
        .source("fails", move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            async { Err(JobError::fatal("no")) }
        })
        .register("sweep", fast_worker(&db.pool).concurrency(1));
    let tick = "2030-01-01T00:00:00Z".parse().unwrap();
    for _instance in 0..2 {
        let ticks = Scheduler::new(db.pool.clone())
            .every("sweep", Duration::from_secs(30))
            .unwrap();
        ticks.fire("sweep", tick).await.unwrap();
    }
    sqlx::query("UPDATE kit_jobs.jobs SET run_at = now()")
        .execute(&db.pool)
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let running = tokio::spawn(worker.run(cancel.clone()));
    wait_for("the sweep", || async {
        count(&db.pool, "status = 'done'").await == 1
    })
    .await;
    cancel.cancel();
    running.await.unwrap();
    assert_eq!(count(&db.pool, "true").await, 1);
    assert_eq!(sweeps.load(Ordering::SeqCst), 1);
    db.drop_db().await;
}
