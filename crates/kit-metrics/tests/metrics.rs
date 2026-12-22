//! The metrics endpoint, its token and the request middleware.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    middleware,
    routing::get,
};
use http_body_util::BodyExt;
use kit_metrics::{Collector, Endpoint, Metrics, bearer_matches, endpoint};
use tower::ServiceExt;

fn app(m: &Metrics, token: Option<&str>, collector: Option<Collector>) -> Router {
    let ep = Endpoint {
        metrics: m.clone(),
        token: token.map(Arc::from),
        collector,
    };
    Router::new()
        .route("/items/{id}", get(|| async { "ok" }))
        .route("/boom", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
        .route("/metrics", get(endpoint).with_state(ep))
        .layer(middleware::from_fn_with_state(m.clone(), Metrics::layer))
}

async fn call(app: &Router, path: &str, auth: Option<&str>) -> (StatusCode, String) {
    let mut req = Request::builder().uri(path);
    if let Some(a) = auth {
        req = req.header(header::AUTHORIZATION, a);
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).expect("req"))
        .await
        .expect("resp");
    let st = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    (st, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn requests_are_labelled_by_route_template_and_status_class() {
    let m = Metrics::new();
    let a = app(&m, Some("scrape-token-0123456789"), None);
    for id in ["1", "2", "secret-id-3"] {
        call(&a, &format!("/items/{id}"), None).await;
    }
    call(&a, "/boom", None).await;
    call(&a, "/nope/where/123", None).await;

    let (st, body) = call(&a, "/metrics", Some("Bearer scrape-token-0123456789")).await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains(
        "app_http_requests_total{route=\"/items/{id}\",method=\"GET\",status=\"2xx\"} 3"
    ));
    assert!(
        body.contains("app_http_requests_total{route=\"/boom\",method=\"GET\",status=\"5xx\"} 1")
    );
    assert!(
        body.contains(
            "app_http_requests_total{route=\"unmatched\",method=\"GET\",status=\"4xx\"} 1"
        )
    );
    // Raw paths and ids never become labels.
    assert!(!body.contains("secret-id-3"));
    assert!(!body.contains("/nope/where"));
    // Histogram is cumulative and ends in +Inf = count.
    assert!(body.contains(
        "app_http_request_duration_seconds_bucket{route=\"/items/{id}\",method=\"GET\",status=\"2xx\",le=\"+Inf\"} 3"
    ));
    assert!(body.contains(
        "app_http_request_duration_seconds_count{route=\"/items/{id}\",method=\"GET\",status=\"2xx\"} 3"
    ));
    assert!(body.contains("# TYPE app_http_request_duration_seconds histogram"));
}

#[tokio::test]
async fn series_count_is_bounded() {
    let m = Metrics::new();
    for i in 0..5000 {
        m.record(&format!("/r{i}"), "GET", 200, 0.001);
    }
    let lines = m
        .render()
        .lines()
        .filter(|l| l.starts_with("app_http_requests_total{"))
        .count();
    assert!(lines <= 2001, "{lines}");
}

#[tokio::test]
async fn scrape_needs_the_bearer_token() {
    let m = Metrics::new();
    let a = app(&m, Some("scrape-token-0123456789"), None);
    let (st, _) = call(&a, "/metrics", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = call(&a, "/metrics", Some("Bearer wrong")).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // Same length, one byte off.
    let (st, _) = call(&a, "/metrics", Some("Bearer scrape-token-012345678X")).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // A longer guess that starts with the token.
    let (st, _) = call(&a, "/metrics", Some("Bearer scrape-token-0123456789x")).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = call(&a, "/metrics", Some("Basic scrape-token-0123456789")).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = call(&a, "/metrics", Some("bearer scrape-token-0123456789")).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn without_a_token_the_endpoint_is_unavailable() {
    let m = Metrics::new();
    let a = app(&m, None, None);
    let (st, body) = call(&a, "/metrics", None).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!body.contains("app_http"));
    let (st, _) = call(&a, "/metrics", Some("Bearer ")).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn collector_lines_are_appended() {
    let m = Metrics::new();
    let c: Collector = Arc::new(|| Box::pin(async { "extra_gauge 7\n".to_owned() }));
    let a = app(&m, Some("tok-0123456789abcdef"), Some(c));
    let (_, body) = call(&a, "/metrics", Some("Bearer tok-0123456789abcdef")).await;
    assert!(body.ends_with("extra_gauge 7\n"));
}

#[test]
fn bearer_parsing() {
    let mut h = axum::http::HeaderMap::new();
    assert!(!bearer_matches(&h, "t"));
    h.insert(header::AUTHORIZATION, "Bearer t".parse().expect("hv"));
    assert!(bearer_matches(&h, "t"));
    assert!(!bearer_matches(&h, "u"));
    h.insert(header::AUTHORIZATION, "Bearer ".parse().expect("hv"));
    assert!(!bearer_matches(&h, "t"));
}

#[tokio::test]
async fn an_empty_token_never_opens_the_endpoint() {
    let a = app(&Metrics::new(), Some(""), None);
    for auth in [None, Some("Bearer "), Some("Bearer x")] {
        assert_eq!(
            call(&a, "/metrics", auth).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert!(!bearer_matches(&axum::http::HeaderMap::new(), ""));
}

#[tokio::test]
async fn a_cancelled_request_is_counted_and_leaves_the_gauge() {
    let m = Metrics::new();
    let a = Router::new()
        .route("/slow", get(std::future::pending::<()>))
        .layer(middleware::from_fn_with_state(m.clone(), Metrics::layer));
    let mut req = Box::pin(a.oneshot(Request::get("/slow").body(Body::empty()).expect("req")));
    assert!(futures_poll_once(&mut req).await.is_pending());
    let gauge = |m: &Metrics| {
        m.render()
            .lines()
            .find(|l| l.contains("in_flight") && !l.starts_with('#'))
            .map(|l| l.rsplit(' ').next().unwrap_or("").to_owned())
    };
    assert_eq!(gauge(&m).as_deref(), Some("1"));
    let counted = r#"app_http_requests_total{route="/slow",method="GET",status="cancelled"} 1"#;
    assert!(!m.render().contains("/slow"), "not before it ends");
    drop(req);
    assert_eq!(gauge(&m).as_deref(), Some("0"));
    assert!(m.render().contains(counted), "{}", m.render());
}

#[tokio::test]
async fn a_panicking_handler_counts_as_a_server_error() {
    let m = Metrics::new();
    let boom = || async {
        assert!(std::hint::black_box(false), "expected by this test");
    };
    let a = Router::new()
        .route("/panic", get(boom))
        .layer(middleware::from_fn_with_state(m.clone(), Metrics::layer));
    let call = a.oneshot(Request::get("/panic").body(Body::empty()).expect("req"));
    assert!(tokio::spawn(call).await.is_err());
    let text = m.render();
    assert!(
        text.contains(r#"app_http_requests_total{route="/panic",method="GET",status="5xx"} 1"#),
        "{text}"
    );
    assert!(text.contains("app_http_requests_in_flight 0"), "{text}");
}

async fn futures_poll_once<F: Future + Unpin>(f: &mut F) -> std::task::Poll<F::Output> {
    std::future::poll_fn(|cx| std::task::Poll::Ready(std::pin::Pin::new(&mut *f).poll(cx))).await
}

#[test]
fn a_bad_sample_does_not_spoil_the_sum() {
    let m = Metrics::new();
    m.record("/x", "GET", 200, 0.5);
    m.record("/x", "GET", 200, f64::NAN);
    m.record("/x", "GET", 200, -3.0);
    let text = m.render();
    assert!(!text.contains("NaN"), "{text}");
    assert!(
        text.lines()
            .any(|l| l.contains("_sum") && l.ends_with(" 0.5")),
        "{text}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_collector_that_hangs_does_not_cost_the_scrape() {
    let m = Metrics::new();
    m.record("/r", "GET", 200, 0.001);
    let c: Collector = Arc::new(|| Box::pin(std::future::pending()));
    let a = app(&m, Some("tok-0123456789abcdef"), Some(c));
    let (st, body) = call(&a, "/metrics", Some("Bearer tok-0123456789abcdef")).await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains("app_http_requests_total{route=\"/r\""));
    assert!(body.ends_with("app_metrics_collector_up 0\n"), "{body}");
}
