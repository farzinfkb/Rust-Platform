//! The migration runner: order, checksums, isolation, rollback and concurrency.

#![cfg(feature = "testing")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use kit_db::testing::TestDb;
use kit_db::{Error, Migration, ModuleMigrations, migrate};

static ALPHA_V1: ModuleMigrations = ModuleMigrations {
    schema: "alpha",
    items: &[
        Migration {
            version: 1,
            name: "init",
            sql: "CREATE TABLE things (id uuid PRIMARY KEY, label text NOT NULL);",
        },
        Migration {
            version: 2,
            name: "seed",
            sql: "INSERT INTO things VALUES ('00000000-0000-7000-8000-000000000001', 'a');
                  INSERT INTO things VALUES ('00000000-0000-7000-8000-000000000002', 'b');",
        },
    ],
    baseline: None,
};

static ALPHA_TAMPERED: ModuleMigrations = ModuleMigrations {
    schema: "alpha",
    items: &[
        Migration {
            version: 1,
            name: "init",
            sql: "CREATE TABLE things (id uuid PRIMARY KEY, label text);",
        },
        ALPHA_V1.items[1],
    ],
    baseline: None,
};

static ALPHA_V3: ModuleMigrations = ModuleMigrations {
    schema: "alpha",
    items: &[
        ALPHA_V1.items[0],
        ALPHA_V1.items[1],
        Migration {
            version: 3,
            name: "more",
            sql: "ALTER TABLE things ADD COLUMN extra int;",
        },
    ],
    baseline: None,
};

static BETA: ModuleMigrations = ModuleMigrations {
    schema: "beta",
    items: &[Migration {
        version: 1,
        name: "init",
        // Same table name as alpha: must not collide because schemas are separate.
        sql: "CREATE TABLE things (id uuid PRIMARY KEY, n int);",
    }],
    baseline: None,
};

static BAD_ORDER: ModuleMigrations = ModuleMigrations {
    schema: "badorder",
    items: &[
        Migration {
            version: 2,
            name: "b",
            sql: "SELECT 1",
        },
        Migration {
            version: 1,
            name: "a",
            sql: "SELECT 1",
        },
    ],
    baseline: None,
};

static BAD_SCHEMA: ModuleMigrations = ModuleMigrations {
    schema: "Bad; DROP",
    items: &[],
    baseline: None,
};

static FAILING: ModuleMigrations = ModuleMigrations {
    schema: "failing",
    items: &[
        Migration {
            version: 1,
            name: "ok",
            sql: "CREATE TABLE t (id int);",
        },
        Migration {
            version: 2,
            name: "boom",
            sql: "CREATE TABLE half (id int); SELECT * FROM does_not_exist;",
        },
    ],
    baseline: None,
};

async fn count(t: &TestDb, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(t.db().pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn applies_in_order_and_records() {
    let t = TestDb::new(&[&ALPHA_V1]).await;
    assert_eq!(count(&t, "SELECT count(*) FROM alpha.things").await, 2);
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT version, name FROM kit.schema_migrations WHERE schema = 'alpha' ORDER BY version",
    )
    .fetch_all(t.db().pool())
    .await
    .unwrap();
    assert_eq!(rows, vec![(1, "init".to_owned()), (2, "seed".to_owned())]);
    t.cleanup().await;
}

#[tokio::test]
async fn rerun_is_noop_and_new_versions_apply() {
    let t = TestDb::new(&[&ALPHA_V1]).await;
    let before: Vec<(i64, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("SELECT version, applied_at FROM kit.schema_migrations ORDER BY version")
            .fetch_all(t.db().pool())
            .await
            .unwrap();
    migrate(t.db(), &[&ALPHA_V1]).await.unwrap();
    let after: Vec<(i64, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("SELECT version, applied_at FROM kit.schema_migrations ORDER BY version")
            .fetch_all(t.db().pool())
            .await
            .unwrap();
    assert_eq!(before, after);
    assert_eq!(count(&t, "SELECT count(*) FROM alpha.things").await, 2);

    migrate(t.db(), &[&ALPHA_V3]).await.unwrap();
    assert_eq!(
        count(&t, "SELECT count(*) FROM kit.schema_migrations").await,
        3
    );
    sqlx::query("SELECT extra FROM alpha.things")
        .fetch_all(t.db().pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn changed_checksum_is_rejected() {
    let t = TestDb::new(&[&ALPHA_V1]).await;
    let err = migrate(t.db(), &[&ALPHA_TAMPERED]).await.unwrap_err();
    assert!(
        matches!(err, Error::ChecksumMismatch { version: 1, .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn removed_applied_migration_is_rejected() {
    let t = TestDb::new(&[&ALPHA_V1]).await;
    static ONLY_FIRST: ModuleMigrations = ModuleMigrations {
        schema: "alpha",
        items: &[ALPHA_V1.items[0]],
        baseline: None,
    };
    let err = migrate(t.db(), &[&ONLY_FIRST]).await.unwrap_err();
    assert!(
        matches!(err, Error::AppliedMissing { version: 2, .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_schema_used_twice_and_a_version_below_one_are_rejected() {
    static NONE: ModuleMigrations = ModuleMigrations {
        schema: "twice",
        items: &[],
        baseline: None,
    };
    static ZERO: ModuleMigrations = ModuleMigrations {
        schema: "zero",
        items: &[Migration {
            version: 0,
            name: "zero",
            sql: "SELECT 1",
        }],
        baseline: None,
    };
    let t = TestDb::new(&[]).await;
    let err = migrate(t.db(), &[&NONE, &NONE]).await.unwrap_err();
    assert!(
        matches!(&err, Error::DuplicateSchema { schema } if schema == "twice"),
        "got {err:?}"
    );
    let err = migrate(t.db(), &[&ZERO]).await.unwrap_err();
    assert!(
        matches!(err, Error::InvalidVersion { version: 0, .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn out_of_order_versions_rejected() {
    let t = TestDb::new(&[]).await;
    let err = migrate(t.db(), &[&BAD_ORDER]).await.unwrap_err();
    assert!(
        matches!(err, Error::VersionsNotIncreasing { .. }),
        "got {err:?}"
    );

    // A new migration older than an already-applied one is refused too.
    static V2_ONLY: ModuleMigrations = ModuleMigrations {
        schema: "gap",
        items: &[Migration {
            version: 2,
            name: "two",
            sql: "SELECT 1",
        }],
        baseline: None,
    };
    static V1_AND_V2: ModuleMigrations = ModuleMigrations {
        schema: "gap",
        items: &[
            Migration {
                version: 1,
                name: "one",
                sql: "SELECT 1",
            },
            Migration {
                version: 2,
                name: "two",
                sql: "SELECT 1",
            },
        ],
        baseline: None,
    };
    migrate(t.db(), &[&V2_ONLY]).await.unwrap();
    let err = migrate(t.db(), &[&V1_AND_V2]).await.unwrap_err();
    assert!(
        matches!(err, Error::PendingNotNewer { version: 1, .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn bad_schema_name_rejected() {
    let t = TestDb::new(&[]).await;
    let err = migrate(t.db(), &[&BAD_SCHEMA]).await.unwrap_err();
    assert!(matches!(err, Error::InvalidSchema(_)), "got {err:?}");
}

#[tokio::test]
async fn schemas_are_isolated() {
    let t = TestDb::new(&[&ALPHA_V1, &BETA]).await;
    assert_eq!(count(&t, "SELECT count(*) FROM alpha.things").await, 2);
    assert_eq!(count(&t, "SELECT count(*) FROM beta.things").await, 0);
    // Nothing leaked into public.
    assert_eq!(
        count(
            &t,
            "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'public'"
        )
        .await,
        0
    );
    // Each module has its own version history.
    assert_eq!(
        count(
            &t,
            "SELECT count(*) FROM kit.schema_migrations WHERE schema = 'beta'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn failed_migration_rolls_back() {
    let t = TestDb::new(&[]).await;
    let err = migrate(t.db(), &[&FAILING]).await.unwrap_err();
    assert!(
        matches!(err, Error::MigrationFailed { version: 2, .. }),
        "got {err:?}"
    );
    // Version 1 stays applied, version 2 left no trace.
    assert_eq!(
        count(
            &t,
            "SELECT count(*) FROM kit.schema_migrations WHERE schema = 'failing'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &t,
            "SELECT count(*) FROM information_schema.tables WHERE table_name = 'half'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn concurrent_migrations_are_serialized() {
    let t = TestDb::new(&[]).await;
    let mods = [&ALPHA_V1, &BETA];
    let a = migrate(t.db(), &mods);
    let b = migrate(t.db(), &mods);
    let c = migrate(t.db(), &mods);
    let (a, b, c) = tokio::join!(a, b, c);
    a.unwrap();
    b.unwrap();
    c.unwrap();
    assert_eq!(count(&t, "SELECT count(*) FROM alpha.things").await, 2);
    assert_eq!(
        count(&t, "SELECT count(*) FROM kit.schema_migrations").await,
        3
    );
}

#[tokio::test]
async fn test_db_cleans_up_on_drop_and_cleanup() {
    async fn exists(name: &str) -> bool {
        let db = kit_db::Db::from_env(1, true).await.unwrap();
        let r: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
                .bind(name)
                .fetch_one(db.pool())
                .await
                .unwrap();
        db.close().await;
        r
    }

    let t = TestDb::new(&[&ALPHA_V1]).await;
    let n1 = t.name().to_owned();
    assert!(exists(&n1).await);
    drop(t);
    // The drop waits for the server only briefly; on a busy one the database goes a little later.
    let gone = async {
        while exists(&n1).await {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), gone)
        .await
        .expect("the database is dropped");

    let t = TestDb::new(&[]).await;
    let n2 = t.name().to_owned();
    assert_ne!(n1, n2);
    assert!(exists(&n2).await);
    t.cleanup().await;
    assert!(!exists(&n2).await);
}

#[tokio::test]
async fn the_schemas_of_postgres_and_of_the_runner_are_refused() {
    static SHARED: [ModuleMigrations; 4] = [
        ModuleMigrations::new("public", &[]),
        ModuleMigrations::new("information_schema", &[]),
        ModuleMigrations::new("kit", &[]),
        ModuleMigrations::new("pg_mine", &[]),
    ];
    let t = TestDb::new(&[]).await;
    for m in &SHARED {
        assert!(migrate(t.db(), &[m]).await.is_err(), "{}", m.schema);
    }
    t.cleanup().await;
}
