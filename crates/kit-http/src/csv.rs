//! Streamed CSV downloads (orders export, report exports, ledger export).
//!
//! * UTF-8 with a BOM (spreadsheets then read Persian text correctly), CRLF lines,
//!   `Content-Disposition: attachment`, `Cache-Control: no-store`, `nosniff`.
//! * [`text`] neutralises formula injection: a text cell that starts with `=`, `+`, `-`, `@` (or one of
//!   their full-width forms), tab, CR or LF gets a leading `'`. Numbers and timestamps are written as they are (a negative
//!   amount must stay a number), so only pass text through [`text`] and only numbers, ids and
//!   instants without it.
//! * The producer runs in its own task and writes through a bounded channel: a slow client slows
//!   the query, a gone client or one that reads nothing for [`SEND_TIMEOUT`] stops it, and a
//!   failure mid-stream aborts the response (never a truncated file that looks whole).

use std::future::Future;

use axum::{
    body::Body,
    http::{HeaderValue, header},
    response::Response,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;
use tokio::sync::mpsc::Sender;

/// Bytes buffered before a chunk is sent.
const CHUNK: usize = 16 * 1024;

/// What starts a formula. Some spreadsheets read the full-width forms like the plain ones.
const FORMULA: [char; 8] = [
    '=', '+', '-', '@', '\u{FF1D}', '\u{FF0B}', '\u{FF0D}', '\u{FF20}',
];

/// How long a client may leave a full buffer unread before the download is given up, so a stalled
/// connection cannot hold what the producer holds (an export slot, a cursor) forever.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(60);

/// One text cell: formula-safe and quoted when it holds a comma, quote or line break.
///
/// A spreadsheet set to `;` or tabs splits the file in other places, and a quote in the middle of such a
/// piece no longer protects it, so what follows a `;`, a tab or a line break is made safe as well.
pub fn text(s: &str) -> String {
    // Spreadsheets skip leading spaces before deciding that a cell is a formula. A quote opens a quoted
    // cell for one that splits elsewhere, so what counts is behind it.
    let bare = |rest: &str| rest.trim_start_matches([' ', '"']).chars().next();
    let formula = |rest: &str| bare(rest).is_some_and(|c| FORMULA.contains(&c));
    let mut t = String::with_capacity(s.len() + 2);
    if formula(s) || matches!(bare(s), Some('\t' | '\r' | '\n')) {
        t.push('\'');
    }
    for (i, c) in s.char_indices() {
        t.push(c);
        if matches!(c, ';' | '\t' | '\r' | '\n') && formula(&s[i + c.len_utf8()..]) {
            t.push('\'');
        }
    }
    if t.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", t.replace('"', "\"\""))
    } else {
        t
    }
}

/// The writing side given to a producer. Dropping it without [`Sink::finish`] (a panic or an
/// early return) breaks the transfer, so a short file never looks complete.
pub struct Sink {
    ended: Arc<AtomicBool>,
    tx: Sender<Result<Vec<u8>, std::io::Error>>,
    buf: String,
    rows: u64,
    /// A chunk was lost: the file can no longer end as a complete one.
    broken: bool,
}

impl Sink {
    async fn send(&mut self, item: Result<Vec<u8>, std::io::Error>) -> bool {
        if !self.broken {
            let sent = tokio::time::timeout(SEND_TIMEOUT, self.tx.send(item)).await;
            self.broken = !matches!(sent, Ok(Ok(())));
        }
        !self.broken
    }

    /// Adds one row of already-escaped cells. `false` means the client went away or stopped
    /// reading ([`SEND_TIMEOUT`]): stop.
    pub async fn row(&mut self, cells: &[String]) -> bool {
        for (i, cell) in cells.iter().enumerate() {
            if i > 0 {
                self.buf.push(',');
            }
            self.buf.push_str(cell);
        }
        self.buf.push_str("\r\n");
        self.rows += 1;
        if self.buf.len() >= CHUNK {
            // The next chunk grows to about this size: ask for it once.
            let next = String::with_capacity(self.buf.len());
            let chunk = std::mem::replace(&mut self.buf, next).into_bytes();
            return self.send(Ok(chunk)).await;
        }
        !self.broken
    }

    /// Data rows written so far (the header is not counted).
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// Flushes the rest and ends the response cleanly. Returns [`Sink::rows`]: the rows written, not
    /// the rows the client received. The count is the same when the client went away before the last
    /// chunk, so do not log it as proof of a complete download.
    pub async fn finish(mut self) -> u64 {
        let chunk = std::mem::take(&mut self.buf).into_bytes();
        if self.send(Ok(chunk)).await {
            self.ended.store(true, Ordering::Release);
        }
        self.rows
    }

    /// Aborts the response (a database error): the client sees a broken transfer, not a short file.
    pub async fn abort(mut self) {
        // Unsent, the missing end of the file breaks the transfer just the same.
        if self.send(Err(std::io::Error::other("export failed"))).await {
            self.ended.store(true, Ordering::Release);
        }
    }
}

/// A CSV download named `<prefix>-<YYYYMMDD>.csv` whose rows `produce` writes after `header`.
/// `prefix` is meant to be a fixed ASCII name; other characters than letters, digits, `-` and `_`
/// are left out of the file name.
pub fn stream<F, Fut>(prefix: &str, header_line: &str, today: &str, produce: F) -> Response
where
    F: FnOnce(Sink) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
    // The BOM comes first, then the header, in the first chunk.
    let ended = Arc::new(AtomicBool::new(false));
    let sink = Sink {
        ended: ended.clone(),
        tx,
        buf: format!("\u{feff}{header_line}\r\n"),
        rows: 0,
        broken: false,
    };
    tokio::spawn(produce(sink));
    let body = Body::from_stream(futures_util::stream::poll_fn(move |cx| {
        match rx.poll_recv(cx) {
            // The producer went away without ending the file: fail the transfer once.
            Poll::Ready(None) if !ended.swap(true, Ordering::AcqRel) => {
                Poll::Ready(Some(Err(std::io::Error::other("export interrupted"))))
            }
            p => p,
        }
    }));
    let mut resp = Response::new(body);
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    let safe = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .collect()
    };
    let name = format!("{}-{}.csv", safe(prefix), safe(today));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    resp
}

/// A small, already-computed table as a CSV download (the report exports).
pub fn table(prefix: &str, header_line: &str, today: &str, rows: Vec<Vec<String>>) -> Response {
    stream(prefix, header_line, today, move |mut sink| async move {
        for r in &rows {
            if !sink.row(r).await {
                return;
            }
        }
        sink.finish().await;
    })
}

#[cfg(test)]
mod tests {
    use super::{stream, text};
    use http_body_util::BodyExt as _;

    #[tokio::test]
    async fn a_producer_that_vanishes_breaks_the_transfer() {
        let ok = stream("x", "a", "20260101", |mut s| async move {
            s.row(&["1".into()]).await;
            s.finish().await;
        });
        let body = ok.into_body().collect().await.expect("complete").to_bytes();
        assert_eq!(body, "\u{feff}a\r\n1\r\n".as_bytes());
        let lost = stream("x", "a", "20260101", |mut s| async move {
            s.row(&["1".into()]).await;
        });
        assert!(lost.into_body().collect().await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_reading_ends_the_producer_and_breaks_the_file() {
        for abort in [false, true] {
            let (done, stopped) = tokio::sync::oneshot::channel();
            let resp = stream("x", "a", "20260101", move |mut s| async move {
                let started = tokio::time::Instant::now();
                while s.row(&["x".repeat(1000)]).await {}
                let _ = done.send(started.elapsed());
                if abort {
                    s.abort().await;
                } else {
                    s.finish().await;
                }
            });
            let waited = stopped.await.expect("the producer stops by itself");
            assert_eq!(waited.as_secs(), super::SEND_TIMEOUT.as_secs());
            assert!(resp.into_body().collect().await.is_err(), "abort: {abort}");
        }
    }

    #[test]
    fn formula_prefixes_are_neutralised_and_quoting_works() {
        assert_eq!(text("Spotify"), "Spotify");
        for evil in [
            "=1+1",
            "+1",
            "-1",
            "@SUM(A1)",
            "\tx",
            "\rx",
            "\nx",
            " =1+1",
            "\u{FF1D}1+1",
            "\u{FF20}SUM(A1)",
        ] {
            assert!(
                text(evil).trim_start_matches('"').starts_with('\''),
                "{evil:?} -> {:?}",
                text(evil)
            );
        }
        // The start of a cell for a spreadsheet that splits at another character.
        assert_eq!(text("a;=1+1"), "a;'=1+1");
        assert_eq!(text("a\t @x"), "a\t' @x");
        assert_eq!(text("a\n-1"), "\"a\n'-1\"");
        assert_eq!(text("a;\"=1+1;b"), "\"a;'\"\"=1+1;b\"");
        assert_eq!(text("a; \" =1"), "\"a;' \"\" =1\"");
        assert_eq!(text("a;b - c"), "a;b - c");
        assert_eq!(text("a,b"), "\"a,b\"");
        assert_eq!(text("say \"hi\""), "\"say \"\"hi\"\"\"");
    }
}
