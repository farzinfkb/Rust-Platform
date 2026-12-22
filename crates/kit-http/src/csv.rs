//! Streamed CSV downloads (orders export, report exports, ledger export).
//!
//! * UTF-8 with a BOM (spreadsheets then read Persian text correctly), CRLF lines,
//!   `Content-Disposition: attachment`, `Cache-Control: no-store`, `nosniff`.
//! * [`text`] neutralises formula injection: a text cell that starts with `=`, `+`, `-`, `@`, tab,
//!   CR or LF gets a leading `'`. Numbers and timestamps are written as they are (a negative
//!   amount must stay a number), so only pass text through [`text`] and only numbers, ids and
//!   instants without it.
//! * The producer runs in its own task and writes through a bounded channel: a slow client slows
//!   the query, a gone client stops it, and a failure mid-stream aborts the response (never a
//!   truncated file that looks whole).

use std::future::Future;

use axum::{
    body::Body,
    http::{HeaderValue, header},
    response::Response,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use tokio::sync::mpsc::Sender;

/// Bytes buffered before a chunk is sent.
const CHUNK: usize = 16 * 1024;

/// One text cell: formula-safe and quoted when it holds a comma, quote or line break.
pub fn text(s: &str) -> String {
    let mut t = s.to_owned();
    // Spreadsheets skip leading spaces before deciding that a cell is a formula.
    if t.trim_start_matches(' ')
        .starts_with(['=', '+', '-', '@', '\t', '\r', '\n'])
    {
        t.insert(0, '\'');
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
}

impl Sink {
    /// Adds one row of already-escaped cells. `false` means the client went away: stop.
    pub async fn row(&mut self, cells: &[String]) -> bool {
        self.buf.push_str(&cells.join(","));
        self.buf.push_str("\r\n");
        self.rows += 1;
        if self.buf.len() >= CHUNK {
            return self
                .tx
                .send(Ok(std::mem::take(&mut self.buf).into_bytes()))
                .await
                .is_ok();
        }
        true
    }

    /// Data rows written so far (the header is not counted).
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// Flushes the rest and ends the response cleanly.
    pub async fn finish(self) -> u64 {
        let rows = self.rows;
        if self.tx.send(Ok(self.buf.into_bytes())).await.is_ok() {
            self.ended.store(true, Ordering::Release);
        }
        rows
    }

    /// Aborts the response (a database error): the client sees a broken transfer, not a short file.
    pub async fn abort(self) {
        self.ended.store(true, Ordering::Release);
        let _ = self
            .tx
            .send(Err(std::io::Error::other("export failed")))
            .await;
    }
}

/// A CSV download named `<prefix>-<YYYYMMDD>.csv` whose rows `produce` writes after `header`.
/// `prefix` is a fixed ASCII name, never user text.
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
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{prefix}-{today}.csv\""))
    {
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

    #[test]
    fn formula_prefixes_are_neutralised_and_quoting_works() {
        assert_eq!(text("Spotify"), "Spotify");
        for evil in ["=1+1", "+1", "-1", "@SUM(A1)", "\tx", "\rx", "\nx", " =1+1"] {
            assert!(
                text(evil).trim_start_matches('"').starts_with('\''),
                "{evil:?} -> {:?}",
                text(evil)
            );
        }
        assert_eq!(text("a,b"), "\"a,b\"");
        assert_eq!(text("say \"hi\""), "\"say \"\"hi\"\"\"");
    }
}
