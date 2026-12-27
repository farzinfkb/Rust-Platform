use crate::csv::CsvLine;
use kit_db::{Uuid, sqlx, testing::TestDb};

use super::{ALL_ROWS, Row, write_line};

/// The bytes of the staff ledger export.
#[test]
fn a_ledger_line_is_written_exactly() {
    let at = "2026-12-13T09:30:00.987654Z".parse().expect("instant");
    let mut line = CsvLine::default();
    let mut row: Row = (
        Uuid::nil(),
        at,
        Uuid::nil(),
        "topup".to_owned(),
        500_000,
        "IRR".to_owned(),
        Some(1_500_000),
        "payment".to_owned(),
        Uuid::nil(),
        None,
        Some("=شارژ، \"دستی\", ۱".to_owned()),
    );
    write_line(&mut line, &row).expect("line");
    let id = "00000000-0000-0000-0000-000000000000";
    assert_eq!(
        line.as_row()[0],
        format!(
            "{id},2026-12-13T09:30:00Z,{id},topup,500000,IRR,1500000,payment,{id},,\
             \"'=شارژ، \"\"دستی\"\", ۱\""
        )
    );
    // The buffer is reused: empty optional cells keep their places.
    (row.6, row.9, row.10) = (None, Some(Uuid::nil()), None);
    write_line(&mut line, &row).expect("line");
    assert_eq!(
        line.as_row()[0],
        format!("{id},2026-12-13T09:30:00Z,{id},topup,500000,IRR,,payment,{id},{id},")
    );
}

/// A day of a long ledger is found through the range in both tables.
#[tokio::test]
async fn a_short_range_of_every_wallet_reads_no_table_from_end_to_end() {
    let t = TestDb::new(&[&crate::MIGRATIONS]).await;
    let mut tx = t.db().pool().begin().await.expect("begin");
    for seed in [
        "INSERT INTO wallet.accounts (id, owner_id, kind, currency)
         SELECT gen_random_uuid(), gen_random_uuid(), 'user', 'IRR' FROM generate_series(1, 2)",
        "INSERT INTO wallet.transactions (id, kind, subject_kind, subject_id, idempotency_key, created_at)
         SELECT gen_random_uuid(), 'transfer', 'test', gen_random_uuid(), 'seed:' || g,
                '2026-01-01Z'::timestamptz + g * interval '15 minutes'
           FROM generate_series(1, 20000) g",
        "INSERT INTO wallet.entries (id, transaction_id, account_id, amount, currency, created_at)
         SELECT gen_random_uuid(), t.id, a.id, a.amount, 'IRR', t.created_at
           FROM wallet.transactions t
          CROSS JOIN (SELECT id, 2 * row_number() OVER () - 3 AS amount FROM wallet.accounts) a",
    ] {
        sqlx::query(seed).execute(&mut *tx).await.expect("seed");
    }
    tx.commit().await.expect("commit");
    for table in [
        "ANALYZE wallet.transactions",
        "ANALYZE wallet.entries",
        "ANALYZE wallet.accounts",
    ] {
        sqlx::query(table)
            .execute(t.db().pool())
            .await
            .expect("analyze");
    }
    // With the values and, as after a few runs of a prepared statement, without them.
    for mode in ["force_custom_plan", "force_generic_plan"] {
        let mut tx = t.db().pool().begin().await.expect("begin");
        let prepare = format!(
            "SET LOCAL plan_cache_mode = {mode};
             PREPARE {mode} (uuid, timestamptz, timestamptz, bigint) AS {ALL_ROWS}"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(prepare))
            .execute(&mut *tx)
            .await
            .expect("prepare");
        let explain = format!("EXPLAIN EXECUTE {mode} (NULL, '2026-02-01Z', '2026-02-02Z', 50001)");
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(explain))
            .fetch_all(&mut *tx)
            .await
            .expect("plan");
        let plan = plan.join("\n");
        assert!(!plan.contains("Seq Scan on transactions"), "{plan}");
        assert!(!plan.contains("Seq Scan on entries"), "{plan}");
        assert_eq!(
            plan.matches("Index Cond: ((created_at >=").count(),
            2,
            "{mode}: {plan}"
        );
    }
    t.cleanup().await;
}
