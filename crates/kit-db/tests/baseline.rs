//! Module baselines: when they apply, and how they differ from the full history.

#![cfg(feature = "testing")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use kit_db::testing::{TestDb, baseline_diff, schema_snapshot};
use kit_db::{Error, Migration, ModuleMigrations, migrate};

/// History: v1 creates a table with an app-specific CHECK and seeds a shop row; v2 adds a column;
/// v3 (after the baseline) adds an index.
const ITEMS: &[Migration] = &[
    Migration {
        version: 1,
        name: "init",
        sql: "CREATE TABLE groups (key text PRIMARY KEY CHECK (key IN ('brand', 'contact')), doc jsonb NOT NULL DEFAULT '{}');
              INSERT INTO groups (key) VALUES ('brand');",
    },
    Migration {
        version: 2,
        name: "version",
        sql: "ALTER TABLE groups ADD COLUMN version bigint NOT NULL DEFAULT 1;",
    },
    Migration {
        version: 3,
        name: "index",
        sql: "CREATE INDEX groups_version ON groups (version);",
    },
];

/// Generic squash of v1..v2: no CHECK, no seed row.
const BASE: &str = "CREATE TABLE groups (key text PRIMARY KEY, doc jsonb NOT NULL DEFAULT '{}', version bigint NOT NULL DEFAULT 1);";

static SETTINGS: ModuleMigrations = ModuleMigrations::new("gset", ITEMS).with_baseline(2, BASE);
static SETTINGS_HISTORY: ModuleMigrations = ModuleMigrations::new("gset", ITEMS);

async fn recorded(t: &TestDb) -> Vec<(i64, bool)> {
    sqlx::query_as(
        "SELECT version, baseline FROM kit.schema_migrations WHERE schema = 'gset' ORDER BY version",
    )
    .fetch_all(t.db().pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn fresh_schema_uses_baseline_then_remaining_items() {
    let t = TestDb::new(&[&SETTINGS]).await;
    assert_eq!(recorded(&t).await, vec![(1, true), (2, true), (3, false)]);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM gset.groups")
        .fetch_one(t.db().pool())
        .await
        .unwrap();
    assert_eq!(rows, 0, "baseline seeds nothing");
    // Rerun is a no-op and checksums of recorded versions verify.
    migrate(t.db(), &[&SETTINGS]).await.unwrap();
    t.cleanup().await;
}

#[tokio::test]
async fn existing_schema_ignores_baseline() {
    // A database that already ran v1 under the old declaration keeps its history.
    static V1: ModuleMigrations = ModuleMigrations::new("gset", ITEMS.split_at(1).0);
    let t = TestDb::new(&[&V1]).await;
    migrate(t.db(), &[&SETTINGS]).await.unwrap();
    assert_eq!(recorded(&t).await, vec![(1, false), (2, false), (3, false)]);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM gset.groups")
        .fetch_one(t.db().pool())
        .await
        .unwrap();
    assert_eq!(rows, 1, "old seed row stays");
    t.cleanup().await;
}

#[tokio::test]
async fn baseline_must_name_a_declared_version() {
    static BAD: ModuleMigrations = ModuleMigrations::new("gset", ITEMS).with_baseline(7, BASE);
    let t = TestDb::new(&[]).await;
    let err = migrate(t.db(), &[&BAD]).await.unwrap_err();
    assert!(
        matches!(err, Error::InvalidBaseline { upto: 7, .. }),
        "got {err:?}"
    );
    t.cleanup().await;
}

#[tokio::test]
async fn diff_reports_only_the_documented_differences() {
    let d = baseline_diff(&SETTINGS, &[]).await;
    assert!(d.only_baseline.is_empty(), "{:?}", d.only_baseline);
    assert_eq!(d.only_history.len(), 1, "{:?}", d.only_history);
    assert!(d.only_history[0].starts_with("constraint groups CHECK"));
    assert_eq!(d.rows, vec![("groups".to_owned(), 1, 0)]);
}

#[tokio::test]
async fn snapshot_sees_real_schema_changes() {
    let a = TestDb::new(&[&SETTINGS_HISTORY]).await;
    let before = schema_snapshot(a.db(), "gset").await;
    assert!(
        before
            .iter()
            .any(|l| l.starts_with("index CREATE INDEX groups_version"))
    );
    sqlx::query("ALTER TABLE gset.groups ALTER COLUMN doc DROP DEFAULT")
        .execute(a.db().pool())
        .await
        .unwrap();
    assert_ne!(before, schema_snapshot(a.db(), "gset").await);
    a.cleanup().await;
}
