#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Notification preferences and ordinary order e-mails (NOT-10, NOT-06, decisions §77).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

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
use mod_notify::{
    CustomerMail, CustomerMailer, Decision, DeliveryChannel, MailOutcome, MailSink, Notify,
    NotifyError, Providers,
};
use ports::{
    PgConnection, PortError,
    kyc::KycPort,
    users::{StaffMember, UserDirectoryPort, UserSummary},
};
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: u128 = 7;
const BOB: u128 = 8;
const URI: &str = "/api/v1/me/notification-preferences";

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

#[derive(Default)]
struct Sink {
    sent: Mutex<Vec<(String, CustomerMail)>>,
    fail: Mutex<Option<NotifyError>>,
}

#[async_trait::async_trait]
impl MailSink for Sink {
    async fn send_mail(&self, to: &str, mail: &CustomerMail) -> Result<(), NotifyError> {
        if let Some(e) = self.fail.lock().unwrap().clone() {
            return Err(e);
        }
        self.sent.lock().unwrap().push((to.into(), mail.clone()));
        Ok(())
    }
}

/// Alice (7) has an e-mail; Telegram is linked only for Alice.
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
                status: "active".into(),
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

struct NoKyc;

#[async_trait::async_trait]
impl KycPort for NoKyc {
    async fn level(&self, _c: &mut PgConnection, _u: Uuid) -> Result<u8, PortError> {
        Ok(0)
    }
}

struct Env {
    t: TestDb,
    sink: Arc<Sink>,
}

impl Env {
    async fn new() -> Env {
        kit_http::i18n::register(mod_notify::MESSAGES);
        let t = TestDb::new(&[&mod_notify::MIGRATIONS]).await;
        Env {
            t,
            sink: Arc::new(Sink::default()),
        }
    }

    fn app(&self, user: u128) -> Router {
        let state = Notify::new(self.t.db().clone())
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

    fn mailer(&self) -> CustomerMailer {
        CustomerMailer::new(
            self.t.db().pool().clone(),
            Arc::new(Dir),
            Arc::new(NoKyc),
            Some(self.sink.clone()),
            "Acme",
        )
    }

    fn sent(&self) -> Vec<(String, CustomerMail)> {
        self.sink.sent.lock().unwrap().clone()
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

fn status_changed(to: &str) -> Value {
    json!({"order_id": uid(500), "number": "48213907", "user_id": uid(ALICE), "from": "paid", "to": to})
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
    // Marketing is opt-in: off on every channel until the customer switches it on (§100).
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
async fn dispatcher_skips_disabled_channels_and_channels_without_provider() {
    let env = Env::new().await;
    let pool = env.t.db().pool();
    let alice = uid(ALICE);
    use DeliveryChannel::{Email, InApp, Sms};
    assert_eq!(
        mod_notify::decide(pool, alice, "orders", Email, true)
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
        mod_notify::decide(pool, alice, "orders", Email, true)
            .await
            .unwrap(),
        Decision::Disabled
    );
    // In-app is a separate cell; a locked category is always sent; Bob is unaffected.
    assert_eq!(
        mod_notify::decide(pool, alice, "orders", InApp, true)
            .await
            .unwrap(),
        Decision::Send
    );
    assert_eq!(
        mod_notify::decide(pool, alice, "payment", Email, true)
            .await
            .unwrap(),
        Decision::Send
    );
    assert_eq!(
        mod_notify::decide(pool, uid(BOB), "orders", Email, true)
            .await
            .unwrap(),
        Decision::Send
    );
    // No provider wins over everything (SMS has none).
    assert_eq!(
        mod_notify::decide(pool, alice, "payment", Sms, false)
            .await
            .unwrap(),
        Decision::NoProvider
    );
    assert_eq!(
        mod_notify::decide(pool, uid(BOB), "orders", Sms, false)
            .await
            .unwrap(),
        Decision::NoProvider
    );
    // Event kinds map to categories; staff-only events have none.
    assert_eq!(
        mod_notify::category_of_event("orders.invoice_paid"),
        Some("payment")
    );
    assert_eq!(
        mod_notify::category_of_event("orders.completed"),
        Some("orders")
    );
    assert_eq!(mod_notify::category_of_event("kyc.rejected"), Some("kyc"));
    assert_eq!(mod_notify::category_of_event("inventory.low_stock"), None);
    // Without a provider the mailer sends nothing and records nothing.
    let no_sink = CustomerMailer::new(pool.clone(), Arc::new(Dir), Arc::new(NoKyc), None, "Acme");
    let o = no_sink
        .handle_order_event(
            uid(1),
            "orders.invoice_paid",
            &json!({"user_id": uid(BOB), "number": "1001"}),
        )
        .await
        .unwrap();
    assert_eq!(o, MailOutcome::NoSink);
}

#[tokio::test]
async fn order_status_mail_is_sent_once_per_event() {
    let env = Env::new().await;
    let m = env.mailer();
    let job = uid(900);
    assert_eq!(
        m.handle_order_event(
            job,
            "orders.order_status_changed",
            &status_changed("completed")
        )
        .await
        .unwrap(),
        MailOutcome::Sent
    );
    // The same outbox job replayed sends nothing.
    assert_eq!(
        m.handle_order_event(
            job,
            "orders.order_status_changed",
            &status_changed("completed")
        )
        .await
        .unwrap(),
        MailOutcome::AlreadySent
    );
    let sent = env.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, format!("u{ALICE}@example.test"));
    assert_eq!(sent[0].1.subject, "Order 48213907 on Acme is complete");
    assert!(sent[0].1.text.contains("48213907") && !sent[0].1.text.contains("{{"));
    // A later, different event on the same order mails again; other statuses do not.
    assert_eq!(
        m.handle_order_event(
            uid(901),
            "orders.order_status_changed",
            &status_changed("in_progress")
        )
        .await
        .unwrap(),
        MailOutcome::Sent
    );
    for to in ["awaiting_customer", "expired", "rejected"] {
        assert_eq!(
            m.handle_order_event(uid(902), "orders.order_status_changed", &status_changed(to))
                .await
                .unwrap(),
            MailOutcome::Ignored,
            "{to}"
        );
    }
    // Paid and refunded.
    let paid =
        json!({"invoice_id": uid(600), "number": "INV-77", "user_id": uid(ALICE), "total": "1000"});
    assert_eq!(
        m.handle_order_event(uid(903), "orders.invoice_paid", &paid)
            .await
            .unwrap(),
        MailOutcome::Sent
    );
    let refund = json!({"order_id": uid(500), "number": "48213907", "user_id": uid(ALICE), "amount": "1000"});
    assert_eq!(
        m.handle_order_event(uid(904), "orders.order_refunded", &refund)
            .await
            .unwrap(),
        MailOutcome::Sent
    );
    let subjects: Vec<String> = env.sent().into_iter().map(|s| s.1.subject).collect();
    assert_eq!(
        subjects,
        vec![
            "Order 48213907 on Acme is complete",
            "Order 48213907 on Acme is in progress",
            "Payment received on Acme",
            "Order 48213907 on Acme was refunded",
        ]
    );
    // Temporary provider trouble retries and frees the claim; the retry then sends once.
    *env.sink.fail.lock().unwrap() = Some(NotifyError::Unreachable);
    let again = uid(905);
    assert!(
        m.handle_order_event(again, "orders.order_refunded", &refund)
            .await
            .is_err()
    );
    *env.sink.fail.lock().unwrap() = None;
    assert_eq!(
        m.handle_order_event(again, "orders.order_refunded", &refund)
            .await
            .unwrap(),
        MailOutcome::Sent
    );
    assert_eq!(
        m.handle_order_event(again, "orders.order_refunded", &refund)
            .await
            .unwrap(),
        MailOutcome::AlreadySent
    );
    assert_eq!(env.sent().len(), 5);
    // Malformed payloads are final errors.
    assert!(
        m.handle_order_event(uid(906), "orders.invoice_paid", &json!({"number": "1"}))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn disabled_category_gets_no_email_and_locked_ones_still_do() {
    let env = Env::new().await;
    let m = env.mailer();
    call(
        &env.app(ALICE),
        "PATCH",
        Some(
            json!({"preferences": [{"category": "orders", "channel": "email", "enabled": false}]}),
        ),
    )
    .await;
    assert_eq!(
        m.handle_order_event(
            uid(910),
            "orders.order_status_changed",
            &status_changed("completed")
        )
        .await
        .unwrap(),
        MailOutcome::Disabled
    );
    assert!(env.sent().is_empty());
    // The skipped event left no claim: switching back on and a retry would send.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM notify.deliveries")
        .fetch_one(env.t.db().pool())
        .await
        .unwrap();
    assert_eq!(n, 0);
    // Payment mails (locked) are unaffected; Bob (default on) still gets order mails.
    let paid = json!({"invoice_id": uid(600), "number": "INV-77", "user_id": uid(ALICE)});
    assert_eq!(
        m.handle_order_event(uid(911), "orders.invoice_paid", &paid)
            .await
            .unwrap(),
        MailOutcome::Sent
    );
    let bob = json!({"order_id": uid(501), "number": "5", "user_id": uid(BOB), "from": "paid", "to": "completed"});
    assert_eq!(
        m.handle_order_event(uid(912), "orders.order_status_changed", &bob)
            .await
            .unwrap(),
        MailOutcome::Sent
    );
    assert_eq!(env.sent().len(), 2);
    // Existing mails honour the category too: the expiry reminder is in `orders`.
    let kind = "orders.expiry_reminder";
    assert_eq!(mod_notify::category_of_event(kind), Some("orders"));
}
