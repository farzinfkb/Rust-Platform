//! Report ranges at the edges of what Postgres and the API accept.

#![cfg(feature = "testing")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use kit_db::report_range::{ResolveError, resolve, supported_year};
use kit_db::testing::TestDb;

#[tokio::test]
async fn years_outside_1_to_9999_are_refused_as_validation() {
    let t = TestDb::new(&[]).await;
    let mut conn = t.db().pool().acquire().await.unwrap();
    let ok = "2026-12-14";
    for bad in [
        "+262000-01-01",
        "+10000-01-01",
        "0000-12-31",
        "-0001-01-01",
        "-9000-01-01",
        "0000-06-01T00:00:00Z",
        // In UTC these fall outside.
        "9999-12-31T23:59:59-01:00",
        "0001-01-01T00:00:00+01:00",
    ] {
        for (from, to, field) in [
            (Some(bad), Some(ok), "from"),
            (Some(ok), Some(bad), "to"),
            (None, Some(bad), "to"),
        ] {
            match resolve(&mut conn, from, to).await {
                Err(ResolveError::Range(e)) => {
                    assert_eq!((e.field, e.code), (field, "field_invalid"), "{bad}");
                }
                other => panic!("{bad} as {field}: {other:?}"),
            }
        }
    }
    // The outermost accepted years work, the default start included.
    for edge in ["0001-01-01", "9999-12-31", "9999-12-31T23:59:59Z"] {
        resolve(&mut conn, None, Some(edge)).await.unwrap();
    }
    drop(conn);
    t.cleanup().await;
}

#[test]
fn supported_years_have_exact_edges() {
    for (year, want) in [(0, false), (1, true), (9999, true), (10_000, false)] {
        let d = chrono::NaiveDate::from_ymd_opt(year, 6, 1).unwrap();
        assert_eq!(supported_year(&d), want, "{year}");
    }
}
