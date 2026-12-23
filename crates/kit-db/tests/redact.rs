//! What a log says about a failed statement.
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

use kit_db::{Redacted, sqlx, testing::TestDb};

#[tokio::test]
async fn a_log_line_names_the_cause_and_no_value() {
    let t = TestDb::new(&[]).await;
    let pool = t.db().pool();
    let bad = sqlx::query("SELECT $1::text::int").bind("hunter2");
    let bad = bad.execute(pool).await.unwrap_err();
    assert!(bad.to_string().contains("hunter2"), "{bad}");
    assert_eq!(Redacted(&bad).to_string(), "database error 22P02");
    assert_eq!(format!("{:?}", Redacted(&bad)), "database error 22P02");

    sqlx::query("CREATE TABLE people (name text CONSTRAINT people_name UNIQUE)")
        .execute(pool)
        .await
        .unwrap();
    let twice = sqlx::query("INSERT INTO people VALUES ('hunter2'), ('hunter2')");
    let twice = twice.execute(pool).await.unwrap_err();
    assert_eq!(
        Redacted(&twice).to_string(),
        "database error 23505, constraint people_name, table people"
    );
    assert_eq!(
        Redacted(&sqlx::Error::PoolTimedOut).to_string(),
        sqlx::Error::PoolTimedOut.to_string()
    );
    t.cleanup().await;
}
