//! Date ranges of admin reports (decisions: "Admin reports").
//!
//! Reports take `from` and `to` as either a calendar date (`2026-12-14`, read in Asia/Tehran:
//! the instant is that day's local midnight) or an RFC 3339 instant. The range is half-open,
//! `[from, to)`. Defaults: `to` = the start of tomorrow in Tehran, `from` = 30 days before `to`.
//! At most [`MAX_RANGE_DAYS`] days. Local midnights are computed by Postgres so historic
//! daylight-saving rules (Iran dropped DST in 2022) stay right.

use chrono::{DateTime, Duration, NaiveDate, Utc};
use sqlx::PgConnection;

/// The time zone reports bucket and default in.
pub const REPORT_TZ: &str = "Asia/Tehran";
/// Longest range a report accepts.
pub const MAX_RANGE_DAYS: i64 = 400;
/// Length of the default range.
pub const DEFAULT_RANGE_DAYS: i64 = 30;

/// A resolved report range: `from` inclusive, `to` exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportRange {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

/// Why a range was refused; map to a 422 with `field` and `code` (`field_invalid`,
/// `range_too_large`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeError {
    pub field: &'static str,
    pub code: &'static str,
}

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("invalid report range: {} {}", .0.field, .0.code)]
    Range(RangeError),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

enum Bound {
    Day(NaiveDate),
    At(DateTime<Utc>),
}

fn parse(field: &'static str, raw: Option<&str>) -> Result<Option<Bound>, RangeError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(Some(Bound::Day(d)));
    }
    DateTime::parse_from_rfc3339(s)
        .map(|t| Some(Bound::At(t.with_timezone(&Utc))))
        .map_err(|_| RangeError {
            field,
            code: "field_invalid",
        })
}

async fn local_midnight(
    conn: &mut PgConnection,
    d: NaiveDate,
) -> Result<DateTime<Utc>, sqlx::Error> {
    sqlx::query_scalar("SELECT ($1::date)::timestamp AT TIME ZONE 'Asia/Tehran'")
        .bind(d)
        .fetch_one(conn)
        .await
}

/// `at` minus `days` calendar days of Tehran wall-clock time.
async fn minus_local_days(
    conn: &mut PgConnection,
    at: DateTime<Utc>,
    days: i64,
) -> Result<DateTime<Utc>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT (($1::timestamptz AT TIME ZONE 'Asia/Tehran') - make_interval(days => $2::int))
                AT TIME ZONE 'Asia/Tehran'",
    )
    .bind(at)
    .bind(days as i32)
    .fetch_one(conn)
    .await
}

/// Reads the raw `from`/`to` query values into a range (see the module docs).
pub async fn resolve(
    conn: &mut PgConnection,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<ReportRange, ResolveError> {
    let from_b = parse("from", from).map_err(ResolveError::Range)?;
    let to_b = parse("to", to).map_err(ResolveError::Range)?;
    let to = match to_b {
        Some(Bound::At(t)) => t,
        Some(Bound::Day(d)) => local_midnight(conn, d).await?,
        None => {
            let today: NaiveDate =
                sqlx::query_scalar("SELECT (now() AT TIME ZONE 'Asia/Tehran')::date")
                    .fetch_one(&mut *conn)
                    .await?;
            local_midnight(conn, today + Duration::days(1)).await?
        }
    };
    let from = match from_b {
        Some(Bound::At(t)) => t,
        Some(Bound::Day(d)) => local_midnight(conn, d).await?,
        None => minus_local_days(conn, to, DEFAULT_RANGE_DAYS).await?,
    };
    if from >= to {
        return Err(ResolveError::Range(RangeError {
            field: "to",
            code: "field_invalid",
        }));
    }
    // A little slack: a local day is 23 to 25 hours in historic daylight-saving weeks.
    if to - from > Duration::days(MAX_RANGE_DAYS) + Duration::hours(2) {
        return Err(ResolveError::Range(RangeError {
            field: "from",
            code: "range_too_large",
        }));
    }
    Ok(ReportRange { from, to })
}
