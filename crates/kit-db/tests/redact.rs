//! What a log says about a failed statement.
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

use kit_db::{Redacted, describe, sqlx, testing::TestDb};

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

/// An error of a host that shows a database error as its own.
#[derive(Debug)]
struct Transparent(sqlx::Error);

impl std::fmt::Display for Transparent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Transparent {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

#[tokio::test]
async fn a_wrapped_database_error_shows_no_value_either() {
    let t = TestDb::new(&[]).await;
    let bad = sqlx::query("SELECT $1::text::int").bind("hunter2");
    let bad = bad.execute(t.db().pool()).await.unwrap_err();
    let as_text = std::io::Error::other(format!("orders: {bad}"));
    assert_eq!(describe(&as_text), "orders: error returned from database");
    assert_eq!(describe(&bad), "database error 22P02");
    assert_eq!(describe(&Transparent(bad)), "database error 22P02");

    let unread = sqlx::Error::ColumnDecode {
        index: "age".into(),
        source: "bad value hunter2".into(),
    };
    let shown = describe(&Transparent(unread));
    assert_eq!(shown, "error occurred while decoding");
    assert_eq!(describe(&std::io::Error::other("no file")), "no file");
    t.cleanup().await;
}

#[test]
fn an_error_of_json_shows_no_value() {
    let stored = serde_json::json!("hunter2");
    let bad = serde_json::from_value::<u32>(stored).unwrap_err();
    assert!(bad.to_string().contains("hunter2"), "{bad}");
    assert_eq!(
        describe(&bad),
        "JSON does not fit its type at line 0 column 0"
    );
    let as_text = std::io::Error::other(format!("step: {bad}"));
    assert_eq!(describe(&as_text), "step: invalid type");

    #[derive(Debug, serde::Deserialize)]
    enum Step {
        Amount,
    }
    assert!(matches!(
        serde_json::from_str("\"Amount\""),
        Ok(Step::Amount)
    ));
    let bad = serde_json::from_str::<Step>("\"hunter2\"").unwrap_err();
    let as_text = std::io::Error::other(bad.to_string());
    assert_eq!(describe(&as_text), "unknown variant");
    let cut = serde_json::from_str::<Step>("\"hunt").unwrap_err();
    assert_eq!(describe(&cut), "JSON ends too early at line 1 column 5");
}
