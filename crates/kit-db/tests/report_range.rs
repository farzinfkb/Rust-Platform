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

#[tokio::test]
async fn ranges_resolve_to_exact_instants() {
    let t = TestDb::new(&[]).await;
    let mut conn = t.db().pool().acquire().await.unwrap();
    for (from, to, want) in [
        // Tehran is +03:30 since 2022.
        (
            Some("2026-12-01"),
            Some("2026-12-14"),
            Ok(("2026-11-30T20:30:00Z", "2026-12-13T20:30:00Z")),
        ),
        // Thirty days by default.
        (
            None,
            Some("2026-12-14"),
            Ok(("2026-11-13T20:30:00Z", "2026-12-13T20:30:00Z")),
        ),
        // Summer time (+04:30) at the end and not at the start: thirty local days.
        (
            None,
            Some("2021-04-01"),
            Ok(("2021-03-01T20:30:00Z", "2021-03-31T19:30:00Z")),
        ),
        // Instants are taken as they are, whatever their offset.
        (
            Some("2026-12-01T10:00:00+02:00"),
            Some("2026-12-01T09:00:00Z"),
            Ok(("2026-12-01T08:00:00Z", "2026-12-01T09:00:00Z")),
        ),
        // 400 days are the most, and an empty or reversed range is none.
        (
            Some("2025-01-01"),
            Some("2026-02-05"),
            Ok(("2024-12-31T20:30:00Z", "2026-02-04T20:30:00Z")),
        ),
        (
            Some("2025-01-01"),
            Some("2026-02-06"),
            Err(("from", "range_too_large")),
        ),
        (
            Some("2026-12-14"),
            Some("2026-12-14"),
            Err(("to", "field_invalid")),
        ),
        (
            Some("2026-12-15"),
            Some("2026-12-14"),
            Err(("to", "field_invalid")),
        ),
        // Without an end, the start is what the caller has to change.
        (Some("2999-01-01"), None, Err(("from", "field_invalid"))),
    ] {
        let got = match resolve(&mut conn, from, to).await {
            Ok(r) => Ok((r.from, r.to)),
            Err(ResolveError::Range(e)) => Err((e.field, e.code)),
            Err(e) => panic!("{e}"),
        };
        let at = |s: &str| s.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
        assert_eq!(got, want.map(|(f, t)| (at(f), at(t))), "{from:?} {to:?}");
    }
    // Without anything: up to the end of today in Tehran.
    let r = resolve(&mut conn, None, None).await.unwrap();
    let now = chrono::Utc::now();
    assert!(r.to > now && r.to - now <= chrono::Duration::hours(24));
    assert_eq!(r.to - r.from, chrono::Duration::days(30));
    drop(conn);
    t.cleanup().await;
}
