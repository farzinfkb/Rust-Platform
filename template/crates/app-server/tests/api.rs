use axum::{body::Body, http::Request};
use http_body_util::BodyExt;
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

#[tokio::test]
async fn healthz_and_readyz_answer() {
    let db = kit_db::Db::from_env(2, true).await.expect("db");
    let state = app_server::AppState {
        db,
        metrics: kit_metrics::Metrics::new(),
    };
    let app = app_server::router(state);
    for path in ["/healthz", "/readyz", "/api/v1/openapi.json"] {
        let res = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).expect("req"))
            .await
            .expect("res");
        assert_eq!(res.status(), 200, "{path}");
        let body = res.into_body().collect().await.expect("body").to_bytes();
        assert!(!body.is_empty());
    }
}
