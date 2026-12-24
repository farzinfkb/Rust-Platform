//! Key rotation over a real table. A "sealed" value is the byte of its key followed by the text.

#![cfg(feature = "testing")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use kit_db::reseal::{Blob, ResealError, ResealReport, Table, run};
use kit_db::testing::TestDb;
use kit_db::{Migration, ModuleMigrations, Uuid, new_id, sqlx};

static VAULT: ModuleMigrations = ModuleMigrations::new(
    "vault",
    &[Migration {
        version: 1,
        name: "init",
        sql: "CREATE TABLE secrets (
                  id uuid PRIMARY KEY, a bytea UNIQUE, b bytea CHECK (b <> '\\x02626164')
              );",
    }],
);

const OLD: u8 = 1;
const NEW: u8 = 2;
const LOST: u8 = 9;

fn seal(key: u8, text: &str) -> Vec<u8> {
    [&[key], text.as_bytes()].concat()
}

fn open(key: u8, sealed: &[u8]) -> Option<Vec<u8>> {
    let (first, text) = sealed.split_first()?;
    (*first == key).then(|| text.to_vec())
}

struct Secrets {
    select: &'static str,
    update: &'static str,
}

const SECRETS: Secrets = Secrets {
    select: "SELECT id, a, b FROM vault.secrets WHERE (a IS NOT NULL OR b IS NOT NULL) AND id > $1
          ORDER BY id LIMIT $2 FOR UPDATE",
    update: "UPDATE vault.secrets SET a = COALESCE($2, a), b = COALESCE($3, b) WHERE id = $1",
};

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    a: Option<Vec<u8>>,
    b: Option<Vec<u8>>,
}

impl Table for Secrets {
    type Row = Row;

    fn select(&self) -> &'static str {
        self.select
    }

    fn update(&self) -> &'static str {
        self.update
    }

    fn id(row: &Row) -> Uuid {
        row.id
    }

    fn plan(&self, row: &Row) -> Vec<Blob> {
        [&row.a, &row.b]
            .map(|stored| {
                Blob::decide(
                    stored.as_deref(),
                    |s| open(NEW, s).is_some(),
                    |s| open(OLD, s),
                    |text| Some([&[NEW], text.as_slice()].concat()),
                )
            })
            .into()
    }
}

type Stored = (Option<Vec<u8>>, Option<Vec<u8>>);

async fn insert(t: &TestDb, a: Option<Vec<u8>>, b: Option<Vec<u8>>) -> Uuid {
    let id = new_id();
    sqlx::query("INSERT INTO vault.secrets (id, a, b) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(a)
        .bind(b)
        .execute(t.db().pool())
        .await
        .unwrap();
    id
}

async fn stored(t: &TestDb, id: Uuid) -> Stored {
    sqlx::query_as("SELECT a, b FROM vault.secrets WHERE id = $1")
        .bind(id)
        .fetch_one(t.db().pool())
        .await
        .unwrap()
}

fn counts(scanned: u64, resealed: u64, already_new: u64, failed: u64) -> ResealReport {
    ResealReport {
        scanned,
        resealed,
        already_new,
        failed,
    }
}

#[tokio::test]
async fn every_row_is_resealed_once_and_a_dry_run_writes_nothing() {
    let t = TestDb::new(&[&VAULT]).await;
    let mut ids = Vec::new();
    for i in 0..5 {
        let (a, b) = (format!("a{i}"), format!("b{i}"));
        ids.push(insert(&t, Some(seal(OLD, &a)), Some(seal(OLD, &b))).await);
    }
    insert(&t, None, None).await;
    let before = stored(&t, ids[0]).await;

    // The last batch is short, full, the only one, and the smallest there is.
    for batch in [2, 5, 100, 0] {
        let dry = run(t.db(), &SECRETS, batch, true).await.unwrap();
        assert_eq!(dry, counts(5, 5, 0, 0), "batch {batch}");
    }
    assert_eq!(stored(&t, ids[0]).await, before);

    let report = run(t.db(), &SECRETS, 2, false).await.unwrap();
    assert_eq!(report, counts(5, 5, 0, 0));
    for (i, id) in ids.iter().enumerate() {
        let expected = (
            Some(seal(NEW, &format!("a{i}"))),
            Some(seal(NEW, &format!("b{i}"))),
        );
        assert_eq!(stored(&t, *id).await, expected);
    }

    let again = run(t.db(), &SECRETS, 2, false).await.unwrap();
    assert_eq!(again, counts(5, 0, 5, 0));
    t.cleanup().await;
}

#[tokio::test]
async fn a_value_that_opens_with_neither_key_is_kept_and_the_rest_is_done() {
    let t = TestDb::new(&[&VAULT]).await;
    let half = insert(&t, Some(seal(OLD, "a")), Some(seal(LOST, "b"))).await;
    let lost = insert(&t, Some(seal(LOST, "c")), None).await;
    let good = insert(&t, None, Some(seal(OLD, "d"))).await;

    let dry = run(t.db(), &SECRETS, 10, true).await.unwrap();
    assert_eq!(dry, counts(3, 1, 0, 2));
    let report = run(t.db(), &SECRETS, 10, false).await.unwrap();
    assert_eq!(report, counts(3, 1, 0, 2));
    let expected = (Some(seal(NEW, "a")), Some(seal(LOST, "b")));
    assert_eq!(stored(&t, half).await, expected);
    assert_eq!(stored(&t, lost).await, (Some(seal(LOST, "c")), None));
    assert_eq!(stored(&t, good).await, (None, Some(seal(NEW, "d"))));

    let again = run(t.db(), &SECRETS, 10, false).await.unwrap();
    assert_eq!(again, counts(3, 0, 1, 2));
    t.cleanup().await;
}

#[tokio::test]
async fn a_row_that_a_unique_index_refuses_does_not_hold_up_its_batch() {
    let t = TestDb::new(&[&VAULT]).await;
    let first = insert(&t, Some(seal(OLD, "x")), None).await;
    // The new value of this one exists already, in the row after it.
    let twin = insert(&t, Some(seal(OLD, "same")), None).await;
    insert(&t, Some(seal(NEW, "same")), None).await;
    // Refused as well, but it had failed before: it counts once.
    let both = insert(&t, Some(seal(OLD, "other")), Some(seal(LOST, "b"))).await;
    insert(&t, Some(seal(NEW, "other")), None).await;
    let last = insert(&t, Some(seal(OLD, "y")), None).await;

    let report = run(t.db(), &SECRETS, 10, false).await.unwrap();
    assert_eq!(report, counts(6, 2, 2, 2));
    assert_eq!(stored(&t, first).await.0, Some(seal(NEW, "x")));
    assert_eq!(stored(&t, twin).await.0, Some(seal(OLD, "same")));
    assert_eq!(stored(&t, both).await.0, Some(seal(OLD, "other")));
    assert_eq!(stored(&t, last).await.0, Some(seal(NEW, "y")));
    t.cleanup().await;
}

#[tokio::test]
async fn another_error_stops_the_run_without_showing_a_value_and_keeps_the_batches_before() {
    let t = TestDb::new(&[&VAULT]).await;
    let done = insert(&t, Some(seal(OLD, "a")), None).await;
    insert(&t, Some(seal(OLD, "b")), None).await;
    let same_batch = insert(&t, Some(seal(OLD, "c")), None).await;
    // The check of the table refuses what this one becomes.
    let refused = insert(&t, None, Some(seal(OLD, "bad"))).await;

    let error = run(t.db(), &SECRETS, 2, false).await.unwrap_err();
    assert!(matches!(error, ResealError::Db(_)));
    assert_eq!(
        error.to_string(),
        "database error 23514, constraint secrets_b_check, table secrets"
    );
    assert_eq!(stored(&t, done).await.0, Some(seal(NEW, "a")));
    assert_eq!(stored(&t, same_batch).await.0, Some(seal(OLD, "c")));
    assert_eq!(stored(&t, refused).await.1, Some(seal(OLD, "bad")));
    t.cleanup().await;
}

#[tokio::test]
async fn an_update_that_does_not_fit_the_table_stops_the_run_and_writes_nothing() {
    let t = TestDb::new(&[&VAULT]).await;
    let one = insert(&t, Some(seal(OLD, "a")), None).await;
    let two = insert(&t, Some(seal(OLD, "b")), None).await;
    let before = (stored(&t, one).await, stored(&t, two).await);

    let rows = "the update did not write exactly one row";
    let parameters = "the update does not take the id and one parameter for each value";
    for (update, problem) in [
        // Every row, which would give one the value of the other.
        (
            "UPDATE vault.secrets SET b = COALESCE($2::bytea, $3) WHERE $1::uuid IS NOT NULL",
            rows,
        ),
        // None.
        (
            "UPDATE vault.secrets SET a = $2, b = $3 WHERE id = $1 AND false",
            rows,
        ),
        // The second value is forgotten; Postgres itself would take it.
        (
            "UPDATE vault.secrets SET a = COALESCE($2, a) WHERE id = $1",
            parameters,
        ),
    ] {
        let error = run(t.db(), &Secrets { update, ..SECRETS }, 10, false).await;
        assert_eq!(error, Err(ResealError::Table(problem)), "{update}");
        assert_eq!((stored(&t, one).await, stored(&t, two).await), before);
    }
    t.cleanup().await;
}

#[tokio::test]
async fn a_row_being_written_by_another_transaction_is_waited_for() {
    let t = TestDb::new(&[&VAULT]).await;
    let id = insert(&t, Some(seal(OLD, "before")), None).await;
    let mut other = t.db().pool().begin().await.unwrap();
    sqlx::query("UPDATE vault.secrets SET a = $2 WHERE id = $1")
        .bind(id)
        .bind(seal(OLD, "after"))
        .execute(&mut *other)
        .await
        .unwrap();
    let release = async {
        // Until the run waits for the row.
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock')",
            )
            .fetch_one(t.db().pool())
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        other.commit().await.unwrap();
    };
    let (report, ()) = tokio::join!(run(t.db(), &SECRETS, 10, false), release);
    assert_eq!(report.unwrap(), counts(1, 1, 0, 0));
    assert_eq!(stored(&t, id).await.0, Some(seal(NEW, "after")));
    t.cleanup().await;
}

#[tokio::test]
async fn a_select_that_would_skip_or_repeat_rows_stops_the_run() {
    let t = TestDb::new(&[&VAULT]).await;
    for text in ["a", "b", "c"] {
        insert(&t, Some(seal(OLD, text)), None).await;
    }
    for select in [
        // Backwards: the lower ids would never be read.
        "SELECT id, a, b FROM vault.secrets WHERE id > $1 ORDER BY id DESC LIMIT $2 FOR UPDATE",
        // From the start every time: the run would not end.
        "SELECT id, a, b FROM vault.secrets WHERE $1::uuid IS NOT NULL ORDER BY id LIMIT $2 FOR UPDATE",
    ] {
        let error = run(t.db(), &Secrets { select, ..SECRETS }, 2, true).await;
        assert!(matches!(error, Err(ResealError::Table(_))), "{error:?}");
    }
    t.cleanup().await;
}
