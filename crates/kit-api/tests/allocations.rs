//! What the kits add to a request, counted in heap allocations. The bounds are what was measured, with a little
//! room: a change that allocates more per request has to say so here.
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

use std::future::Future;

use allocation_counter::measure;
use axum::{
    Router,
    body::Body,
    http::{Request, header},
    middleware,
    routing::{get, post},
};
use kit_http::{JsonBody, i18n};
use kit_metrics::Metrics;
use serde::Deserialize;
use tower::ServiceExt as _;

/// Runs `work` once to fill caches, then counts the allocations of a second run.
fn count<F: Future>(work: impl Fn() -> F) -> u64 {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(work());
    measure(|| {
        runtime.block_on(work());
    })
    .count_total
}

/// What `with` allocates for one request more than `without`.
fn added(with: &Router, without: &Router, request: impl Fn() -> Request<Body>) -> u64 {
    let send = |app: &Router| {
        let app = app.clone();
        let made = measure(|| drop(request())).count_total;
        count(|| async { app.clone().oneshot(request()).await.unwrap() }) - made
    };
    send(with).saturating_sub(send(without))
}

#[derive(Deserialize)]
struct Input {
    name: String,
    count: u32,
}

#[test]
fn a_request_pays_little_for_the_kits() {
    let plain = Router::new().route("/items/{id}", get(async || "ok"));
    let get_item = || {
        Request::get("/items/7")
            .header(
                header::ACCEPT_LANGUAGE,
                "de-DE,de;q=0.9,en-US;q=0.8,en;q=0.7,fa;q=0.6",
            )
            .body(Body::empty())
            .unwrap()
    };
    let bare = plain
        .clone()
        .layer(middleware::from_fn(async |r, n: middleware::Next| {
            n.run(r).await
        }));
    let metrics = plain.clone().layer(middleware::from_fn_with_state(
        Metrics::new(),
        Metrics::layer,
    ));
    assert!(added(&metrics, &bare, get_item) <= 1, "metrics");
    let localized = plain.clone().layer(middleware::from_fn(i18n::localize));
    assert_eq!(added(&localized, &bare, get_item), 0, "locale");

    let post_item = || {
        let mut r = Request::post("/").header(header::CONTENT_TYPE, "application/json");
        for i in 0..12 {
            r = r.header(format!("x-header-{i}"), "some value");
        }
        r.body(Body::from(r#"{"name":"a","count":3}"#)).unwrap()
    };
    let none = Router::new().route("/", post(async || "ok"));
    let json = Router::new().route(
        "/",
        post(async |JsonBody(i): JsonBody<Input>| {
            assert_eq!((i.name.as_str(), i.count), ("a", 3));
            "ok"
        }),
    );
    let axum_json = Router::new().route(
        "/",
        post(async |axum::Json(i): axum::Json<Input>| {
            assert_eq!((i.name.as_str(), i.count), ("a", 3));
            "ok"
        }),
    );
    assert!(
        added(&json, &none, post_item) <= added(&axum_json, &none, post_item),
        "the checks of `JsonBody` copy nothing"
    );
}
