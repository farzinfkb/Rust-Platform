#![cfg(feature = "testing")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::{Duration, Instant};

use kit_db::testing::TestDb;
use kit_db::{
    Db, Error, MigrateOptions, Migration, ModuleMigrations, SessionTimeouts, migrate, migrate_with,
};
use sqlx::{Connection, PgConnection};

const INIT: Migration = Migration {
    version: 1,
    name: "init",
    sql: "CREATE TABLE things (id int PRIMARY KEY, label text NOT NULL);",
};

static BASE: ModuleMigrations = ModuleMigrations::new("gamma", &[INIT]);

static CONCURRENT: ModuleMigrations = ModuleMigrations::new(
    "gamma",
    &[
        INIT,
        Migration {
            version: 2,
            name: "label_index",
            sql: "-- kit:no-transaction
                  CREATE INDEX CONCURRENTLY IF NOT EXISTS things_label ON things (label);",
        },
    ],
);

static ALTER: ModuleMigrations = ModuleMigrations::new(
    "gamma",
    &[
        INIT,
        Migration {
            version: 2,
            name: "extra",
            sql: "ALTER TABLE things ADD COLUMN extra int;",
        },
    ],
);

async fn setting(db: &Db, name: &str) -> String {
    sqlx::query_scalar("SELECT current_setting($1)")
        .bind(name)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn no_transaction_migration_builds_an_index_concurrently() {
    let t = TestDb::new(&[&BASE]).await;
    let before = setting(t.db(), "search_path").await;
    migrate(t.db(), &[&CONCURRENT]).await.unwrap();
    let valid: bool = sqlx::query_scalar(
        "SELECT i.indisvalid FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
          WHERE c.relname = 'things_label'",
    )
    .fetch_one(t.db().pool())
    .await
    .unwrap();
    assert!(valid);
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM kit.schema_migrations WHERE schema = 'gamma'")
            .fetch_one(t.db().pool())
            .await
            .unwrap();
    assert_eq!(recorded, 2);
    // Running again changes nothing, and the session settings are back.
    migrate(t.db(), &[&CONCURRENT]).await.unwrap();
    assert_eq!(setting(t.db(), "search_path").await, before);
    t.cleanup().await;
}

#[tokio::test]
async fn a_blocked_migration_fails_fast_on_its_lock_timeout() {
    let t = TestDb::new(&[&BASE]).await;
    let mut holder = PgConnection::connect_with(&t.connect_options())
        .await
        .unwrap();
    let mut tx = holder.begin().await.unwrap();
    sqlx::raw_sql("LOCK TABLE gamma.things IN ACCESS SHARE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    let opts = MigrateOptions {
        lock: Duration::from_millis(300),
        ..MigrateOptions::default()
    };
    let started = Instant::now();
    let err = migrate_with(t.db(), &[&ALTER], &opts).await.unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert!(
        matches!(err, Error::MigrationFailed { version: 2, .. }),
        "{err:?}"
    );
    tx.rollback().await.unwrap();
    drop(holder);
    // With the lock gone it applies.
    migrate_with(t.db(), &[&ALTER], &opts).await.unwrap();
    t.cleanup().await;
}

#[tokio::test]
async fn pool_timeouts_apply_and_migrations_lift_them() {
    let t = TestDb::new(&[]).await;
    let db = Db::connect_options_with(t.connect_options(), 2, SessionTimeouts::RECOMMENDED)
        .await
        .unwrap();
    assert_eq!(setting(&db, "statement_timeout").await, "30s");
    assert_eq!(setting(&db, "lock_timeout").await, "10s");
    assert_eq!(
        setting(&db, "idle_in_transaction_session_timeout").await,
        "1min"
    );
    // A statement over the limit is cancelled.
    let short = Db::connect_options_with(
        t.connect_options(),
        1,
        SessionTimeouts {
            statement: Some(Duration::from_millis(200)),
            ..SessionTimeouts::NONE
        },
    )
    .await
    .unwrap();
    assert!(
        sqlx::query("SELECT pg_sleep(1)")
            .execute(short.pool())
            .await
            .is_err()
    );
    // A transaction can raise it for itself.
    let mut tx = short.pool().begin().await.unwrap();
    SessionTimeouts {
        statement: Some(Duration::from_secs(5)),
        ..SessionTimeouts::NONE
    }
    .set_local(&mut tx)
    .await
    .unwrap();
    sqlx::query("SELECT pg_sleep(0.4)")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // Migrations run past the pool's limit, and the pool keeps its limit afterwards.
    static SLOW: ModuleMigrations = ModuleMigrations::new(
        "delta",
        &[Migration {
            version: 1,
            name: "slow",
            sql: "SELECT pg_sleep(0.4); CREATE TABLE t (id int);",
        }],
    );
    migrate(&short, &[&SLOW]).await.unwrap();
    assert_eq!(setting(&short, "statement_timeout").await, "200ms");
    db.close().await;
    short.close().await;
    t.cleanup().await;
}
