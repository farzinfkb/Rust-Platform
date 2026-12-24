//! A database of its own for each test, and helpers around it.

#![allow(dead_code, reason = "each test binary uses a part of it")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::str::FromStr;
use std::time::Duration;

use kit_jobs::{Backoff, Worker};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgPool, Row};
use uuid::Uuid;

pub(crate) struct TestDb {
    pub(crate) pool: PgPool,
    admin: PgPool,
    name: String,
}

impl TestDb {
    pub(crate) async fn new() -> Self {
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

    pub(crate) async fn drop_db(self) {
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

pub(crate) async fn count(pool: &PgPool, filter: &str) -> i64 {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM kit_jobs.jobs WHERE {filter}"
    )))
    .fetch_one(pool)
    .await
    .unwrap()
    .get(0)
}

pub(crate) async fn wait_for<F, Fut>(what: &str, mut f: F)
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

pub(crate) fn fast_worker(pool: &PgPool) -> Worker {
    Worker::new(pool.clone())
        .poll_interval(Duration::from_millis(20))
        .reap_interval(Duration::from_millis(100))
        .backoff(Backoff {
            base: Duration::from_millis(10),
            max: Duration::from_millis(40),
        })
        .shutdown_grace(Duration::from_secs(5))
}
