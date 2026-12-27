//! Keyset paging of the wallet transaction lists: `cursor` / `next_cursor` beside page.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::collections::BTreeSet;

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::{Uuid, testing::TestDb};
use kit_money::Money;
use mod_wallet::{Wallet, WalletService};
use ports::Subject;
use ports::wallet::{Movement, WalletPort};
use serde_json::Value;
use tower::ServiceExt;

fn app(t: &TestDb, user: Uuid, perms: &[&str]) -> Router {
    let principal = Principal {
        user_id: Some(user.to_string()),
        permissions: perms
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<BTreeSet<_>>(),
        ..Default::default()
    };
    Api::<Wallet>::new()
        .module(mod_wallet::routes())
        .router()
        .layer(middleware::from_fn(move |mut req: Request, next: Next| {
            let p = principal.clone();
            async move {
                req.extensions_mut().insert(p);
                Ok::<Response, std::convert::Infallible>(next.run(req).await)
            }
        }))
        .with_state(Wallet::new(t.db().clone()))
}

async fn get(app: &Router, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.clone().oneshot(req).await.expect("resp");
    let st = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn ids(page: &Value) -> Vec<String> {
    page["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect()
}

async fn credit(t: &TestDb, user: Uuid, key: String) {
    let mut c = t.db().pool().acquire().await.unwrap();
    WalletService
        .credit(
            &mut c,
            user,
            Money::irr(10),
            Movement {
                kind: "topup",
                subject: Subject::new("invoice", Uuid::nil()),
                actor: None,
                reason: None,
                idempotency_key: key,
            },
        )
        .await
        .expect("credit");
}

/// 23 entries: 20 posted one by one, three in one transaction (the same `created_at`).
async fn seed(t: &TestDb, user: Uuid) {
    for n in 0..20 {
        credit(t, user, format!("k{n}")).await;
    }
    let mut tx = t.db().pool().begin().await.unwrap();
    for n in 20..23 {
        WalletService
            .credit(
                &mut tx,
                user,
                Money::irr(10),
                Movement {
                    kind: "topup",
                    subject: Subject::new("invoice", Uuid::nil()),
                    actor: None,
                    reason: None,
                    idempotency_key: format!("k{n}"),
                },
            )
            .await
            .expect("credit");
    }
    tx.commit().await.unwrap();
}

async fn walk_cursor(app: &Router, base: &str, size: usize) -> Vec<String> {
    let mut all = Vec::new();
    let mut url = format!("{base}?page_size={size}");
    for _ in 0..50 {
        let (st, page) = get(app, &url).await;
        assert_eq!(st, StatusCode::OK, "{page}");
        all.extend(ids(&page));
        match page["next_cursor"].as_str() {
            Some(c) => url = format!("{base}?page_size={size}&cursor={c}"),
            None => return all,
        }
    }
    panic!("cursor walk did not end");
}

async fn walk_offset(app: &Router, base: &str, size: usize, pages: usize) -> Vec<String> {
    let mut all = Vec::new();
    for p in 1..=pages {
        let (st, page) = get(app, &format!("{base}?page_size={size}&page={p}")).await;
        assert_eq!(st, StatusCode::OK, "{page}");
        all.extend(ids(&page));
    }
    all
}

const MINE: &str = "/api/v1/wallet/transactions";

#[tokio::test]
async fn cursor_and_offset_serve_the_same_pages() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let user = kit_db::new_id();
    seed(&t, user).await;
    let me = app(&t, user, &[]);
    let by_cursor = walk_cursor(&me, MINE, 5).await;
    assert_eq!(by_cursor.len(), 23);
    assert_eq!(by_cursor, walk_offset(&me, MINE, 5, 5).await);
    assert_eq!(walk_cursor(&me, MINE, 23).await, by_cursor);
    // Staff reading the same wallet through the admin list get the same pages.
    let staff = app(&t, kit_db::new_id(), &["wallet.view"]);
    let admin = format!("/api/v1/admin/wallets/{user}/transactions");
    assert_eq!(walk_cursor(&staff, &admin, 7).await, by_cursor);
}

#[tokio::test]
async fn entries_posted_while_paging_neither_repeat_nor_hide_older_ones() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let user = kit_db::new_id();
    seed(&t, user).await;
    let me = app(&t, user, &[]);
    let truth = walk_offset(&me, MINE, 5, 5).await;
    let (_, first) = get(&me, &format!("{MINE}?page_size=5")).await;
    let mut seen = ids(&first);
    let mut cursor = first["next_cursor"].as_str().unwrap().to_owned();
    for n in 0..3 {
        credit(&t, user, format!("late{n}")).await;
    }
    loop {
        let (st, page) = get(&me, &format!("{MINE}?page_size=5&cursor={cursor}")).await;
        assert_eq!(st, StatusCode::OK);
        seen.extend(ids(&page));
        match page["next_cursor"].as_str() {
            Some(c) => cursor = c.to_owned(),
            None => break,
        }
    }
    assert_eq!(seen, truth, "repeated or skipped an entry");
}

#[tokio::test]
async fn bad_cursor_is_422() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let user = kit_db::new_id();
    seed(&t, user).await;
    let me = app(&t, user, &[]);
    let (_, page) = get(&me, &format!("{MINE}?page_size=1")).await;
    let good = page["next_cursor"].as_str().unwrap().to_owned();
    for bad in ["not-a-cursor", "AAAA", "%21%21%21"] {
        let (st, body) = get(&me, &format!("{MINE}?cursor={bad}")).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert!(body["error"]["fields"]["cursor"].is_array(), "{body}");
    }
    let (st, _) = get(&me, &format!("{MINE}?cursor={good}&page=2")).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    // A cursor of one wallet cannot leak or skip rows of another: it is only a position.
    let other = app(&t, kit_db::new_id(), &[]);
    let (st, page) = get(&other, &format!("{MINE}?cursor={good}")).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ids(&page).is_empty());
}
