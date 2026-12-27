//! Scheduled tasks against a real database.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::time::Duration;

use chrono::{TimeZone, Timelike, Utc};
use common::{TestDb, count, wait_for};
use kit_jobs::{CancellationToken, Scheduler};
use serde_json::json;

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
    // Until enough ticks are there, not for a fixed time: a busy machine is slow.
    wait_for("several ticks", || async {
        count(&db.pool, "kind = 'tick'").await >= 5
    })
    .await;
    cancel.cancel();
    for h in handles {
        h.await.unwrap();
    }
    let total = count(&db.pool, "kind = 'tick'").await;
    let distinct: i64 = sqlx::query_scalar("SELECT count(DISTINCT run_at) FROM kit_jobs.jobs")
        .fetch_one(&db.pool)
        .await
        .unwrap();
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
async fn the_attempt_limit_is_that_of_the_task_added_last() {
    let db = TestDb::new().await;
    let s = Scheduler::new(db.pool.clone())
        .max_attempts(9) // no task yet
        .cron("usual", "0 1 * * *")
        .unwrap()
        .cron("rare", "0 2 * * *")
        .unwrap()
        .max_attempts(10);
    let at = Utc.with_ymd_and_hms(2030, 1, 1, 1, 0, 0).unwrap();
    s.fire("usual", at).await.unwrap();
    s.fire("rare", at).await.unwrap();
    let limits: Vec<(String, i32)> =
        sqlx::query_as("SELECT kind, max_attempts FROM kit_jobs.jobs ORDER BY kind")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(limits, [("rare".to_owned(), 10), ("usual".to_owned(), 5)]);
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
async fn a_tick_that_could_not_be_enqueued_is_retried() {
    let db = TestDb::new().await;
    let rename = async |sql: &'static str| {
        sqlx::raw_sql(sql).execute(&db.pool).await.unwrap();
    };
    // A daily task due in 2 to 3 seconds: skipping its tick would lose a day.
    let at = (Utc::now() + chrono::Duration::seconds(3))
        .with_nanosecond(0)
        .unwrap();
    let expr = format!("{} {} {} * * *", at.second(), at.minute(), at.hour());
    let s = Scheduler::new(db.pool.clone())
        .cron("daily", &expr)
        .unwrap();
    rename("ALTER TABLE kit_jobs.jobs RENAME TO jobs_away").await;
    let cancel = CancellationToken::new();
    let h = tokio::spawn(s.run(cancel.clone()));
    let past = at + chrono::Duration::milliseconds(700) - Utc::now();
    tokio::time::sleep(past.to_std().unwrap()).await;
    rename("ALTER TABLE kit_jobs.jobs_away RENAME TO jobs").await;
    let pool = db.pool.clone();
    wait_for("the kept tick", || async {
        count(&pool, "kind = 'daily'").await == 1
    })
    .await;
    cancel.cancel();
    h.await.unwrap();
    let run_at: chrono::DateTime<Utc> = sqlx::query_scalar("SELECT run_at FROM kit_jobs.jobs")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(run_at, at);
    db.drop_db().await;
}

#[tokio::test]
async fn a_database_that_does_not_answer_does_not_hold_the_shutdown_up() {
    let db = TestDb::new().await;
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE kit_jobs.jobs IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let s = Scheduler::new(db.pool.clone())
        .every("tick", Duration::from_millis(100))
        .unwrap();
    let h = tokio::spawn(s.run(cancel.clone()));
    tokio::time::sleep(Duration::from_millis(500)).await;
    cancel.cancel();
    let ended = tokio::time::timeout(Duration::from_secs(2), h).await;
    ended.expect("ends at once").unwrap();
    drop(tx);
    db.drop_db().await;
}

#[tokio::test]
async fn a_tick_has_the_queue_and_priority_of_its_task() {
    let db = TestDb::new().await;
    let s = Scheduler::new(db.pool.clone())
        .queue("none") // no task yet
        .cron("usual", "0 1 * * *")
        .unwrap()
        .cron("special", "0 2 * * *")
        .unwrap()
        .queue("reports")
        .priority(7);
    let at = Utc.with_ymd_and_hms(2030, 1, 1, 1, 0, 0).unwrap();
    s.fire("usual", at).await.unwrap();
    s.fire("special", at).await.unwrap();
    let got: Vec<(String, i16)> =
        sqlx::query_as("SELECT queue, priority FROM kit_jobs.jobs ORDER BY kind")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        got,
        [("reports".to_owned(), 7), ("default".to_owned(), 100)]
    );
    db.drop_db().await;
}

#[tokio::test]
async fn a_missed_tick_is_made_up_for_once_also_after_it_was_archived() {
    const YEAR: Duration = Duration::from_secs(366 * 86_400);
    let db = TestDb::new().await;
    // Each start runs two tasks of one kind that catch up and one that does not, until `made` is there.
    let start = async |made: i64| {
        let s = Scheduler::new(db.pool.clone())
            .cron("yearly", "0 0 1 1 *")
            .unwrap()
            .catch_up(YEAR)
            .cron("yearly", "0 0 1 1 *")
            .unwrap()
            .catch_up(YEAR)
            .cron("other", "0 0 1 1 *")
            .unwrap()
            // Tells that the start is over: the tasks are looked at in this order.
            .every("mark", Duration::from_secs(1))
            .unwrap();
        let cancel = CancellationToken::new();
        let h = tokio::spawn(s.run(cancel.clone()));
        wait_for("the start", || async {
            count(&db.pool, "kind = 'mark'").await >= 1
        })
        .await;
        cancel.cancel();
        h.await.unwrap();
        assert_eq!(count(&db.pool, "kind = 'yearly'").await, made);
        assert_eq!(count(&db.pool, "kind = 'other'").await, 0);
        sqlx::query("DELETE FROM kit_jobs.jobs WHERE kind = 'mark'")
            .execute(&db.pool)
            .await
            .unwrap();
    };
    start(2).await;
    start(2).await;
    sqlx::query("UPDATE kit_jobs.jobs SET status = 'done', updated_at = now() - interval '1 hour'")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        kit_jobs::archive_done(&db.pool, Duration::ZERO)
            .await
            .unwrap(),
        2
    );
    start(0).await;
    let ticks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM kit_jobs.jobs_archive WHERE run_at = date_trunc('year', now(), 'UTC')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(ticks, 2);
    db.drop_db().await;
}
