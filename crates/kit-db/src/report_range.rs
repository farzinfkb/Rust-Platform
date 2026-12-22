//! Date ranges of admin reports (decisions: "Admin reports").
//!
//! Reports take `from` and `to` as either a calendar date (`2026-12-14`, read in Asia/Tehran:
//! the instant is that day's local midnight) or an RFC 3339 instant. The range is half-open,
//! `[from, to)`. Defaults: `to` = the start of tomorrow in Tehran, `from` = 30 days before `to`.
//! At most [`MAX_RANGE_DAYS`] days. Local midnights are computed by Postgres so historic
//! daylight-saving rules (Iran dropped DST in 2022) stay right. Years outside 1 to 9999 are
//! refused ([`supported_year`]).

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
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
    /// Start of the range, inclusive.
    pub from: DateTime<Utc>,
    /// End of the range, exclusive.
    pub to: DateTime<Utc>,
}

/// Why a range was refused; map to a 422 with `field` and `code` (`field_invalid`,
/// `range_too_large`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeError {
    /// The query parameter at fault: `"from"` or `"to"`.
    pub field: &'static str,
    /// Error code: `"field_invalid"` (unparsable, or `from` not before `to`) or `"range_too_large"`.
    pub code: &'static str,
}

/// Failure of [`resolve`].
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    /// The input was refused; the caller's fault.
    #[error("invalid report range: {} {}", .0.field, .0.code)]
    Range(RangeError),
    /// A query computing local dates failed.
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Whether a date or instant from outside lies in the years 1 to 9999. Chrono reads far more than
/// Postgres can store, so an unchecked value turns into a database error instead of a refusal.
/// Also meant for the timestamps inside cursors.
#[must_use]
pub fn supported_year(at: &impl Datelike) -> bool {
    (1..=9999).contains(&at.year())
}

enum Bound {
    Day(NaiveDate),
    At(DateTime<Utc>),
}

fn parse(field: &'static str, raw: Option<&str>) -> Result<Option<Bound>, RangeError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let invalid = RangeError {
        field,
        code: "field_invalid",
    };
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return supported_year(&d)
            .then_some(Some(Bound::Day(d)))
            .ok_or(invalid);
    }
    let at = DateTime::parse_from_rfc3339(s)
        .map_err(|_| invalid)?
        .with_timezone(&Utc);
    supported_year(&at)
        .then_some(Some(Bound::At(at)))
        .ok_or(invalid)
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
    let ends_today = to_b.is_none();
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
            // The caller can only change what they sent.
            field: if ends_today { "from" } else { "to" },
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
