//! The list of models of the gateway, with a fake gateway.
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

mod support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use kit_llm::{CatalogConfig, OpenRouterCatalog};
use ports::llm_catalog::{ModelCatalogPort, ModelCheck, ModelNeed, ModelPrice};
use serde_json::{Value, json};
use support::{Fake, Reply, egress, fake};

const LONG: Duration = Duration::from_secs(60);

fn row(id: &str, name: &str) -> Value {
    json!({
        "id": id, "name": name, "context_length": 200_000,
        "pricing": {"prompt": "0.00000015", "completion": "0.0000006"},
        "supported_parameters": ["tools"],
        "architecture": {"input_modalities": ["text", "image"]},
    })
}

fn catalog(fake: &Fake, ttl: Duration, fresh: Duration) -> OpenRouterCatalog {
    let config = CatalogConfig {
        ttl,
        fresh,
        base_url: Some(format!("{}/", fake.base)),
        ..CatalogConfig::default()
    };
    OpenRouterCatalog::new(egress(), config)
}

#[tokio::test]
async fn models_have_prices_and_abilities() {
    let fake = fake(|_| {
        let mut odd = row("maker/router", "a router");
        odd["pricing"] = json!({"prompt": "-1", "completion": "-1"});
        odd["context_length"] = json!(null);
        odd["supported_parameters"] = json!(null);
        let rows = json!([row("openai/gpt-x", "GPT X"), odd, {"id": "no-route"}, 5]);
        Reply::Json(200, json!({"data": rows}))
    })
    .await;
    let catalog = catalog(&fake, LONG, LONG);
    let list = catalog.list().await.unwrap();
    let names: Vec<_> = list.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["a router", "GPT X"]);
    assert_eq!(
        (list[0].price, list[0].caps, list[0].context_length),
        (None, None, None)
    );

    let model = catalog.info("direct/openai/gpt-x").await.unwrap();
    assert_eq!(model.id, "openai/gpt-x");
    assert_eq!(model.context_length, Some(200_000));
    assert_eq!(model.price, Some(ModelPrice::new(150_000, 600_000)));

    for (route, needs, want) in [
        (
            "openai/gpt-x",
            &[ModelNeed::Tools, ModelNeed::Image][..],
            ModelCheck::Ok,
        ),
        (
            "openai/gpt-x",
            &[ModelNeed::Tools, ModelNeed::Audio],
            ModelCheck::Lacks(ModelNeed::Audio),
        ),
        ("maker/router", &[ModelNeed::Audio], ModelCheck::Ok),
        ("maker/none", &[], ModelCheck::Unknown),
        (
            "direct/openai/unlisted",
            &[ModelNeed::Audio],
            ModelCheck::Ok,
        ),
        ("nonsense", &[], ModelCheck::Unknown),
    ] {
        assert_eq!(catalog.check(route, needs).await, want, "{route}");
    }
    let seen = fake.seen();
    assert_eq!(seen.len(), 1, "one list for all of it");
    assert_eq!(seen[0].line, "GET /models?limit=500&offset=0");
    assert!(!seen[0].head.contains("authorization"));
}

#[tokio::test]
async fn pages_are_read_until_nothing_is_new() {
    let page = |from: usize, to: usize| {
        let rows = (from..to).map(|n| row(&format!("m/{n}"), "x"));
        json!({"data": rows.collect::<Vec<_>>()})
    };
    let paged = fake(move |seen| {
        Reply::Json(
            200,
            if seen.line.ends_with("offset=0") {
                page(0, 500)
            } else {
                page(500, 520)
            },
        )
    })
    .await;
    let list = catalog(&paged, LONG, LONG).list().await.unwrap();
    assert_eq!((list.len(), paged.seen().len()), (520, 2));
    let same = fake(move |_| Reply::Json(200, page(0, 500))).await;
    let list = catalog(&same, LONG, LONG).list().await.unwrap();
    assert_eq!((list.len(), same.seen().len()), (500, 2));
}

#[tokio::test]
async fn a_list_is_read_once_for_many_and_kept_when_the_gateway_fails() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let fake = fake(move |_| match count.fetch_add(1, Ordering::SeqCst) {
        0 => Reply::Json(200, json!({"data": [row("a/b", "x")]})),
        _ => Reply::Json(500, json!({})),
    })
    .await;
    let short = Duration::from_millis(400);
    let catalog = Arc::new(catalog(&fake, short, short));
    let many = (0..8).map(|_| {
        let catalog = catalog.clone();
        tokio::spawn(async move { catalog.list().await.is_some() })
    });
    for one in many.collect::<Vec<_>>() {
        assert!(one.await.unwrap());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    tokio::time::sleep(short * 2).await;
    for _ in 0..3 {
        assert_eq!(catalog.list().await.unwrap().len(), 1, "the old list stays");
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "a failure is not repeated at once"
    );
    // An old list cannot say that a model does not exist.
    assert_eq!(catalog.check("a/new", &[]).await, ModelCheck::Unreachable);
    assert_eq!(catalog.check("a/b", &[]).await, ModelCheck::Ok);
}

#[tokio::test]
async fn an_old_list_is_used_while_a_new_one_is_read() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let fake = fake(move |_| match count.fetch_add(1, Ordering::SeqCst) {
        0 => Reply::Json(200, json!({"data": [row("a/b", "x")]})),
        _ => Reply::Hang,
    })
    .await;
    let catalog = Arc::new(catalog(&fake, Duration::ZERO, Duration::ZERO));
    assert_eq!(catalog.list().await.unwrap().len(), 1);
    let reader = tokio::spawn({
        let catalog = catalog.clone();
        async move { catalog.list().await }
    });
    while calls.load(Ordering::SeqCst) < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let list = tokio::time::timeout(Duration::from_secs(2), catalog.list()).await;
    assert_eq!(list.unwrap().unwrap().len(), 1);
    assert!(!reader.is_finished());
    reader.abort();
}

#[tokio::test]
async fn a_new_model_is_looked_for_again() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let fake = fake(move |_| {
        let mut rows = vec![row("a/b", "x")];
        if count.fetch_add(1, Ordering::SeqCst) > 0 {
            rows.push(row("a/new", "y"));
        }
        Reply::Json(200, json!({"data": rows}))
    })
    .await;
    let catalog = catalog(&fake, LONG, Duration::ZERO);
    assert_eq!(catalog.check("a/b", &[]).await, ModelCheck::Ok);
    assert_eq!(catalog.check("a/new", &[]).await, ModelCheck::Ok);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn without_a_list_nothing_is_claimed() {
    let fake = fake(|_| Reply::Json(200, json!({"data": []}))).await;
    let catalog = catalog(&fake, LONG, LONG);
    assert!(catalog.list().await.is_none());
    assert!(catalog.info("a/b").await.is_none());
    assert_eq!(catalog.check("a/b", &[]).await, ModelCheck::Unreachable);
    assert_eq!(fake.seen().len(), 1);
}
