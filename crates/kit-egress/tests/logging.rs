//! Log-redaction test. Lives in its own test binary because tracing caches
//! callsite interest process-wide, which other tests (no subscriber) would poison.
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

mod common;

use std::sync::{Arc, Mutex};

use common::{Mode, dead_addr, egress, relay, spawn};

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Buf {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
    type Writer = Buf;
    fn make_writer(&'a self) -> Buf {
        self.clone()
    }
}

#[tokio::test]
async fn logs_contain_host_route_status_but_no_secrets() {
    let buf = Buf::default();
    let sub = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .finish();
    let _guard = tracing::subscriber::set_default(sub);

    let b = spawn(Mode::Respond("200 OK", "ok")).await;
    let a = dead_addr().await;
    let cfg = format!(
        "{}{}\n[[rules]]\nhosts = [\"blocked.example\"]\nroutes = [\"a\", \"b\"]\n",
        relay("a", a, "user-xyz", "pw-LEAK-1"),
        relay("b", b.addr, "user-abc", "pw-LEAK-2"),
    );
    let e = egress(&cfg);
    e.get("http://blocked.example/secret/path?token=QUERY-LEAK")
        .unwrap()
        .header(
            kit_egress::header::AUTHORIZATION,
            kit_egress::header::HeaderValue::from_static("Bearer AUTH-LEAK"),
        )
        .send()
        .await
        .unwrap();

    let logs = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("blocked.example"), "{logs}");
    assert!(
        logs.contains("route=\"b\"") || logs.contains("route=b"),
        "{logs}"
    );
    assert!(logs.contains("status=200"), "{logs}");
    assert!(logs.contains("failover"), "{logs}");
    for leak in [
        "QUERY-LEAK",
        "AUTH-LEAK",
        "LEAK-1",
        "LEAK-2",
        "user-xyz",
        "user-abc",
        "secret/path",
    ] {
        assert!(!logs.contains(leak), "log leaked {leak}: {logs}");
    }
}
