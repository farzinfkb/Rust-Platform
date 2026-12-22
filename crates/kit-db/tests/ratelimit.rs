//! Fixed-window rate limits stored in Postgres.

#![cfg(feature = "testing")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::time::Duration;

use kit_db::ModuleMigrations;
use kit_db::ratelimit::{hit, prune};
use kit_db::testing::TestDb;

static RL: ModuleMigrations = ModuleMigrations::new(
    "rl",
    &[kit_db::Migration {
        version: 1,
        name: "init",
        sql: "CREATE TABLE rate_limits (
                  key          text PRIMARY KEY,
                  window_start timestamptz NOT NULL,
                  count        integer NOT NULL
              );",
    }],
);

const TABLE: &str = "rl.rate_limits";
const MINUTE: Duration = Duration::from_secs(60);

#[tokio::test]
async fn counts_within_a_window_and_refuses_past_the_limit() {
    let t = TestDb::new(&[&RL]).await;
    let mut c = t.db().pool().acquire().await.unwrap();
    for n in 1..=3 {
        let d = hit(&mut c, TABLE, "ip:1", MINUTE, 3).await.unwrap();
        assert!(d.allowed);
        assert_eq!(d.count, n);
    }
    let d = hit(&mut c, TABLE, "ip:1", MINUTE, 3).await.unwrap();
    assert!(!d.allowed);
    assert_eq!(d.count, 4);
    assert!(
        (Duration::from_secs(1)..=MINUTE).contains(&d.retry_after),
        "{d:?}"
    );

    // Another key has its own window.
    let d = hit(&mut c, TABLE, "ip:2", MINUTE, 3).await.unwrap();
    assert!(d.allowed);
    assert_eq!(d.count, 1);

    // Once the window is over the count starts again.
    sqlx::query(
        "UPDATE rl.rate_limits SET window_start = now() - interval '61 seconds' WHERE key = 'ip:1'",
    )
    .execute(&mut *c)
    .await
    .unwrap();
    let d = hit(&mut c, TABLE, "ip:1", MINUTE, 3).await.unwrap();
    assert!(d.allowed);
    assert_eq!(d.count, 1);
    drop(c);
    t.cleanup().await;
}

#[tokio::test]
async fn a_hit_in_a_rolled_back_transaction_does_not_count_but_a_pool_hit_does() {
    let t = TestDb::new(&[&RL]).await;
    let mut tx = t.db().pool().begin().await.unwrap();
    hit(&mut tx, TABLE, "k", MINUTE, 1).await.unwrap();
    tx.rollback().await.unwrap();
    let mut c = t.db().pool().acquire().await.unwrap();
    assert_eq!(hit(&mut c, TABLE, "k", MINUTE, 1).await.unwrap().count, 1);
    drop(c);
    t.cleanup().await;
}

#[tokio::test]
async fn prune_deletes_only_old_windows_and_names_are_checked() {
    let t = TestDb::new(&[&RL]).await;
    let mut c = t.db().pool().acquire().await.unwrap();
    hit(&mut c, TABLE, "old", MINUTE, 5).await.unwrap();
    hit(&mut c, TABLE, "new", MINUTE, 5).await.unwrap();
    sqlx::query(
        "UPDATE rl.rate_limits SET window_start = now() - interval '3 days' WHERE key = 'old'",
    )
    .execute(&mut *c)
    .await
    .unwrap();
    assert_eq!(
        prune(t.db().pool(), TABLE, Duration::from_secs(2 * 86_400))
            .await
            .unwrap(),
        1
    );
    let left: Vec<String> = sqlx::query_scalar("SELECT key FROM rl.rate_limits")
        .fetch_all(&mut *c)
        .await
        .unwrap();
    assert_eq!(left, ["new"]);

    assert!(
        hit(&mut c, "rl.rate_limits; --", "k", MINUTE, 1)
            .await
            .is_err()
    );
    assert!(
        hit(&mut c, TABLE, "k", Duration::from_millis(500), 1)
            .await
            .is_err()
    );
    drop(c);
    t.cleanup().await;
}

#[tokio::test]
async fn prune_deletes_in_batches() {
    let t = TestDb::new(&[&RL]).await;
    // Refuses a statement that deletes more than a batch.
    sqlx::raw_sql(
        "CREATE FUNCTION rl.small() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF (SELECT count(*) FROM gone) > 1000 THEN RAISE EXCEPTION 'too many at once'; END IF;
             RETURN NULL;
         END $$;
         CREATE TRIGGER small AFTER DELETE ON rl.rate_limits REFERENCING OLD TABLE AS gone
             FOR EACH STATEMENT EXECUTE FUNCTION rl.small();
         INSERT INTO rl.rate_limits
             SELECT 'old' || n, now() - interval '3 days', 1 FROM generate_series(1, 2500) n;
         INSERT INTO rl.rate_limits VALUES ('new', now(), 1);",
    )
    .execute(t.db().pool())
    .await
    .unwrap();
    let deleted = prune(t.db().pool(), TABLE, Duration::from_secs(86_400))
        .await
        .unwrap();
    assert_eq!(deleted, 2500);
    let left: Vec<String> = sqlx::query_scalar("SELECT key FROM rl.rate_limits")
        .fetch_all(t.db().pool())
        .await
        .unwrap();
    assert_eq!(left, ["new"]);
    t.cleanup().await;
}
