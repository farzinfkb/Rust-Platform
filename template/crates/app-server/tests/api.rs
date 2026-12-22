#![allow(clippy::expect_used, reason = "a failed test should panic")]

//! The template app through its router.

use std::{
    io::Write,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use kit_db::{Db, sqlx};
use tower::ServiceExt;

#[test]
fn route_table_is_valid() {
    app_server::api().validate().expect("valid route table");
}

#[test]
fn openapi_generates_typescript() {
    let doc = app_server::openapi();
    assert_eq!(doc["openapi"], "3.1.0");
    let ts = kit_tsgen::generate(&doc).expect("ts");
    assert!(ts.contains("healthz"));
}

async fn app(metrics_token: Option<&str>) -> (Db, Router) {
    let db = app_server::connect(true).await.expect("db");
    let state = app_server::AppState {
        db: db.clone(),
        metrics: kit_metrics::Metrics::new(),
        metrics_token: metrics_token.map(Into::into),
    };
    (db, app_server::router(state))
}

async fn send(app: &Router, req: axum::http::request::Builder) -> (StatusCode, String) {
    let req = req.body(Body::empty()).expect("req");
    let res = app.clone().oneshot(req).await.expect("res");
    let status = res.status();
    let body = res.into_body().collect().await.expect("body").to_bytes();
    (status, String::from_utf8(body.to_vec()).expect("text"))
}

fn error(body: &str) -> serde_json::Value {
    let v: serde_json::Value = serde_json::from_str(body).expect("the error envelope");
    v["error"].clone()
}

#[tokio::test]
async fn healthz_and_readyz_answer() {
    let (_, app) = app(None).await;
    for path in ["/healthz", "/readyz", "/api/v1/openapi.json"] {
        let (status, body) = send(&app, Request::get(path)).await;
        assert_eq!(status, 200, "{path}");
        assert!(!body.is_empty());
    }
}

#[tokio::test]
async fn unknown_paths_and_methods_answer_in_the_envelope() {
    let (_, app) = app(None).await;
    let (status, body) = send(&app, Request::get("/nope")).await;
    assert_eq!(status, 404);
    assert_eq!(error(&body)["code"], "not_found");
    for path in ["/healthz", "/metrics", "/api/v1/openapi.json"] {
        let (status, body) = send(&app, Request::delete(path)).await;
        assert_eq!(status, 405, "{path}");
        assert_eq!(error(&body)["code"], "method_not_allowed", "{path}");
    }
}

#[tokio::test]
async fn errors_follow_accept_language() {
    let (_, app) = app(None).await;
    for (lang, want) in [("en", "Not found."), ("ar", "غير موجود.")] {
        let req = Request::get("/nope").header("accept-language", lang);
        let (_, body) = send(&app, req).await;
        assert_eq!(error(&body)["message"], want);
    }
}

#[tokio::test]
async fn metrics_need_their_token() {
    let (_, off) = app(None).await;
    assert_eq!(send(&off, Request::get("/metrics")).await.0, 503);

    let (_, app) = app(Some("scrape-test")).await;
    assert_eq!(send(&app, Request::get("/metrics")).await.0, 401);
    send(&app, Request::get("/healthz")).await;
    let req = Request::get("/metrics").header("authorization", "Bearer scrape-test");
    let (status, body) = send(&app, req).await;
    assert_eq!(status, 200);
    assert!(body.contains("route=\"/healthz\""), "{body}");
}

#[tokio::test]
async fn connections_have_time_limits() {
    let (db, _) = app(None).await;
    for (setting, want) in [
        ("statement_timeout", "30s"),
        ("lock_timeout", "10s"),
        ("idle_in_transaction_session_timeout", "1min"),
    ] {
        let got: String = sqlx::query_scalar("SELECT current_setting($1)")
            .bind(setting)
            .fetch_one(db.pool())
            .await
            .expect("setting");
        assert_eq!(got, want, "{setting}");
    }
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_failed_readiness_check_logs_the_cause_and_hides_it_from_the_caller() {
    let (db, app) = app(None).await;
    db.close().await;
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    // With one subscriber alive, a line first reached by another test's thread is switched off for all.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let guard = tracing::subscriber::set_default(subscriber);
    let (status, body) = send(&app, Request::get("/readyz")).await;
    drop(guard);
    assert_eq!(status, 500);
    assert_eq!(error(&body)["code"], "internal_error");
    assert!(!body.contains("pool"), "{body}");
    let text = String::from_utf8(log.0.lock().expect("log").clone()).expect("text");
    assert!(
        text.contains("readiness check failed") && text.contains("pool"),
        "{text}"
    );
}

#[tokio::test]
async fn a_stuck_request_does_not_outlive_the_grace_period() {
    let reached = Arc::new(tokio::sync::Notify::new());
    let stuck = Router::new().route(
        "/",
        axum::routing::get({
            let reached = reached.clone();
            async move || {
                reached.notify_one();
                std::future::pending::<()>().await;
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("address");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let grace = std::time::Duration::from_millis(50);
    let server = tokio::spawn(app_server::serve(
        listener,
        stuck,
        async { stopped.await.expect("signal") },
        grace,
    ));
    let client = tokio::net::TcpStream::connect(addr).await.expect("connect");
    client.writable().await.expect("writable");
    client
        .try_write(b"GET / HTTP/1.1\r\nhost: app\r\n\r\n")
        .expect("request");
    reached.notified().await;
    assert!(!server.is_finished());
    stop.send(()).expect("stop");
    // Without the limit this waits for ever: the client keeps its connection open.
    server.await.expect("task").expect("served");
    drop(client);
}
