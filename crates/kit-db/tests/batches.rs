//! Deleting in batches.
#![cfg(feature = "testing")]
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

use std::time::Duration;

use kit_db::testing::TestDb;
use kit_db::{Batches, delete_older_than, sqlx};

const DAY: Duration = Duration::from_secs(86_400);

/// Runs `of` over steps that report `rows` in turn, and returns the result with the number of steps.
async fn run(
    of: Batches,
    rows: &[Result<u64, &'static str>],
) -> (Result<(u64, bool), &'static str>, usize) {
    let mut calls = 0;
    let done = of
        .run(|limit| {
            assert_eq!(limit, 10);
            calls += 1;
            std::future::ready(rows[calls - 1])
        })
        .await;
    (done.map(|d| (d.rows, d.more)), calls)
}

#[tokio::test]
async fn a_run_ends_with_a_short_batch_the_last_round_or_an_error() {
    let three = Batches::new(10, 3);
    assert_eq!(run(three, &[Ok(10), Ok(4)]).await, (Ok((14, false)), 2));
    assert_eq!(run(three, &[Ok(0)]).await, (Ok((0, false)), 1));
    assert_eq!(
        run(three, &[Ok(10), Ok(10), Ok(10)]).await,
        (Ok((30, true)), 3)
    );
    assert_eq!(run(three, &[Ok(10), Err("no")]).await, (Err("no"), 2));
    assert_eq!(Batches::new(0, 0), Batches::new(1, 1));
}

#[tokio::test]
async fn old_rows_go_oldest_first_and_held_ones_stay() {
    let db = TestDb::new(&[]).await;
    let pool = db.db().pool();
    // 1 to 9 days old, and one row without a time.
    sqlx::raw_sql(
        "CREATE SCHEMA t;
         CREATE TABLE t.logs (id int PRIMARY KEY, at timestamptz);
         INSERT INTO t.logs SELECT n, now() - n * interval '1 day' FROM generate_series(1, 9) n;
         INSERT INTO t.logs VALUES (100, NULL)",
    )
    .execute(pool)
    .await
    .unwrap();
    let left = async || -> Vec<i32> {
        sqlx::query_scalar("SELECT id FROM t.logs ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    };
    let mut other = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM t.logs WHERE id = 8 FOR UPDATE")
        .execute(&mut *other)
        .await
        .unwrap();
    let done = delete_older_than(pool, "t.logs", "at", 4 * DAY, Batches::new(2, 1))
        .await
        .unwrap();
    assert_eq!((done.rows, done.more), (2, true));
    assert_eq!(left().await, [1, 2, 3, 4, 5, 6, 8, 100]);
    other.rollback().await.unwrap();
    let done = delete_older_than(pool, "t.logs", "at", 4 * DAY, Batches::new(2, 5))
        .await
        .unwrap();
    assert_eq!((done.rows, done.more), (4, false));
    assert_eq!(left().await, [1, 2, 3, 100]);
    for (table, column) in [
        ("t.logs", "at; x"),
        ("logs", "at"),
        ("t.logs x", "at"),
        ("t.logs", ""),
    ] {
        let refused = delete_older_than(pool, table, column, DAY, Batches::new(2, 5)).await;
        assert!(
            matches!(refused, Err(sqlx::Error::Protocol(_))),
            "{table} {column}"
        );
    }
}

/// It can run inside a spawned task, such as the handler of a job.
#[tokio::test]
async fn a_run_is_send() {
    fn send<T: Send>(_: &T) {}
    let db = TestDb::new(&[]).await;
    let pool = db.db().pool().clone();
    let work = async move {
        let own = Batches::new(1, 1)
            .run(|limit| {
                let step = sqlx::query("SELECT $1").bind(limit).execute(&pool);
                async { Ok::<_, sqlx::Error>(step.await?.rows_affected()) }
            })
            .await;
        let old = delete_older_than(&pool, "t.none", "at", DAY, Batches::new(1, 1)).await;
        (own, old)
    };
    send(&work);
    let (own, old) = work.await;
    assert_eq!(own.unwrap().rows, 1);
    assert!(old.is_err(), "the table does not exist");
}
