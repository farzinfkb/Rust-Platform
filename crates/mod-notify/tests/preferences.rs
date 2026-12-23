#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! Notification preferences, over a test shop catalog.

#[path = "support/catalog.rs"]
mod shop;

use std::collections::BTreeSet;
use std::sync::Arc;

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
use mod_notify::{Decision, DeliveryChannel, Notify, Providers};
use ports::{
    PgConnection, PortError,
    users::{StaffMember, UserDirectoryPort, UserSummary},
};
use serde_json::{Value, json};
use shop::CATALOG;
use tower::ServiceExt;

const ALICE: u128 = 7;
const BOB: u128 = 8;
const URI: &str = "/api/v1/me/notification-preferences";

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// Alice (7) has an e-mail; Telegram is linked only for Alice. User 9 was erased.
struct Dir;

#[async_trait::async_trait]
impl UserDirectoryPort for Dir {
    async fn summaries(
        &self,
        _c: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        Ok(ids
            .iter()
            .map(|id| UserSummary {
                id: *id,
                created_at: chrono::Utc::now(),
                status: if *id == uid(9) { "deleted" } else { "active" }.into(),
                verified_phone: None,
                display_name: None,
                verified_email: Some(format!("u{}@example.test", id.as_u128())),
            })
            .collect())
    }

    async fn locale(&self, _c: &mut PgConnection, _u: Uuid) -> Result<Option<String>, PortError> {
        Ok(Some("en".into()))
    }

    async fn has_telegram(&self, _c: &mut PgConnection, user: Uuid) -> Result<bool, PortError> {
        Ok(user == uid(ALICE))
    }

    async fn staff_with_permission(
        &self,
        _c: &mut PgConnection,
        _p: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(vec![])
    }
}

struct Env {
    t: TestDb,
}

impl Env {
    async fn new() -> Env {
        kit_http::i18n::register(mod_notify::MESSAGES);
        let t = TestDb::new(&[&mod_notify::MIGRATIONS]).await;
        Env { t }
    }

    fn app(&self, user: u128) -> Router {
        let state = Notify::new(self.t.db().clone(), &CATALOG)
            .with_user_directory(Arc::new(Dir))
            .with_providers(Providers {
                email: true,
                sms: false,
                telegram: false,
            });
        let principal = Principal {
            user_id: Some(uid(user).to_string()),
            permissions: BTreeSet::new(),
            ..Default::default()
        };
        Api::<Notify>::new()
            .module(mod_notify::routes())
            .router()
            .layer(middleware::from_fn(move |mut req: Request, next: Next| {
                let p = principal.clone();
                async move {
                    req.extensions_mut().insert(p);
                    Ok::<Response, std::convert::Infallible>(next.run(req).await)
                }
            }))
            .layer(middleware::from_fn(kit_http::i18n::localize))
            .with_state(state)
    }
}

async fn call(app: &Router, method: &str, body: Option<Value>) -> (StatusCode, Value) {
    let b = axum::http::Request::builder()
        .method(method)
        .uri(URI)
        .header("accept-language", "en");
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn cell<'a>(m: &'a Value, category: &str, channel: &str) -> &'a Value {
    m["categories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["category"] == category)
        .unwrap_or_else(|| panic!("category {category}"))["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["channel"] == channel)
        .unwrap_or_else(|| panic!("channel {channel}"))
}

#[tokio::test]
async fn default_matrix() {
    let env = Env::new().await;
    // Bob has not linked Telegram: no telegram column anywhere.
    let (st, m) = call(&env.app(BOB), "GET", None).await;
    assert_eq!(st, StatusCode::OK, "{m}");
    let channels: Vec<_> = m["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["channel"].as_str().unwrap(),
                c["available"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        channels,
        vec![("in_app", true), ("email", true), ("sms", false)]
    );
    let cats: Vec<_> = m["categories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["category"].as_str().unwrap())
        .collect();
    assert_eq!(
        cats,
        vec![
            "security",
            "payment",
            "kyc",
            "orders",
            "tickets",
            "referral",
            "marketing"
        ]
    );
    for c in m["categories"].as_array().unwrap() {
        assert_eq!(c["channels"].as_array().unwrap().len(), 3, "{c}");
        assert!(!c["description"].as_str().unwrap().is_empty());
    }
    assert_eq!(
        *cell(&m, "orders", "in_app"),
        json!({"channel": "in_app", "enabled": true, "locked": false, "available": true})
    );
    assert_eq!(cell(&m, "orders", "email")["enabled"], true);
    // Marketing is opt-in: off on every channel until the customer switches it on.
    for ch in ["in_app", "email", "sms"] {
        assert_eq!(cell(&m, "marketing", ch)["enabled"], false, "{ch}");
    }
    assert_eq!(cell(&m, "orders", "sms")["enabled"], false);
    assert_eq!(cell(&m, "orders", "sms")["available"], false);
    // Alice linked Telegram: it appears, off by default, not available (no customer sender yet).
    let (_, m) = call(&env.app(ALICE), "GET", None).await;
    assert_eq!(m["channels"].as_array().unwrap().len(), 4);
    assert_eq!(cell(&m, "tickets", "telegram")["enabled"], false);
    assert_eq!(cell(&m, "tickets", "telegram")["available"], false);
}

#[tokio::test]
async fn transactional_categories_are_locked_on() {
    let env = Env::new().await;
    let app = env.app(ALICE);
    let (_, m) = call(&app, "GET", None).await;
    for cat in ["security", "payment", "kyc"] {
        for ch in ["in_app", "email", "sms"] {
            let c = cell(&m, cat, ch);
            assert_eq!(
                (c["enabled"].as_bool(), c["locked"].as_bool()),
                (Some(true), Some(true)),
                "{cat} {ch}"
            );
        }
    }
    for cat in ["orders", "tickets", "referral"] {
        assert_eq!(cell(&m, cat, "email")["locked"], false);
    }
    for cat in ["security", "payment", "kyc"] {
        let (st, e) = call(
            &app,
            "PATCH",
            Some(json!({"preferences": [{"category": cat, "channel": "email", "enabled": false}]})),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{cat}");
        assert_eq!(e["error"]["code"], "notification_locked");
    }
    // One refused entry applies none of the batch.
    let (st, _) = call(
        &app,
        "PATCH",
        Some(json!({"preferences": [
            {"category": "orders", "channel": "email", "enabled": false},
            {"category": "security", "channel": "sms", "enabled": false}
        ]})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, m) = call(&app, "GET", None).await;
    assert_eq!(cell(&m, "orders", "email")["enabled"], true);
    // Switching a locked cell "on" is accepted and writes nothing.
    let (st, _) = call(
        &app,
        "PATCH",
        Some(json!({"preferences": [{"category": "kyc", "channel": "email", "enabled": true}]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM notify.notification_preferences")
        .fetch_one(env.t.db().pool())
        .await
        .unwrap();
    assert_eq!(n, 0);
    // Unknown category, unknown channel and Telegram without a link.
    let (st, e) = call(
        &app,
        "PATCH",
        Some(json!({"preferences": [{"category": "nope", "channel": "email", "enabled": false}]})),
    )
    .await;
    assert_eq!(
        (st, e["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("validation_failed"))
    );
    let (st, _) = call(
        &app,
        "PATCH",
        Some(json!({"preferences": [{"category": "orders", "channel": "fax", "enabled": false}]})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, e) = call(
        &env.app(BOB),
        "PATCH",
        Some(json!({"preferences": [{"category": "orders", "channel": "telegram", "enabled": true}]})),
    )
    .await;
    assert_eq!(
        (st, e["error"]["code"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("notification_channel_not_linked")
        )
    );
}

#[tokio::test]
async fn patch_persists_per_user() {
    let env = Env::new().await;
    let app = env.app(ALICE);
    let (st, m) = call(
        &app,
        "PATCH",
        Some(json!({"preferences": [
            {"category": "orders", "channel": "email", "enabled": false},
            {"category": "tickets", "channel": "sms", "enabled": true},
            {"category": "referral", "channel": "telegram", "enabled": true}
        ]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{m}");
    assert_eq!(cell(&m, "orders", "email")["enabled"], false);
    let (_, m) = call(&app, "GET", None).await;
    assert_eq!(cell(&m, "orders", "email")["enabled"], false);
    assert_eq!(cell(&m, "orders", "in_app")["enabled"], true);
    assert_eq!(cell(&m, "tickets", "sms")["enabled"], true);
    assert_eq!(cell(&m, "referral", "telegram")["enabled"], true);
    // Bob is untouched; flipping back restores the default and keeps one row per cell.
    let (_, b) = call(&env.app(BOB), "GET", None).await;
    assert_eq!(cell(&b, "orders", "email")["enabled"], true);
    call(
        &app,
        "PATCH",
        Some(json!({"preferences": [{"category": "orders", "channel": "email", "enabled": true}]})),
    )
    .await;
    let (_, m) = call(&app, "GET", None).await;
    assert_eq!(cell(&m, "orders", "email")["enabled"], true);
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notify.notification_preferences WHERE category = 'orders' AND channel = 'email'",
    )
    .fetch_one(env.t.db().pool())
    .await
    .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn a_patch_stores_all_its_cells_in_one_statement() {
    let env = Env::new().await;
    let pool = env.t.db().pool();
    sqlx::raw_sql(
        "CREATE SEQUENCE notify.writes;
         CREATE FUNCTION notify.note_write() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN PERFORM nextval('notify.writes'); RETURN NULL; END $$;
         CREATE TRIGGER note_write AFTER INSERT ON notify.notification_preferences
             FOR EACH STATEMENT EXECUTE FUNCTION notify.note_write()",
    )
    .execute(pool)
    .await
    .unwrap();
    let cells = json!({"preferences": [
        {"category": "orders", "channel": "email", "enabled": true},
        {"category": "orders", "channel": "email", "enabled": false},
        {"category": "orders", "channel": "in_app", "enabled": false},
        {"category": "tickets", "channel": "sms", "enabled": true}
    ]});
    let (st, m) = call(&env.app(ALICE), "PATCH", Some(cells)).await;
    assert_eq!(st, StatusCode::OK, "{m}");
    assert_eq!(cell(&m, "orders", "email")["enabled"], false);
    assert_eq!(cell(&m, "orders", "in_app")["enabled"], false);
    assert_eq!(cell(&m, "tickets", "sms")["enabled"], true);
    let writes: i64 = sqlx::query_scalar("SELECT last_value FROM notify.writes WHERE is_called")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(writes, 1);
}

#[tokio::test]
async fn dispatcher_skips_disabled_channels_and_channels_without_provider() {
    let env = Env::new().await;
    let pool = env.t.db().pool();
    let alice = uid(ALICE);
    use DeliveryChannel::{Email, InApp, Sms};
    assert_eq!(
        mod_notify::decide(pool, &CATALOG, alice, "orders", Email, true)
            .await
            .unwrap(),
        Decision::Send
    );
    call(
        &env.app(ALICE),
        "PATCH",
        Some(
            json!({"preferences": [{"category": "orders", "channel": "email", "enabled": false}]}),
        ),
    )
    .await;
    assert_eq!(
        mod_notify::decide(pool, &CATALOG, alice, "orders", Email, true)
            .await
            .unwrap(),
        Decision::Disabled
    );
    // In-app is a separate cell; a locked category is always sent; Bob is unaffected.
    assert_eq!(
        mod_notify::decide(pool, &CATALOG, alice, "orders", InApp, true)
            .await
            .unwrap(),
        Decision::Send
    );
    assert_eq!(
        mod_notify::decide(pool, &CATALOG, alice, "payment", Email, true)
            .await
            .unwrap(),
        Decision::Send
    );
    assert_eq!(
        mod_notify::decide(pool, &CATALOG, uid(BOB), "orders", Email, true)
            .await
            .unwrap(),
        Decision::Send
    );
    // No provider wins over everything (SMS has none).
    assert_eq!(
        mod_notify::decide(pool, &CATALOG, alice, "payment", Sms, false)
            .await
            .unwrap(),
        Decision::NoProvider
    );
    assert_eq!(
        mod_notify::decide(pool, &CATALOG, uid(BOB), "orders", Sms, false)
            .await
            .unwrap(),
        Decision::NoProvider
    );
    // Event kinds map to categories; staff-only events have none.
    assert_eq!(
        CATALOG.category_of_event("orders.invoice_paid"),
        Some("payment")
    );
    assert_eq!(
        CATALOG.category_of_event("orders.completed"),
        Some("orders")
    );
    assert_eq!(CATALOG.category_of_event("kyc.rejected"), Some("kyc"));
    assert_eq!(CATALOG.category_of_event("inventory.low_stock"), None);
}

#[tokio::test]
async fn a_category_outside_the_catalog_is_an_error_not_a_send() {
    let env = Env::new().await;
    let pool = env.t.db().pool();
    let asked = mod_notify::decide(
        pool,
        &CATALOG,
        uid(ALICE),
        "marketting",
        DeliveryChannel::Email,
        true,
    )
    .await;
    assert!(
        matches!(&asked, Err(kit_db::sqlx::Error::InvalidArgument(m)) if m.contains("marketting")),
        "{asked:?}"
    );
}

#[tokio::test]
async fn a_delivery_is_claimed_once_until_it_is_released() {
    use DeliveryChannel::{Email, InApp};
    let env = Env::new().await;
    let pool = env.t.db().pool();
    let claim = |channel| mod_notify::claim_delivery(pool, "job-1", channel);
    assert!(claim(Email).await.unwrap());
    // A replay, also after a crash between the claim and the send.
    assert!(!claim(Email).await.unwrap());
    // Each channel has its own claim.
    assert!(claim(InApp).await.unwrap());
    mod_notify::release_delivery(pool, "job-1", Email)
        .await
        .unwrap();
    assert!(!claim(InApp).await.unwrap());
    assert!(claim(Email).await.unwrap());
    assert!(!claim(Email).await.unwrap());
    // Releasing what nobody claimed is fine.
    mod_notify::release_delivery(pool, "job-2", Email)
        .await
        .unwrap();
}

#[test]
fn every_documented_example_fits_its_schema() {
    Api::<Notify>::new()
        .module(mod_notify::routes())
        .validate_examples(&kit_api::ApiInfo {
            title: "t",
            version: "1",
            description: "",
        })
        .expect("examples");
}

#[tokio::test]
async fn nothing_is_stored_for_an_account_erased_during_the_request() {
    let e = Env::new().await;
    let body =
        json!({"preferences": [{"category": "marketing", "channel": "email", "enabled": true}]});
    let (st, v) = call(&e.app(9), "PATCH", Some(body)).await;
    assert_eq!(
        (st, &v["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("account_deleted"))
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM notify.notification_preferences")
        .fetch_one(e.t.db().pool())
        .await
        .unwrap();
    assert_eq!(n, 0);
}
