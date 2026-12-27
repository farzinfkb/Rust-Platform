//! One CSV line built in a reused buffer: an export writes tens of thousands of rows, and a
//! `String` per cell was most of its allocations. Cell escaping stays `kit_http::csv::text`.

use std::fmt::{Display, Write as _};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use futures_util::{Stream, TryStreamExt};
use kit_http::csv::Sink;

/// The `chrono` format of a UTC instant in an export (`2026-12-13T09:30:00Z`), written without
/// building a `String` first.
pub(crate) const CSV_INSTANT: &str = "%Y-%m-%dT%H:%M:%SZ";

/// The calendar day in Tehran, the day of the reports. Iran has had no daylight saving since 2022, so a
/// fixed offset is right for "now".
fn tehran_day(now: DateTime<Utc>) -> NaiveDate {
    (now + Duration::minutes(3 * 60 + 30)).date_naive()
}

/// The day in an export's file name: the Tehran day, as the reports count days.
pub(crate) fn file_day(now: DateTime<Utc>) -> String {
    tehran_day(now).format("%Y%m%d").to_string()
}

/// A line under construction, without its CRLF. [`CsvLine::clear`] keeps the capacity.
#[derive(Debug, Default)]
pub(crate) struct CsvLine {
    line: String,
    cells: usize,
}

impl CsvLine {
    pub(crate) fn clear(&mut self) {
        self.line.clear();
        self.cells = 0;
    }

    fn separate(&mut self) {
        if self.cells > 0 {
            self.line.push(',');
        }
        self.cells += 1;
    }

    /// A number, id or instant, written as it is. Text must go through [`CsvLine::text`].
    pub(crate) fn cell(&mut self, value: impl Display) -> &mut Self {
        self.separate();
        // Writing into a `String` cannot fail.
        let _ = write!(self.line, "{value}");
        self
    }

    /// [`CsvLine::cell`], or an empty cell for `None`.
    pub(crate) fn opt(&mut self, value: Option<impl Display>) -> &mut Self {
        match value {
            Some(v) => self.cell(v),
            None => {
                self.separate();
                self
            }
        }
    }

    /// A text cell: formula-safe and quoted.
    pub(crate) fn text(&mut self, value: &str) -> &mut Self {
        self.separate();
        self.line.push_str(&kit_http::csv::text(value));
        self
    }

    /// The line as `kit_http::csv::Sink::row` takes it: one already-joined cell.
    pub(crate) fn as_row(&self) -> &[String] {
        std::slice::from_ref(&self.line)
    }
}

/// Writes `rows` to `sink`, at most `max` of them; `export` names the file in the log. The query asks
/// for one row more than `max`: getting it means the file would be cut, so the transfer is broken
/// instead, as it is by a database error or a row that `write` refuses with `None`. `Some(rows
/// written)` when the file is complete.
pub(crate) async fn send_rows<T: Send>(
    mut sink: Sink,
    mut rows: impl Stream<Item = Result<T, kit_db::sqlx::Error>> + Unpin + Send,
    max: i64,
    export: &'static str,
    write: impl Fn(&mut CsvLine, &T) -> Option<()> + Send,
) -> Option<u64> {
    let max = u64::try_from(max).unwrap_or(0);
    let mut line = CsvLine::default();
    loop {
        match rows.try_next().await {
            Ok(Some(_)) if sink.rows() >= max => {
                tracing::warn!(export, "export grew past the row cap while streaming");
                break;
            }
            Ok(Some(row)) => {
                if write(&mut line, &row).is_none() {
                    tracing::error!(export, "export: a row could not be written");
                    break;
                }
                if !sink.row(line.as_row()).await {
                    return None; // the client went away
                }
            }
            Ok(None) => return Some(sink.finish().await),
            Err(e) => {
                tracing::error!(export, error = %kit_db::Redacted(&e), "export failed");
                break;
            }
        }
    }
    sink.abort().await;
    None
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt as _;

    use super::{CsvLine, file_day, send_rows};

    #[test]
    fn a_file_name_carries_the_tehran_day() {
        let at = |s: &str| file_day(s.parse().expect("instant"));
        assert_eq!(at("2026-12-13T20:29:59Z"), "20261213");
        assert_eq!(at("2026-12-13T20:30:00Z"), "20261214");
    }

    /// The count before the download can be overtaken by new rows: the file must break, never
    /// lose the last ones quietly.
    #[tokio::test]
    async fn a_row_past_the_cap_or_refused_breaks_the_download_instead_of_cutting_it() {
        let download = |rows: u64, refused: u64| {
            kit_http::csv::stream("x", "n", "20260101", move |sink| async move {
                let rows =
                    futures_util::stream::iter((1..=rows).map(Ok::<u64, kit_db::sqlx::Error>));
                send_rows(sink, rows, 2, "test", |line, n| {
                    line.clear();
                    line.cell(n);
                    (*n != refused).then_some(())
                })
                .await;
            })
            .into_body()
            .collect()
        };
        let full = download(2, 0).await.expect("complete").to_bytes();
        assert_eq!(full, "\u{feff}n\r\n1\r\n2\r\n".as_bytes());
        assert!(download(3, 0).await.is_err());
        assert!(download(2, 2).await.is_err());
    }

    #[test]
    fn a_line_is_the_cells_joined_like_the_sink_joins_them() {
        let mut line = CsvLine::default();
        for _ in 0..2 {
            line.clear();
            // Empty cells first and last keep their commas.
            line.opt(None::<u8>)
                .cell(-300_000_i64)
                .text("اشتراک، \"ویژه\", ۱")
                .text("=1+1")
                .text("")
                .opt(Some("x"));
            let cells = [
                String::new(),
                "-300000".to_owned(),
                kit_http::csv::text("اشتراک، \"ویژه\", ۱"),
                kit_http::csv::text("=1+1"),
                String::new(),
                "x".to_owned(),
            ];
            assert_eq!(line.line, cells.join(","));
            assert_eq!(line.as_row().join(","), cells.join(","));
        }
    }
}
