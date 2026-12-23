//! Notifications, broadcasts, staff messages and the live stream through the API.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod support;

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{StatusCode, header},
    middleware::{self, Next},
    response::Response,
};
use chrono::{DateTime, Duration, Utc};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::{Uuid, testing::TestDb};
use ports::{
    PgConnection, PortError,
    users::{StaffMember, UserDirectoryPort, UserSummary},
};
use serde_json::{Value, json};
use support::{Inbox, handle_event};
use tower::ServiceExt;

async fn db() -> TestDb {
    TestDb::new(&[&mod_inbox::MIGRATIONS]).await
}

/// Every user "joined" at the given time (the broadcast visibility rule reads it).
struct Users(Option<DateTime<Utc>>);

#[async_trait::async_trait]
impl UserDirectoryPort for Users {
    async fn summaries(
        &self,
        _: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        Ok(self
            .0
            .map(|created_at| {
                ids.iter()
                    .map(|id| UserSummary {
                        id: *id,
                        created_at,
                        status: "active".to_owned(),
                        verified_phone: None,
                        display_name: None,
                        verified_email: None,
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn staff_with_permission(
        &self,
        _: &mut PgConnection,
        _: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(vec![])
    }
}

fn long_ago() -> DateTime<Utc> {
    Utc::now() - Duration::days(3650)
}

fn app(t: &TestDb, user: Uuid) -> Router {
    app_with(t, user, &[], Some(long_ago()))
}

fn app_with(t: &TestDb, user: Uuid, perms: &[&str], joined: Option<DateTime<Utc>>) -> Router {
    router_for(
        &Inbox::new(t.db().clone(), Arc::new(Users(joined))),
        user,
        perms,
    )
}

/// The routes for one caller on a shared module state (several callers, one hub).
fn router_for(inbox: &Inbox, user: Uuid, perms: &[&str]) -> Router {
    let principal = Principal {
        user_id: Some(user.to_string()),
        permissions: perms
            .iter()
            .map(|p| (*p).to_owned())
            .collect::<BTreeSet<_>>(),
        ..Default::default()
    };
    Api::<Inbox>::new()
        .module(support::routes())
        .router()
        .layer(middleware::from_fn(move |mut req: Request, next: Next| {
            let p = principal.clone();
            async move {
                req.extensions_mut().insert(p);
                Ok::<Response, std::convert::Infallible>(next.run(req).await)
            }
        }))
        .layer(middleware::from_fn(kit_http::i18n::localize))
        .with_state(inbox.clone())
}

async fn call(app: &Router, method: &str, uri: &str, lang: Option<&str>) -> (StatusCode, Value) {
    let mut b = axum::http::Request::builder().method(method).uri(uri);
    if let Some(l) = lang {
        b = b.header(header::ACCEPT_LANGUAGE, l);
    }
    let resp = app
        .clone()
        .oneshot(b.body(Body::empty()).expect("req"))
        .await
        .expect("resp");
    let st = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (st, v)
}

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

async fn invoice_paid(t: &TestDb, user: Uuid, invoice: u128, total: &str) -> bool {
    let payload = json!({
        "invoice_id": uid(invoice), "number": format!("INV-{invoice}"), "user_id": user,
        "total": total, "currency": "IRR", "via": "wallet", "voucher_code": null, "order_ids": [],
    });
    handle_event(
        t.db().pool(),
        support::INVOICE_PAID_EVENT,
        kit_db::new_id(),
        &payload,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn handler_creates_one_row_and_replay_none() {
    let t = db().await;
    let user = uid(1);
    assert!(invoice_paid(&t, user, 100, "12500000").await);
    assert!(!invoice_paid(&t, user, 100, "12500000").await); // replay, new job id
    let n: i64 = sqlx_count(&t).await;
    assert_eq!(n, 1);

    // Status events replay by job id.
    let job = kit_db::new_id();
    let p = json!({"order_id": uid(5), "number": "A1", "user_id": user, "from": "awaiting_review", "to": "in_progress"});
    for expect in [true, false] {
        let created = handle_event(t.db().pool(), support::ORDER_STATUS_CHANGED_EVENT, job, &p)
            .await
            .unwrap();
        assert_eq!(created, expect);
    }
    // Statuses with their own event, unknown events and invoice-purpose payments are no-ops.
    let refunded = json!({"order_id": uid(5), "number": "A1", "user_id": user, "to": "refunded"});
    assert!(
        !handle_event(
            t.db().pool(),
            support::ORDER_STATUS_CHANGED_EVENT,
            kit_db::new_id(),
            &refunded
        )
        .await
        .unwrap()
    );
    assert!(
        !handle_event(t.db().pool(), "orders.other", kit_db::new_id(), &p)
            .await
            .unwrap()
    );
    let pay = |purpose: &str| json!({"payment_id": uid(9), "user_id": user, "purpose": purpose, "amount": "50000"});
    assert!(
        !handle_event(
            t.db().pool(),
            support::PAYMENT_SUCCEEDED_EVENT,
            kit_db::new_id(),
            &pay("invoice")
        )
        .await
        .unwrap()
    );
    assert!(
        handle_event(
            t.db().pool(),
            support::PAYMENT_SUCCEEDED_EVENT,
            kit_db::new_id(),
            &pay("topup")
        )
        .await
        .unwrap()
    );
    // Delivery and refund.
    let d = json!({"order_id": uid(5), "number": "A1", "user_id": user});
    assert!(
        handle_event(
            t.db().pool(),
            support::DELIVERY_UPDATED_EVENT,
            kit_db::new_id(),
            &d
        )
        .await
        .unwrap()
    );
    let r = json!({"order_id": uid(5), "number": "A1", "user_id": user, "amount": "100000", "currency": "IRR"});
    assert!(
        handle_event(
            t.db().pool(),
            support::ORDER_REFUNDED_EVENT,
            kit_db::new_id(),
            &r
        )
        .await
        .unwrap()
    );
    assert!(
        !handle_event(
            t.db().pool(),
            support::ORDER_REFUNDED_EVENT,
            kit_db::new_id(),
            &r
        )
        .await
        .unwrap()
    );
    // Ticket replies: staff answers notify the customer once per job, customer messages never.
    let tr = |by: &str| json!({"ticket_id": uid(8), "number": "T-1001", "user_id": user, "by": by});
    let job = kit_db::new_id();
    let reply = |job, by: &'static str| {
        let pool = t.db().pool().clone();
        let p = tr(by);
        async move {
            handle_event(&pool, support::TICKET_REPLIED_EVENT, job, &p)
                .await
                .unwrap()
        }
    };
    assert!(reply(job, "staff").await);
    assert!(!reply(job, "staff").await);
    assert!(!reply(kit_db::new_id(), "customer").await);
    assert_eq!(sqlx_count(&t).await, 6);
    let row: (String, Option<String>) = kit_db::sqlx::query_as(
        "SELECT kind, link FROM inbox.notifications WHERE kind = 'ticket_replied'",
    )
    .fetch_one(t.db().pool())
    .await
    .unwrap();
    assert_eq!(row.0, "ticket_replied");
    assert_eq!(row.1, Some(format!("/panel/tickets/{}", uid(8))));
}

async fn sqlx_count(t: &TestDb) -> i64 {
    kit_db::sqlx::query_scalar("SELECT count(*) FROM inbox.notifications")
        .fetch_one(t.db().pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn list_filter_paging_and_newest_first() {
    let t = db().await;
    let user = uid(1);
    for i in 1..=5u128 {
        invoice_paid(&t, user, i, "10000").await;
        // Distinct created_at so the order is deterministic.
        kit_db::sqlx::query("UPDATE inbox.notifications SET created_at = now() - make_interval(mins => $2) WHERE dedupe_key = $1")
            .bind(format!("orders.invoice_paid:{}", uid(i)))
            .bind(i32::try_from(i).unwrap())
            .execute(t.db().pool())
            .await
            .unwrap();
    }
    let a = app(&t, user);
    let (st, v) = call(&a, "GET", "/api/v1/notifications?page_size=2", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["count"], 5);
    let r = v["results"].as_array().unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(r[0]["params"]["number"], "INV-1"); // newest first
    assert_eq!(r[0]["link"], format!("/panel/invoices/{}", uid(1)));
    let (_, p3) = call(&a, "GET", "/api/v1/notifications?page_size=2&page=3", None).await;
    assert_eq!(p3["results"].as_array().unwrap().len(), 1);
    let (st, _) = call(&a, "GET", "/api/v1/notifications?page_size=2&page=4", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let id = r[0]["id"].as_str().unwrap().to_owned();
    call(
        &a,
        "POST",
        &format!("/api/v1/notifications/{id}/read"),
        None,
    )
    .await;
    let (_, un) = call(&a, "GET", "/api/v1/notifications?unread=true", None).await;
    assert_eq!(un["count"], 4);
    let (_, rd) = call(&a, "GET", "/api/v1/notifications?unread=false", None).await;
    assert_eq!(rd["count"], 1);
    let (_, all) = call(&a, "GET", "/api/v1/notifications", None).await;
    assert_eq!(all["count"], 5);
}

#[tokio::test]
async fn scoping_other_user_cannot_see_or_read() {
    let t = db().await;
    let (alice, bob) = (uid(1), uid(2));
    invoice_paid(&t, alice, 1, "10000").await;
    let a = app(&t, alice);
    let b = app(&t, bob);
    let (_, v) = call(&a, "GET", "/api/v1/notifications", None).await;
    let id = v["results"][0]["id"].as_str().unwrap().to_owned();

    let (_, list) = call(&b, "GET", "/api/v1/notifications", None).await;
    assert_eq!(list["count"], 0);
    let (st, _) = call(
        &b,
        "POST",
        &format!("/api/v1/notifications/{id}/read"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = call(&b, "POST", "/api/v1/notifications/not-a-uuid/read", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (_, c) = call(&b, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(c["count"], 0);
    assert!(c["latest_at"].is_null());
    let (_, all) = call(&b, "POST", "/api/v1/notifications/read-all", None).await;
    assert_eq!(all["updated"], 0);
    // Alice's row is still unread.
    let (_, c) = call(&a, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(c["count"], 1);
}

#[tokio::test]
async fn read_is_idempotent_and_read_all_counts() {
    let t = db().await;
    let user = uid(1);
    for i in 1..=3u128 {
        invoice_paid(&t, user, i, "10000").await;
    }
    let a = app(&t, user);
    let (_, c) = call(&a, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(c["count"], 3);
    assert!(c["latest_at"].is_string());

    let (_, v) = call(&a, "GET", "/api/v1/notifications", None).await;
    let id = v["results"][0]["id"].as_str().unwrap().to_owned();
    let uri = format!("/api/v1/notifications/{id}/read");
    let (st, first) = call(&a, "POST", &uri, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(first["read_at"].is_string());
    let (_, second) = call(&a, "POST", &uri, None).await;
    assert_eq!(first["read_at"], second["read_at"]);

    let (_, all) = call(&a, "POST", "/api/v1/notifications/read-all", None).await;
    assert_eq!(all["updated"], 2);
    let (_, again) = call(&a, "POST", "/api/v1/notifications/read-all", None).await;
    assert_eq!(again["updated"], 0);
    // Unread count drops to 0, but latest_at still reports the newest notification.
    let (_, c) = call(&a, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(c["count"], 0);
    assert!(c["latest_at"].is_string());
}

#[tokio::test]
async fn rendering_follows_the_request_locale() {
    let t = db().await;
    let user = uid(1);
    invoice_paid(&t, user, 1, "12500000").await;
    let p = json!({"order_id": uid(5), "number": "A1", "user_id": user, "to": "awaiting_customer"});
    handle_event(
        t.db().pool(),
        support::ORDER_STATUS_CHANGED_EVENT,
        kit_db::new_id(),
        &p,
    )
    .await
    .unwrap();
    let a = app(&t, user);
    let get = |lang: Option<&'static str>| {
        let a = a.clone();
        async move { call(&a, "GET", "/api/v1/notifications", lang).await.1 }
    };
    let fa = get(None).await;
    let en = get(Some("en")).await;
    let ar = get(Some("ar")).await;
    let find = |v: &Value, kind: &str| {
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["kind"] == kind)
            .unwrap()
            .clone()
    };
    let (f, e, r) = (
        find(&fa, "invoice_paid"),
        find(&en, "invoice_paid"),
        find(&ar, "invoice_paid"),
    );
    assert_ne!(f["title"], e["title"]);
    assert_ne!(f["title"], r["title"]);
    assert_eq!(e["body"], "Invoice INV-1 for 1,250,000 toman was paid.");
    assert!(f["body"].as_str().unwrap().contains("1,250,000"));
    let s = find(&en, "order_status_changed");
    assert_eq!(s["body"], "Order A1 is now \"Awaiting your reply\".");
    assert_ne!(find(&fa, "order_status_changed")["body"], s["body"]);
    // Raw params are kept, not rendered text.
    assert_eq!(e["params"]["total"], "12500000");
}

#[tokio::test]
async fn route_table_is_valid_and_messages_cover_every_code() {
    let api = Api::<Inbox>::new().module(support::routes());
    api.validate().expect("valid route table");
    kit_http::i18n::register(mod_inbox::MESSAGES);
    let known = kit_http::i18n::registered_codes();
    for code in api.error_codes() {
        assert!(known.contains(&code), "no message for {code}");
    }
    for m in mod_inbox::MESSAGES.iter().chain(support::MESSAGES) {
        assert!(
            !m.fa.is_empty() && !m.ar.is_empty() && !m.en.is_empty(),
            "{}",
            m.code
        );
    }
    // Every event kind has a title and body, and every order status a label.
    let codes: Vec<&str> = support::MESSAGES.iter().map(|m| m.code).collect();
    for k in support::NotificationKind::ALL {
        if matches!(
            k,
            support::NotificationKind::Broadcast | support::NotificationKind::StaffMessage
        ) {
            continue; // broadcasts and staff messages carry the author's own text
        }
        for part in ["title", "body"] {
            let c = format!("inbox_{}_{part}", k.as_str());
            assert!(codes.contains(&c.as_str()), "missing {c}");
        }
    }
    for s in [
        "unpaid",
        "awaiting_review",
        "in_progress",
        "awaiting_customer",
        "completed",
        "expired",
        "rejected",
        "refunded",
    ] {
        let c = format!("inbox_status_{s}");
        assert!(codes.contains(&c.as_str()), "missing {c}");
    }
}

// ------------------------------------------------------------------ expiry

fn reminder(number: &str, expires: &str, days_left: i64) -> ports::orders::ExpiryReminder {
    ports::orders::ExpiryReminder {
        order_id: uid(5),
        number: number.to_owned(),
        product: ports::orders::LocalizedName {
            fa: "اسپاتیفای".into(),
            en: "Spotify".into(),
            ar: "سبوتيفاي".into(),
        },
        expires_at: expires.parse().unwrap(),
        days_left,
    }
}

#[tokio::test]
async fn an_expired_order_notifies_once_per_job_and_links_the_order() {
    let t = db().await;
    let user = uid(1);
    let p = json!({"order_id": uid(5), "number": "A1", "user_id": user, "from": "completed",
                   "to": "expired", "auto": true});
    let job = kit_db::new_id();
    for expect in [true, false] {
        let created = handle_event(t.db().pool(), support::ORDER_STATUS_CHANGED_EVENT, job, &p)
            .await
            .unwrap();
        assert_eq!(created, expect);
    }
    let (st, v) = call(&app(&t, user), "GET", "/api/v1/notifications", Some("en")).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let item = &v["results"][0];
    assert_eq!(item["kind"], "order_status_changed");
    assert_eq!(item["link"], "/panel/orders/A1");
    assert_eq!(item["body"], "Order A1 is now \"Expired\".");
}

#[tokio::test]
async fn expiry_reminders_become_localized_items_deduped_per_threshold_and_date() {
    let t = db().await;
    let user = uid(1);
    let r = reminder("A1", "2026-12-17T21:00:00Z", 3);
    let make = |r: ports::orders::ExpiryReminder, before: i32| {
        let pool = t.db().pool().clone();
        async move {
            support::handle_expiry_reminder(&pool, user, &r, before)
                .await
                .unwrap()
        }
    };
    assert!(make(r.clone(), 3).await);
    assert!(!make(r.clone(), 3).await, "a retry is a no-op");
    // Another threshold, and the same threshold for an extended date, are new reminders.
    assert!(make(reminder("A1", "2026-12-17T21:00:00Z", 1), 1).await);
    assert!(make(reminder("A1", "2027-01-17T21:00:00Z", 3), 3).await);
    assert_eq!(sqlx_count(&t).await, 3);

    let a = app(&t, user);
    for (lang, title, body) in [
        (
            "en",
            "Your order is about to expire",
            "Order A1 (Spotify) expires in 3 days, on 2026-12-18.",
        ),
        (
            "fa",
            "سفارش شما در آستانهٔ انقضاست",
            "سفارش A1 (اسپاتیفای) 3 روز دیگر، در تاریخ 1405/09/27 منقضی می‌شود.",
        ),
        (
            "ar",
            "طلبك على وشك الانتهاء",
            "ينتهي الطلب A1 (سبوتيفاي) بعد 3 أيام، بتاريخ 2026-12-18.",
        ),
    ] {
        let (st, v) = call(&a, "GET", "/api/v1/notifications", Some(lang)).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let item = v["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| {
                i["params"]["days_left"] == 3 && i["params"]["expires_at"] == "2026-12-17T21:00:00Z"
            })
            .expect("item");
        assert_eq!(item["kind"], "order_expiry_reminder", "{lang}");
        assert_eq!(item["title"], title, "{lang}");
        assert_eq!(item["body"], body, "{lang}");
        assert_eq!(item["link"], "/panel/orders/A1", "{lang}");
    }
    // An order number that cannot be a path segment gives no link.
    assert!(make(reminder("../x", "2026-12-20T00:00:00Z", 3), 3).await);
    let link: Option<String> = kit_db::sqlx::query_scalar(
        "SELECT link FROM inbox.notifications WHERE params->>'number' = '../x'",
    )
    .fetch_one(t.db().pool())
    .await
    .unwrap();
    assert_eq!(link, None);
}

// ------------------------------------------------------------------ staff broadcasts

const MANAGE: &str = "notifications.manage";
const BASE: &str = "/api/v1/admin/notifications/broadcasts";

async fn send(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut b = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header(header::ACCEPT_LANGUAGE, "en");
    let body = match body {
        Some(v) => {
            b = b.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = app
        .clone()
        .oneshot(b.body(body).expect("req"))
        .await
        .expect("resp");
    let st = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn staff(t: &TestDb) -> Router {
    app_with(t, uid(900), &[MANAGE], Some(long_ago()))
}

/// Creates a broadcast through the staff API and returns its id.
async fn broadcast(t: &TestDb, body: Value) -> String {
    let (st, v) = send(&staff(t), "POST", BASE, Some(body)).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    v["id"].as_str().unwrap().to_owned()
}

fn plain(audience: &str, title: &str) -> Value {
    json!({"audience": audience, "title": title, "body": "Body text"})
}

async fn titles(app: &Router) -> Vec<String> {
    let (st, v) = call(
        app,
        "GET",
        "/api/v1/notifications?page_size=100",
        Some("en"),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["title"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn staff_endpoints_need_the_permission() {
    let t = db().await;
    let plain_user = app(&t, uid(1));
    let id = broadcast(&t, plain("all", "x")).await;
    for (m, uri, body) in [
        ("GET", BASE.to_owned(), None),
        ("POST", BASE.to_owned(), Some(plain("all", "y"))),
        (
            "PATCH",
            format!("{BASE}/{id}"),
            Some(json!({"active": false})),
        ),
    ] {
        let (st, _) = send(&plain_user, m, &uri, body).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{m} {uri}");
    }
    // The permission is a declared one, so the owner role and role editors can grant it.
    assert!(mod_inbox::PERMISSIONS.contains(&MANAGE));
}

#[tokio::test]
async fn staff_create_validates_and_trims() {
    let t = db().await;
    let s = staff(&t);
    let (st, v) = send(
        &s,
        "POST",
        BASE,
        Some(json!({"audience": "all", "title": "  ", "body": ""})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(v["error"]["fields"]["title"].is_array(), "{v}");
    assert!(v["error"]["fields"]["body"].is_array(), "{v}");

    let long_title = "t".repeat(151);
    let long_body = "b".repeat(2001);
    let (st, v) = send(
        &s,
        "POST",
        BASE,
        Some(json!({"audience": "all", "title": long_title, "body": long_body})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(v["error"]["fields"]["title"].is_array() && v["error"]["fields"]["body"].is_array());
    // The limits themselves are fine.
    let ok = json!({"audience": "all", "title": "t".repeat(150), "body": "b".repeat(2000)});
    assert_eq!(
        send(&s, "POST", BASE, Some(ok)).await.0,
        StatusCode::CREATED
    );

    for bad in [
        "https://evil.example/panel/x",
        "//evil.example",
        "/panel",
        "/panel/",
        "/other/page",
        "javascript:alert(1)",
        "/panel/../admin",
        "/panel/a b",
        "/panel//x",
        "/panel/a\\b",
    ] {
        let mut b = plain("all", "L");
        b["link"] = json!(bad);
        let (st, v) = send(&s, "POST", BASE, Some(b)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert!(v["error"]["fields"]["link"].is_array(), "{bad}");
    }
    // Unknown audience is a malformed body.
    let (st, _) = send(&s, "POST", BASE, Some(plain("staff", "A"))).await;
    assert!(st.is_client_error());

    // ends_at must be after starts_at.
    let now = Utc::now();
    let mut b = plain("all", "W");
    b["starts_at"] = json!(now);
    b["ends_at"] = json!(now - Duration::hours(1));
    let (st, v) = send(&s, "POST", BASE, Some(b)).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(v["error"]["fields"]["ends_at"].is_array());

    // Trimmed, created with defaults, audit written, creator recorded.
    let mut b = plain("customers", "  Hello  ");
    b["link"] = json!(" /panel/wallet ");
    let (st, v) = send(&s, "POST", BASE, Some(b)).await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(v["title"], "Hello");
    assert_eq!(v["link"], "/panel/wallet");
    assert_eq!(v["active"], true);
    assert_eq!(v["read_count"], 0);
    assert_eq!(v["created_by"], uid(900).to_string());
    let n: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM inbox.broadcast_audit WHERE action = 'create'",
    )
    .fetch_one(t.db().pool())
    .await
    .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn staff_patch_list_and_deactivate() {
    let t = db().await;
    let s = staff(&t);
    let mut b = plain("all", "First");
    b["link"] = json!("/panel/wallet");
    b["ends_at"] = json!(Utc::now() + Duration::days(1));
    let id = broadcast(&t, b).await;
    let second = broadcast(&t, plain("resellers", "Second")).await;

    // Partial update keeps the rest; null clears link and ends_at.
    let uri = format!("{BASE}/{id}");
    let (st, v) = send(
        &s,
        "PATCH",
        &uri,
        Some(json!({"title": "Renamed", "audience": "customers"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        (v["title"].as_str(), v["audience"].as_str()),
        (Some("Renamed"), Some("customers"))
    );
    assert_eq!(v["link"], "/panel/wallet");
    assert!(v["ends_at"].is_string());
    let (_, v) = send(
        &s,
        "PATCH",
        &uri,
        Some(json!({"link": null, "ends_at": null})),
    )
    .await;
    assert!(v["link"].is_null() && v["ends_at"].is_null());

    // Validation on patch, 404 for unknown / malformed ids.
    let (st, v) = send(
        &s,
        "PATCH",
        &uri,
        Some(json!({"title": "", "link": "http://x"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(v["error"]["fields"]["title"].is_array() && v["error"]["fields"]["link"].is_array());
    let (st, _) = send(
        &s,
        "PATCH",
        &uri,
        Some(json!({"ends_at": "2001-01-01T00:00:00Z"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let missing = format!("{BASE}/{}", uid(77));
    assert_eq!(
        send(&s, "PATCH", &missing, Some(json!({"active": false})))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&s, "PATCH", &format!("{BASE}/nope"), Some(json!({})))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    // No hard delete.
    assert_eq!(
        send(&s, "DELETE", &uri, None).await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );

    // Deactivate, then filter.
    let (_, v) = send(
        &s,
        "PATCH",
        &format!("{BASE}/{second}"),
        Some(json!({"active": false})),
    )
    .await;
    assert_eq!(v["active"], false);
    let (_, all) = send(&s, "GET", BASE, None).await;
    assert_eq!(all["count"], 2);
    let (_, on) = send(&s, "GET", &format!("{BASE}?active=true"), None).await;
    assert_eq!(on["count"], 1);
    assert_eq!(on["results"][0]["id"], id);
    let (_, off) = send(&s, "GET", &format!("{BASE}?active=false"), None).await;
    assert_eq!(off["count"], 1);
    assert_eq!(off["results"][0]["id"], second);
    assert_eq!(
        send(&s, "GET", &format!("{BASE}?page=9"), None).await.0,
        StatusCode::NOT_FOUND
    );
    let actions: Vec<String> = kit_db::sqlx::query_scalar(
        "SELECT action FROM inbox.broadcast_audit ORDER BY created_at, id",
    )
    .fetch_all(t.db().pool())
    .await
    .unwrap();
    assert!(actions.contains(&"deactivate".to_owned()) && actions.contains(&"update".to_owned()));
}

#[tokio::test]
async fn unknown_broadcast_fields_are_refused() {
    let t = db().await;
    let s = staff(&t);
    let mut b = plain("all", "First");
    b["start_at"] = json!(Utc::now());
    let (st, v) = send(&s, "POST", BASE, Some(b)).await;
    assert!(st.is_client_error(), "{st} {v}");
    let id = broadcast(&t, plain("all", "First")).await;
    // The start cannot be changed: saying so beats answering 200 and keeping it.
    let body = json!({"title": "Second", "starts_at": Utc::now()});
    let (st, v) = send(&s, "PATCH", &format!("{BASE}/{id}"), Some(body)).await;
    assert!(st.is_client_error(), "{st} {v}");
    let (_, v) = send(&s, "GET", BASE, None).await;
    assert_eq!(
        (&v["count"], &v["results"][0]["title"]),
        (&json!(1), &json!("First"))
    );
}

#[tokio::test]
async fn a_patch_that_changes_nothing_is_not_audited_and_wakes_nobody() {
    use ports::audit::AuditSource as _;

    let t = db().await;
    let s = staff(&t);
    let mut b = plain("all", "First");
    b["ends_at"] = json!(Utc::now() + Duration::days(1));
    let id = broadcast(&t, b).await;
    let uri = format!("{BASE}/{id}");
    let (_, before) = send(&s, "GET", BASE, None).await;
    let before = &before["results"][0];
    let mut heard = sqlx::postgres::PgListener::connect_with(t.db().pool())
        .await
        .unwrap();
    heard.listen("inbox_changed").await.unwrap();
    for same in [
        json!({}),
        json!({"title": " First ", "active": true, "link": null, "audience": "all",
               "body": "Body text", "ends_at": before["ends_at"]}),
    ] {
        let (st, v) = send(&s, "PATCH", &uri, Some(same)).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(&v, before);
    }
    // Only real changes are named.
    for change in [
        json!({"title": "Second", "link": "/panel/wallet", "active": true}),
        json!({"active": false, "title": "Second"}),
        json!({"active": false, "title": "Third"}),
    ] {
        let (st, v) = send(&s, "PATCH", &uri, Some(change)).await;
        assert_eq!(st, StatusCode::OK, "{v}");
    }
    for _ in 0..3 {
        tokio::time::timeout(WAIT, heard.recv())
            .await
            .expect("a signal per change")
            .unwrap();
    }
    let more = tokio::time::timeout(std::time::Duration::from_millis(300), heard.recv()).await;
    assert!(more.is_err(), "a signal for nothing");
    let mut conn = t.db().pool().acquire().await.unwrap();
    let mut entries: Vec<(String, String)> = mod_inbox::AuditService
        .entries(&mut conn, &ports::audit::AuditFilter::default(), None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.action, e.summary))
        .collect();
    entries.reverse();
    let want = [
        ("inbox.create", "audience=all"),
        ("inbox.update", "fields=title|link"),
        ("inbox.deactivate", "fields=active"),
        ("inbox.update", "fields=title"),
    ];
    assert_eq!(entries, want.map(|(a, s)| (a.to_owned(), s.to_owned())));
}

#[tokio::test]
async fn audience_matching() {
    let t = db().await;
    broadcast(&t, plain("all", "For all")).await;
    broadcast(&t, plain("customers", "For customers")).await;
    broadcast(&t, plain("resellers", "For resellers")).await;
    let customer = app(&t, uid(1));
    let reseller = app_with(&t, uid(2), &["reseller.access"], Some(long_ago()));
    // Staff without the reseller permission are matched as customers; 'all' always reaches them.
    let staff_only = app_with(&t, uid(3), &["admin.access", MANAGE], Some(long_ago()));

    let mut c = titles(&customer).await;
    c.sort();
    assert_eq!(c, ["For all", "For customers"]);
    let mut r = titles(&reseller).await;
    r.sort();
    assert_eq!(r, ["For all", "For resellers"]);
    assert!(titles(&staff_only).await.contains(&"For all".to_owned()));

    let (_, n) = call(&customer, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(n["count"], 2);
    let (_, n) = call(&reseller, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(n["count"], 2);
    // A broadcast of the other audience is a 404 to read, and read-all ignores it.
    let (_, list) = send(&staff(&t), "GET", BASE, None).await;
    let for_resellers = list["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["audience"] == "resellers")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (st, _) = call(
        &customer,
        "POST",
        &format!("/api/v1/notifications/{for_resellers}/read"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (_, all) = call(&customer, "POST", "/api/v1/notifications/read-all", None).await;
    assert_eq!(all["updated"], 2);
    let (_, r_all) = call(&reseller, "POST", "/api/v1/notifications/read-all", None).await;
    assert_eq!(r_all["updated"], 2);
}

#[tokio::test]
async fn time_window_active_flag_and_join_date() {
    let t = db().await;
    let s = staff(&t);
    let now = Utc::now();
    let mk = |title: &str, starts: DateTime<Utc>, ends: Option<DateTime<Utc>>| {
        let mut b = plain("all", title);
        b["starts_at"] = json!(starts);
        b["ends_at"] = json!(ends);
        b
    };
    broadcast(&t, mk("Live", now - Duration::hours(1), None)).await;
    broadcast(
        &t,
        mk(
            "Open window",
            now - Duration::hours(2),
            Some(now + Duration::hours(2)),
        ),
    )
    .await;
    broadcast(
        &t,
        mk(
            "Ended",
            now - Duration::hours(3),
            Some(now - Duration::hours(1)),
        ),
    )
    .await;
    broadcast(&t, mk("Future", now + Duration::hours(1), None)).await;
    broadcast(&t, mk("Before join", now - Duration::days(2), None)).await;
    // Time-boxed and still running: newcomers see it too.
    broadcast(
        &t,
        mk(
            "Boxed before join",
            now - Duration::days(2),
            Some(now + Duration::hours(1)),
        ),
    )
    .await;
    let off = broadcast(&t, mk("Switched off", now - Duration::hours(1), None)).await;
    send(
        &s,
        "PATCH",
        &format!("{BASE}/{off}"),
        Some(json!({"active": false})),
    )
    .await;

    // Joined 1.5 days ago: open-ended "Before join" (2 days ago) is hidden, the time-boxed one
    // still running is shown, everything else follows the window.
    let u = app_with(&t, uid(1), &[], Some(now - Duration::hours(36)));
    let mut got = titles(&u).await;
    got.sort();
    assert_eq!(got, ["Boxed before join", "Live", "Open window"]);
    // Joined long ago: also sees the old one.
    let old = app(&t, uid(2));
    let mut got = titles(&old).await;
    got.sort();
    assert_eq!(
        got,
        ["Before join", "Boxed before join", "Live", "Open window"]
    );
    // A user the directory does not know sees no broadcasts (join date cannot be established).
    let unknown = app_with(&t, uid(3), &[], None);
    assert!(titles(&unknown).await.is_empty());

    // The window moves with time: ending a live one makes it vanish at once.
    let (_, list) = send(&s, "GET", &format!("{BASE}?active=true"), None).await;
    let live = list["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["title"] == "Live")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    kit_db::sqlx::query("UPDATE inbox.broadcasts SET ends_at = now() - interval '1 second', starts_at = now() - interval '1 hour' WHERE id = $1::uuid")
        .bind(&live)
        .execute(t.db().pool())
        .await
        .unwrap();
    assert_eq!(titles(&old).await.len(), 3);
}

#[tokio::test]
async fn broadcasts_merge_with_personal_and_track_reads() {
    let t = db().await;
    let user = uid(1);
    let now = Utc::now();
    // Personal: 3 minutes and 1 hour ago.
    for (i, mins) in [(1u128, 180i32), (2, 3)] {
        invoice_paid(&t, user, i, "10000").await;
        kit_db::sqlx::query("UPDATE inbox.notifications SET created_at = now() - make_interval(mins => $2) WHERE dedupe_key = $1")
            .bind(format!("orders.invoice_paid:{}", uid(i)))
            .bind(mins)
            .execute(t.db().pool())
            .await
            .unwrap();
    }
    let mut b = plain("all", "Broadcast in the middle");
    b["starts_at"] = json!(now - Duration::minutes(60));
    b["link"] = json!("/panel/wallet");
    let bid = broadcast(&t, b).await;

    let a = app(&t, user);
    let (_, v) = call(&a, "GET", "/api/v1/notifications", Some("en")).await;
    assert_eq!(v["count"], 3);
    let r = v["results"].as_array().unwrap();
    assert_eq!(r[0]["source"], "personal");
    assert_eq!(r[1]["source"], "broadcast");
    assert_eq!(r[1]["kind"], "broadcast");
    assert_eq!(r[1]["id"], bid);
    assert_eq!(r[1]["title"], "Broadcast in the middle");
    assert_eq!(r[1]["body"], "Body text");
    assert_eq!(r[1]["link"], "/panel/wallet");
    assert!(r[1]["read_at"].is_null());
    assert_eq!(r[2]["source"], "personal");
    // The broadcast text is not localized.
    let (_, fa) = call(&a, "GET", "/api/v1/notifications", Some("fa")).await;
    assert_eq!(fa["results"][1]["title"], "Broadcast in the middle");

    // Paging crosses sources.
    let (_, p2) = call(&a, "GET", "/api/v1/notifications?page_size=2&page=2", None).await;
    assert_eq!(p2["results"].as_array().unwrap().len(), 1);
    assert_eq!(p2["count"], 3);

    // Unread count and latest_at include the broadcast.
    let (_, c) = call(&a, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(c["count"], 3);

    // Mark the broadcast read: idempotent, first read time kept, drops out of unread.
    let uri = format!("/api/v1/notifications/{bid}/read");
    let (st, first) = call(&a, "POST", &uri, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(first["source"], "broadcast");
    assert!(first["read_at"].is_string());
    let (_, second) = call(&a, "POST", &uri, None).await;
    assert_eq!(first["read_at"], second["read_at"]);
    let (_, un) = call(&a, "GET", "/api/v1/notifications?unread=true", None).await;
    assert_eq!(un["count"], 2);
    let (_, rd) = call(&a, "GET", "/api/v1/notifications?unread=false", None).await;
    assert_eq!(rd["count"], 1);
    assert_eq!(rd["results"][0]["id"], bid);
    let (_, c) = call(&a, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(c["count"], 2);

    // Reads are per user, and the staff list counts them.
    let other = app(&t, uid(2));
    let (_, c) = call(&other, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(c["count"], 1);
    call(&other, "POST", &uri, None).await;
    let (_, list) = send(&staff(&t), "GET", BASE, None).await;
    assert_eq!(list["results"][0]["read_count"], 2);

    // read-all marks personal and broadcasts, once.
    let third = app(&t, uid(3));
    let (_, all) = call(&third, "POST", "/api/v1/notifications/read-all", None).await;
    assert_eq!(all["updated"], 1);
    let (_, all) = call(&a, "POST", "/api/v1/notifications/read-all", None).await;
    assert_eq!(all["updated"], 2);
    let (_, all) = call(&a, "POST", "/api/v1/notifications/read-all", None).await;
    assert_eq!(all["updated"], 0);
    let (_, c) = call(&a, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(c["count"], 0);

    // latest_at of a user with only a broadcast is its start time.
    let (_, c) = call(&third, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(c["count"], 0);
    assert!(c["latest_at"].is_string());
}

#[tokio::test]
async fn invisible_broadcast_read_is_404_and_leaves_no_row() {
    let t = db().await;
    let s = staff(&t);
    let now = Utc::now();
    let mut off = plain("all", "Off");
    off["active"] = json!(false);
    let off = broadcast(&t, off).await;
    let mut future = plain("all", "Future");
    future["starts_at"] = json!(now + Duration::hours(1));
    let future = broadcast(&t, future).await;
    let mut ended = plain("all", "Ended");
    ended["starts_at"] = json!(now - Duration::hours(2));
    ended["ends_at"] = json!(now - Duration::hours(1));
    let ended = broadcast(&t, ended).await;
    let resellers = broadcast(&t, plain("resellers", "Resellers")).await;
    let _ = s;
    let u = app(&t, uid(1));
    for id in [off, future, ended, resellers] {
        let (st, _) = call(
            &u,
            "POST",
            &format!("/api/v1/notifications/{id}/read"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }
    let n: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM inbox.broadcast_reads")
        .fetch_one(t.db().pool())
        .await
        .unwrap();
    assert_eq!(n, 0);
    // A user that cannot be placed in time (unknown to the directory) cannot read either.
    let live = broadcast(&t, plain("all", "Live")).await;
    let unknown = app_with(&t, uid(5), &[], None);
    let (st, _) = call(
        &unknown,
        "POST",
        &format!("/api/v1/notifications/{live}/read"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

// ------------------------------------------------------------------ realtime stream (SSE)

const STREAM: &str = "/api/v1/notifications/stream";
const WAIT: std::time::Duration = std::time::Duration::from_secs(10);
const QUIET: std::time::Duration = std::time::Duration::from_millis(1500);

/// An open SSE response, read event by event.
struct Sse {
    body: Body,
    buf: String,
}

impl Sse {
    async fn open(app: &Router) -> Sse {
        let resp = open_stream(app).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/event-stream"
        );
        assert_eq!(resp.headers().get("x-accel-buffering").unwrap(), "no");
        Sse {
            body: resp.into_body(),
            buf: String::new(),
        }
    }

    /// The next event as `(event name, data JSON)`; comments (keep-alive) are skipped. `None` on
    /// timeout or end of stream.
    async fn next(&mut self, within: std::time::Duration) -> Option<(String, Value)> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            while let Some(end) = self.buf.find("\n\n") {
                let block: String = self.buf.drain(..end + 2).collect();
                let mut name = None;
                let mut data = String::new();
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        name = Some(v.trim().to_owned());
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data.push_str(v.trim());
                    }
                }
                if let Some(name) = name {
                    return Some((name, serde_json::from_str(&data).expect("event json")));
                }
            }
            let frame = tokio::time::timeout_at(deadline, self.body.frame())
                .await
                .ok()??
                .ok()?;
            if let Ok(data) = frame.into_data() {
                self.buf.push_str(&String::from_utf8_lossy(&data));
            }
        }
    }

    /// The next `notifications.unread` event, checked against the decisions shape.
    async fn unread(&mut self, within: std::time::Duration) -> Option<Value> {
        let (name, ev) = self.next(within).await?;
        assert_eq!(name, "notifications.unread");
        assert_eq!(ev["type"], "notifications.unread");
        let id = Uuid::parse_str(ev["id"].as_str().expect("id")).expect("uuid id");
        assert_eq!(id.get_version_num(), 7);
        assert!(ev["at"].is_string());
        Some(ev["data"].clone())
    }
}

async fn open_stream(app: &Router) -> Response {
    let req = axum::http::Request::builder()
        .uri(STREAM)
        .body(Body::empty())
        .expect("req");
    tokio::time::timeout(WAIT, app.clone().oneshot(req))
        .await
        .expect("stream response in time")
        .expect("resp")
}

/// A module state with its LISTEN task running.
async fn live(t: &TestDb) -> Inbox {
    let inbox = Inbox::new(t.db().clone(), Arc::new(Users(Some(long_ago()))));
    inbox.start_listener(std::future::pending()).await;
    inbox
}

#[tokio::test]
async fn stream_sends_current_count_then_follows_personal_changes() {
    let t = db().await;
    let inbox = live(&t).await;
    let (me, other) = (uid(1), uid(2));
    assert!(invoice_paid(&t, me, 1, "100").await); // before connecting
    let mut sse = Sse::open(&router_for(&inbox, me, &[])).await;

    let first = sse.unread(WAIT).await.expect("initial event");
    assert_eq!(first["count"], 1);
    assert!(first["latest_at"].is_string());

    // A new personal notification: the count follows.
    assert!(invoice_paid(&t, me, 2, "100").await);
    assert_eq!(sse.unread(WAIT).await.expect("update")["count"], 2);

    // Someone else's notification: nothing for me.
    assert!(invoice_paid(&t, other, 3, "100").await);
    assert!(sse.next(QUIET).await.is_none(), "foreign change leaked");

    // Reading one, then all.
    let me_app = router_for(&inbox, me, &[]);
    let (_, list) = call(&me_app, "GET", "/api/v1/notifications", None).await;
    let id = list["results"][0]["id"].as_str().unwrap().to_owned();
    let (st, _) = call(
        &me_app,
        "POST",
        &format!("/api/v1/notifications/{id}/read"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sse.unread(WAIT).await.expect("read one")["count"], 1);
    let (st, _) = call(&me_app, "POST", "/api/v1/notifications/read-all", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sse.unread(WAIT).await.expect("read all")["count"], 0);
    // Reading again changes nothing, so no event.
    call(&me_app, "POST", "/api/v1/notifications/read-all", None).await;
    assert!(sse.next(QUIET).await.is_none(), "unchanged count re-sent");
}

#[tokio::test]
async fn stream_follows_broadcasts_for_everyone() {
    let t = db().await;
    let inbox = live(&t).await;
    let mut a = Sse::open(&router_for(&inbox, uid(1), &[])).await;
    let mut b = Sse::open(&router_for(&inbox, uid(2), &[])).await;
    assert_eq!(a.unread(WAIT).await.unwrap()["count"], 0);
    assert_eq!(b.unread(WAIT).await.unwrap()["count"], 0);

    let staff = router_for(&inbox, uid(900), &[MANAGE]);
    let (st, v) = send(&staff, "POST", BASE, Some(plain("all", "Maintenance"))).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let bid = v["id"].as_str().unwrap().to_owned();
    assert_eq!(a.unread(WAIT).await.expect("a sees it")["count"], 1);
    assert_eq!(b.unread(WAIT).await.expect("b sees it")["count"], 1);

    // Deactivating changes everyone's count again.
    let (st, _) = send(
        &staff,
        "PATCH",
        &format!("{BASE}/{bid}"),
        Some(json!({"active": false})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(a.unread(WAIT).await.expect("a after")["count"], 0);
    assert_eq!(b.unread(WAIT).await.expect("b after")["count"], 0);
}

/// The signal is used up by the recount that failed, so the stream itself must try again.
#[tokio::test]
async fn stream_counts_again_after_a_failed_recount() {
    let t = db().await;
    let inbox = Inbox::new(t.db().clone(), Arc::new(Users(Some(long_ago()))));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    inbox
        .start_listener(async move {
            let _ = stopped.await;
        })
        .await;
    let mut sse = Sse::open(&router_for(&inbox, uid(1), &[])).await;
    assert_eq!(sse.unread(WAIT).await.unwrap()["count"], 0);

    // Counting fails while the table has another name.
    exec(&t, "ALTER TABLE inbox.notifications RENAME TO away")
        .await
        .unwrap();
    exec(
        &t,
        "WITH n AS (INSERT INTO inbox.away (id, user_id, kind, dedupe_key)
             VALUES (gen_random_uuid(), '00000000-0000-0000-0000-000000000001', 'invoice_paid', 'k')
             RETURNING user_id)
         SELECT pg_notify('inbox_changed', 'u:' || user_id) FROM n",
    )
    .await
    .unwrap();
    assert!(sse.next(QUIET).await.is_none(), "nothing to say yet");
    exec(&t, "ALTER TABLE inbox.away RENAME TO notifications")
        .await
        .unwrap();
    // No further signal.
    assert_eq!(sse.unread(WAIT).await.expect("counted again")["count"], 1);

    // Shutdown does not wait for the retries.
    exec(&t, "ALTER TABLE inbox.notifications RENAME TO away")
        .await
        .unwrap();
    exec(&t, "SELECT pg_notify('inbox_changed', 'b')")
        .await
        .unwrap();
    assert!(sse.next(QUIET * 2).await.is_none());
    stop.send(()).unwrap();
    let rest = tokio::time::timeout(QUIET, sse.body.collect()).await;
    assert!(rest.is_ok(), "the stream must end at once");
}

#[tokio::test]
async fn stream_caps_open_connections_per_user() {
    let t = db().await;
    let inbox = live(&t).await;
    let app = router_for(&inbox, uid(1), &[]);
    let mut open = Vec::new();
    for _ in 0..5 {
        let resp = open_stream(&app).await;
        assert_eq!(resp.status(), StatusCode::OK);
        open.push(resp);
    }
    let sixth = open_stream(&app).await;
    assert_eq!(sixth.status(), StatusCode::TOO_MANY_REQUESTS);
    let bytes = sixth.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["error"]["code"], "rate_limited");

    // Another user is unaffected; closing one connection frees a slot.
    assert_eq!(
        open_stream(&router_for(&inbox, uid(2), &[])).await.status(),
        StatusCode::OK
    );
    open.pop();
    assert_eq!(open_stream(&app).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn stream_needs_sign_in_and_ends_on_shutdown() {
    let t = db().await;
    let inbox = Inbox::new(t.db().clone(), Arc::new(Users(Some(long_ago()))));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let handle = inbox
        .start_listener(async move {
            let _ = stopped.await;
        })
        .await;
    // No user in the principal: 401, no slot taken.
    let anon = Api::<Inbox>::new()
        .module(support::routes())
        .router()
        .layer(middleware::from_fn(
            |mut req: Request, next: Next| async move {
                req.extensions_mut().insert(Principal::default());
                Ok::<Response, std::convert::Infallible>(next.run(req).await)
            },
        ))
        .with_state(inbox.clone());
    assert_eq!(open_stream(&anon).await.status(), StatusCode::UNAUTHORIZED);

    let mut sse = Sse::open(&router_for(&inbox, uid(1), &[])).await;
    assert_eq!(sse.unread(WAIT).await.unwrap()["count"], 0);
    stop.send(()).unwrap();
    tokio::time::timeout(WAIT, handle)
        .await
        .expect("listener stops")
        .unwrap();
    // The stream ends instead of holding the server's graceful shutdown open.
    assert!(sse.next(WAIT).await.is_none());
}

#[tokio::test]
async fn a_stream_that_waits_for_the_database_ends_on_shutdown_too() {
    let t = db().await;
    let inbox = Inbox::new(t.db().clone(), Arc::new(Users(Some(long_ago()))));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let handle = inbox
        .start_listener(async move {
            let _ = stopped.await;
        })
        .await;
    let mut sse = Sse::open(&router_for(&inbox, uid(1), &[])).await;
    let mut hold = t.db().pool().begin().await.unwrap();
    kit_db::sqlx::raw_sql("LOCK TABLE inbox.notifications")
        .execute(&mut *hold)
        .await
        .unwrap();
    let stream = tokio::spawn(async move { sse.body.frame().await.is_none() });
    t.wait_for_locks(1).await;
    stop.send(()).unwrap();
    let ended = tokio::time::timeout(WAIT, stream).await;
    assert!(ended.expect("the stream ends").unwrap());
    hold.rollback().await.unwrap();
    tokio::time::timeout(WAIT, handle)
        .await
        .expect("listener stops")
        .unwrap();
}

#[tokio::test]
async fn stream_route_is_documented_as_event_stream_and_hidden_from_mcp() {
    let api = Api::<Inbox>::new().module(support::routes());
    let entry = api
        .catalog()
        .into_iter()
        .find(|e| e.operation_id == "streamNotifications")
        .expect("in catalog");
    assert!(!entry.mcp);
    let doc = api.openapi(&kit_api::ApiInfo {
        title: "t",
        version: "1",
        description: "d",
    });
    let ok = &doc["paths"][STREAM]["get"]["responses"]["200"]["content"];
    assert!(ok["text/event-stream"]["schema"].is_object(), "{ok}");
    assert!(ok.get("application/json").is_none());
    assert!(doc["components"]["schemas"]["InboxStreamEvent"].is_object());
}

#[tokio::test]
async fn fx_request_events_become_inbox_items_with_localized_text() {
    let t = db().await;
    let user = uid(1);
    let request = uid(50);
    let payload = json!({"request_id": request, "user_id": user});
    let paid_job = kit_db::new_id();
    let done_job = kit_db::new_id();
    let failed_job = kit_db::new_id();
    let run = |kind: &'static str, job: Uuid| {
        let pool = t.db().pool().clone();
        let p = payload.clone();
        async move { handle_event(&pool, kind, job, &p).await.unwrap() }
    };
    assert!(run(support::FX_PAID_EVENT, paid_job).await);
    // A replay (same job, or the same request for `paid`) never doubles an item.
    assert!(!run(support::FX_PAID_EVENT, paid_job).await);
    assert!(!run(support::FX_PAID_EVENT, kit_db::new_id()).await);
    assert!(run(support::FX_DONE_EVENT, done_job).await);
    assert!(!run(support::FX_DONE_EVENT, done_job).await);
    // A request that failed twice (retried by staff) notifies twice: two jobs.
    assert!(run(support::FX_FAILED_EVENT, failed_job).await);
    assert!(run(support::FX_FAILED_EVENT, kit_db::new_id()).await);
    assert_eq!(sqlx_count(&t).await, 4);

    let a = app(&t, user);
    let (st, list) = call(&a, "GET", "/api/v1/notifications", Some("en")).await;
    assert_eq!(st, StatusCode::OK);
    let items = list["results"].as_array().unwrap();
    let kinds: BTreeSet<&str> = items.iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, BTreeSet::from(["fx_paid", "fx_done", "fx_failed"]));
    for i in items {
        assert_eq!(i["link"], json!(format!("/panel/fx/requests/{request}")));
        assert_eq!(i["params"]["request_id"], json!(request));
        assert!(!i["title"].as_str().unwrap().starts_with("inbox_"));
        assert!(!i["body"].as_str().unwrap().starts_with("inbox_"));
    }
    let done = items.iter().find(|i| i["kind"] == "fx_done").unwrap();
    assert_eq!(done["body"], "Your foreign-currency request was completed.");
    let (_, fa) = call(&a, "GET", "/api/v1/notifications", Some("fa")).await;
    let done_fa = fa["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "fx_done")
        .unwrap();
    assert_eq!(done_fa["body"], "درخواست ارزی شما با موفقیت انجام شد.");

    // Malformed payloads are a no-op.
    let bad = json!({"request_id": "../x", "user_id": user});
    assert!(
        !handle_event(
            t.db().pool(),
            support::FX_PAID_EVENT,
            kit_db::new_id(),
            &bad
        )
        .await
        .unwrap()
    );
}

#[tokio::test]
async fn referral_and_welcome_events_tell_the_right_people_once() {
    let t = db().await;
    let (inviter, referee) = (uid(1), uid(2));
    let payload = json!({"referee_id": referee, "inviter_id": inviter, "invoice_id": uid(9)});
    let run = |job: Uuid| {
        let pool = t.db().pool().clone();
        let p = payload.clone();
        async move {
            handle_event(&pool, support::REFERRAL_REWARDED_EVENT, job, &p)
                .await
                .unwrap()
        }
    };
    assert!(run(kit_db::new_id()).await);
    // A replay (even from a new job id) changes nothing: the key is per referee and side.
    assert!(!run(kit_db::new_id()).await);
    assert_eq!(sqlx_count(&t).await, 2);

    let (_, mine) = call(
        &app(&t, inviter),
        "GET",
        "/api/v1/notifications",
        Some("en"),
    )
    .await;
    let items = mine["results"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["kind"], "referral_inviter_rewarded");
    assert_eq!(items[0]["link"], "/panel/referral");
    assert!(!items[0]["title"].as_str().unwrap().starts_with("inbox_"));
    let (_, theirs) = call(
        &app(&t, referee),
        "GET",
        "/api/v1/notifications",
        Some("fa"),
    )
    .await;
    let items = theirs["results"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["kind"], "referral_referee_rewarded");
    assert_eq!(items[0]["link"], "/panel/wallet");

    // The welcome voucher: one item per user however often the event arrives.
    let welcome = json!({"user_id": referee, "voucher_id": uid(70)});
    for _ in 0..2 {
        handle_event(
            t.db().pool(),
            support::WELCOME_GRANTED_EVENT,
            kit_db::new_id(),
            &welcome,
        )
        .await
        .unwrap();
    }
    assert_eq!(sqlx_count(&t).await, 3);

    // Malformed payloads are a no-op.
    let bad = json!({"referee_id": "../x", "inviter_id": inviter});
    assert!(
        !handle_event(
            t.db().pool(),
            support::REFERRAL_REWARDED_EVENT,
            kit_db::new_id(),
            &bad
        )
        .await
        .unwrap()
    );
}

// ------------------------------------------------------------------ staff messages

const SEND_PERM: &str = "notifications.send";
const SEND: &str = "/api/v1/admin/notifications/send";

/// A directory that knows only the listed users, each with its status.
struct Dir(Vec<(Uuid, &'static str)>);

#[async_trait::async_trait]
impl UserDirectoryPort for Dir {
    async fn summaries(
        &self,
        _: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        Ok(self
            .0
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .map(|(id, status)| UserSummary {
                id: *id,
                created_at: long_ago(),
                status: (*status).to_owned(),
                verified_phone: None,
                display_name: None,
                verified_email: None,
            })
            .collect())
    }

    async fn staff_with_permission(
        &self,
        _: &mut PgConnection,
        _: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(vec![])
    }
}

fn dir_inbox(t: &TestDb, users: Vec<(Uuid, &'static str)>) -> Inbox {
    Inbox::new(t.db().clone(), Arc::new(Dir(users)))
}

async fn post_send(app: &Router, key: Option<&str>, body: Value) -> (StatusCode, Value) {
    let mut b = axum::http::Request::builder()
        .method("POST")
        .uri(SEND)
        .header(header::ACCEPT_LANGUAGE, "en")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(k) = key {
        b = b.header("idempotency-key", k);
    }
    let resp = app
        .clone()
        .oneshot(b.body(Body::from(body.to_string())).expect("req"))
        .await
        .expect("resp");
    let st = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// What a field code reads as in English: the code itself when no module registered a text.
fn en(code: &str) -> String {
    kit_http::i18n::register(mod_inbox::MESSAGES);
    kit_http::i18n::lookup(code, kit_http::i18n::Locale::En)
        .unwrap_or(code)
        .to_owned()
}

fn msg(ids: &[Uuid]) -> Value {
    json!({"user_ids": ids, "title": "Hello", "body": "A note from support", "reason": "Follow-up on ticket"})
}

async fn send_rows(t: &TestDb) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM inbox.targeted_sends")
        .fetch_one(t.db().pool())
        .await
        .unwrap()
}

async fn staff_message_rows(t: &TestDb) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM inbox.notifications WHERE kind = 'staff_message'")
        .fetch_one(t.db().pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn send_needs_its_own_permission_and_is_a_dangerous_no_mcp_route() {
    let t = db().await;
    let inbox = dir_inbox(&t, vec![(uid(1), "active")]);
    // Nobody, and a broadcast manager, are refused; nothing is written.
    for perms in [&[][..], &[MANAGE][..]] {
        let app = router_for(&inbox, uid(900), perms);
        let (st, _) = post_send(&app, Some("k1"), msg(&[uid(1)])).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{perms:?}");
    }
    assert_eq!(send_rows(&t).await, 0);
    assert_eq!(staff_message_rows(&t).await, 0);
    let app = router_for(&inbox, uid(900), &[SEND_PERM]);
    let (st, v) = post_send(&app, Some("k1"), msg(&[uid(1)])).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // Declared (so role editors can grant it), and the route is flagged.
    assert!(mod_inbox::PERMISSIONS.contains(&SEND_PERM));
    let api = Api::<Inbox>::new().module(support::routes());
    api.validate().expect("valid route table");
    let e = api
        .catalog()
        .into_iter()
        .find(|e| e.operation_id == "adminSendNotification")
        .expect("in catalog");
    assert!(e.dangerous && e.idempotent && !e.mcp);
    kit_http::i18n::register(mod_inbox::MESSAGES);
    let known = kit_http::i18n::registered_codes();
    for c in [
        "too_many_recipients",
        "html_not_allowed",
        "idempotency_mismatch",
    ] {
        assert!(known.contains(&c), "no message for {c}");
    }
}

#[tokio::test]
async fn send_requires_a_key_and_a_retry_never_sends_twice() {
    let t = db().await;
    let inbox = dir_inbox(&t, vec![(uid(1), "active"), (uid(2), "active")]);
    let app = router_for(&inbox, uid(900), &[SEND_PERM]);
    let ids = [uid(1), uid(2)];

    let (st, v) = post_send(&app, None, msg(&ids)).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(
        v["error"]["fields"]["Idempotency-Key"][0],
        en("field_required")
    );
    for bad in ["", " ", &"k".repeat(129)] {
        let (st, v) = post_send(&app, Some(bad), msg(&ids)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    }
    assert_eq!(send_rows(&t).await, 0);

    let (st, first) = post_send(&app, Some("retry-1"), msg(&ids)).await;
    assert_eq!(st, StatusCode::OK, "{first}");
    assert_eq!(first["delivered"], 2);
    let (st, again) = post_send(&app, Some("retry-1"), msg(&ids)).await;
    assert_eq!(st, StatusCode::OK, "{again}");
    assert_eq!(again, first, "a replay answers the first result");
    // The order of the ids and duplicates do not change the request.
    let (st, again) = post_send(&app, Some("retry-1"), msg(&[uid(2), uid(1), uid(2)])).await;
    assert_eq!(st, StatusCode::OK, "{again}");
    assert_eq!(again["id"], first["id"]);
    assert_eq!(send_rows(&t).await, 1);
    assert_eq!(staff_message_rows(&t).await, 2);

    // The same key with other content is refused and writes nothing.
    let mut other = msg(&ids);
    other["body"] = json!("Something else");
    let (st, v) = post_send(&app, Some("retry-1"), other).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["error"]["code"], "idempotency_mismatch");
    let (st, v) = post_send(&app, Some("retry-1"), msg(&[uid(1)])).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(staff_message_rows(&t).await, 2);

    // Keys belong to the staff member: another person's identical key is a new send.
    let other_staff = router_for(&inbox, uid(901), &[SEND_PERM]);
    let (st, v) = post_send(&other_staff, Some("retry-1"), msg(&ids)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_ne!(v["id"], first["id"]);
    assert_eq!(send_rows(&t).await, 2);
    assert_eq!(staff_message_rows(&t).await, 4);

    // Concurrent twins with one key send once.
    let twins = futures_util::future::join_all((0..4).map(|_| {
        let app = app.clone();
        async move { post_send(&app, Some("twin"), msg(&[uid(1)])).await }
    }))
    .await;
    assert!(
        twins
            .iter()
            .all(|(st, v)| *st == StatusCode::OK && v["id"] == twins[0].1["id"])
    );
    assert_eq!(send_rows(&t).await, 3);
    assert_eq!(staff_message_rows(&t).await, 5);
}

#[tokio::test]
async fn send_skips_unknown_and_deleted_users_and_counts_them() {
    let t = db().await;
    let inbox = dir_inbox(
        &t,
        vec![(uid(1), "active"), (uid(2), "blocked"), (uid(3), "deleted")],
    );
    let app = router_for(&inbox, uid(900), &[SEND_PERM]);
    let (st, v) = post_send(
        &app,
        Some("k"),
        msg(&[uid(1), uid(2), uid(3), uid(4), uid(5)]),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["requested"], 5);
    assert_eq!(v["delivered"], 2);
    assert_eq!(v["skipped_unknown"], 2);
    assert_eq!(v["skipped_deleted"], 1);
    for (user, want) in [(1, 1), (2, 1), (3, 0), (4, 0), (5, 0)] {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM inbox.notifications WHERE user_id = $1 AND kind = 'staff_message'",
        )
        .bind(uid(user))
        .fetch_one(t.db().pool())
        .await
        .unwrap();
        assert_eq!(n, want, "user {user}");
    }
    // Nobody valid: still answered and audited, with zero delivered.
    let (st, v) = post_send(&app, Some("none"), msg(&[uid(3), uid(4)])).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        (v["delivered"].as_i64(), v["skipped_deleted"].as_i64()),
        (Some(0), Some(1))
    );
    assert_eq!(send_rows(&t).await, 2);
}

#[tokio::test]
async fn send_validates_the_cap_and_the_text() {
    let t = db().await;
    let inbox = dir_inbox(&t, vec![(uid(1), "active")]);
    let app = router_for(&inbox, uid(900), &[SEND_PERM]);
    let field = |v: &Value, f: &str| v["error"]["fields"][f][0].as_str().map(str::to_owned);
    let is = |v: &Value, f: &str, code: &str| field(v, f).as_deref() == Some(en(code).as_str());

    // 500 is allowed, 501 is not (nothing is written), and an empty list is refused.
    let many = |n: u128| (1..=n).map(|i| uid(1000 + i)).collect::<Vec<_>>();
    let (st, v) = post_send(&app, Some("c500"), msg(&many(500))).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        (v["requested"].as_i64(), v["skipped_unknown"].as_i64()),
        (Some(500), Some(500))
    );
    let (st, v) = post_send(&app, Some("c501"), msg(&many(501))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(is(&v, "user_ids", "too_many_recipients"), "{v}");
    let (st, v) = post_send(&app, Some("c0"), msg(&[])).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(is(&v, "user_ids", "field_required"), "{v}");
    // Duplicates beyond the cap do not sneak through.
    let dup = vec![uid(1); 501];
    let (st, _) = post_send(&app, Some("cdup"), msg(&dup)).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(send_rows(&t).await, 1);

    let mut b = msg(&[uid(1)]);
    b["title"] = json!(" ");
    b["body"] = json!("x".repeat(2001));
    b["reason"] = json!("no");
    let (st, v) = post_send(&app, Some("v1"), b).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(is(&v, "title", "field_required"), "{v}");
    assert!(is(&v, "body", "field_too_long"), "{v}");
    assert!(is(&v, "reason", "reason_required"), "{v}");
    let mut b = msg(&[uid(1)]);
    b["title"] = json!("t".repeat(151));
    let (_, v) = post_send(&app, Some("v2"), b).await;
    assert!(is(&v, "title", "field_too_long"), "{v}");
    // Markup is refused; a bare less-than sign is just text.
    let mut b = msg(&[uid(1)]);
    b["title"] = json!("<b>Hi</b>");
    b["body"] = json!("click <a href=\"x\">here</a>");
    let (st, v) = post_send(&app, Some("v3"), b).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(is(&v, "title", "html_not_allowed"), "{v}");
    assert!(is(&v, "body", "html_not_allowed"), "{v}");
    let mut b = msg(&[uid(1)]);
    b["body"] = json!("5 < 6 and 7 > 3");
    let (st, v) = post_send(&app, Some("v4"), b).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // Unknown fields and a malformed id are refused.
    let (st, _) = post_send(
        &app,
        Some("v5"),
        json!({"user_ids": ["nope"], "title": "a", "body": "b", "reason": "abc"}),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let mut b = msg(&[uid(1)]);
    b["audience"] = json!("all");
    let (st, _) = post_send(&app, Some("v6"), b).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    // A refusal leaves no key behind: the same key works once the request is fixed.
    let (st, _) = post_send(&app, Some("v1"), msg(&[uid(1)])).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn only_the_recipients_see_the_message_as_plain_text_and_the_audit_row_has_no_contact_data() {
    let t = db().await;
    let inbox = dir_inbox(
        &t,
        vec![(uid(1), "active"), (uid(2), "active"), (uid(3), "active")],
    );
    let staff = router_for(&inbox, uid(900), &[SEND_PERM]);
    let mut b = msg(&[uid(1), uid(2)]);
    b["title"] = json!("Maintenance & news");
    b["body"] = json!("Line one\nLine two");
    b["reason"] = json!("Planned outage heads-up");
    let (st, sent) = post_send(&staff, Some("vis"), b).await;
    assert_eq!(st, StatusCode::OK, "{sent}");

    for (user, expect) in [(1, true), (2, true), (3, false), (900, false)] {
        let app = router_for(&inbox, uid(user), &[]);
        let (st, v) = call(&app, "GET", "/api/v1/notifications", Some("fa")).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let items = v["results"].as_array().unwrap();
        if !expect {
            assert!(items.is_empty(), "user {user} must see nothing: {v}");
            let (_, c) = call(&app, "GET", "/api/v1/notifications/unread-count", None).await;
            assert_eq!(c["count"], 0);
            continue;
        }
        assert_eq!(items.len(), 1, "{v}");
        let n = &items[0];
        // Stored text, not localized, and never altered into markup.
        assert_eq!(n["kind"], "staff_message");
        assert_eq!(n["source"], "personal");
        assert_eq!(n["title"], "Maintenance & news");
        assert_eq!(n["body"], "Line one\nLine two");
        assert!(n["read_at"].is_null());
        let (_, c) = call(&app, "GET", "/api/v1/notifications/unread-count", None).await;
        assert_eq!(c["count"], 1);
        // Reading works like any personal item and stays the caller's own.
        let id = n["id"].as_str().unwrap();
        let (st, r) = call(
            &app,
            "POST",
            &format!("/api/v1/notifications/{id}/read"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert!(!r["read_at"].is_null());
        let stranger = router_for(&inbox, uid(3), &[]);
        let (st, _) = call(
            &stranger,
            "POST",
            &format!("/api/v1/notifications/{id}/read"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    // The audit row: who, how many, why. Its columns hold no recipient id and no contact detail.
    let (actor, delivered, reason): (Uuid, i32, String) = sqlx::query_as(
        "SELECT actor_id, delivered, reason FROM inbox.targeted_sends WHERE id = $1",
    )
    .bind(Uuid::parse_str(sent["id"].as_str().unwrap()).unwrap())
    .fetch_one(t.db().pool())
    .await
    .unwrap();
    assert_eq!((actor, delivered), (uid(900), 2));
    assert_eq!(reason, "Planned outage heads-up");
    let cols: Vec<String> = sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns
          WHERE table_schema = 'inbox' AND table_name = 'targeted_sends' ORDER BY ordinal_position",
    )
    .fetch_all(t.db().pool())
    .await
    .unwrap();
    assert_eq!(
        cols,
        [
            "id",
            "actor_id",
            "idem_key",
            "fingerprint",
            "requested",
            "delivered",
            "skipped_unknown",
            "skipped_deleted",
            "reason",
            "created_at"
        ]
    );
    // The audit viewer shows the count only: no reason, no ids.
    use ports::audit::AuditSource as _;
    let mut conn = t.db().pool().acquire().await.unwrap();
    let rows = mod_inbox::AuditService
        .entries(&mut conn, &ports::audit::AuditFilter::default(), None, 10)
        .await
        .unwrap();
    let row = rows
        .iter()
        .find(|r| r.action == "inbox.send")
        .expect("send is audited");
    assert_eq!(row.actor_id, Some(uid(900)));
    assert!(row.summary.contains('2'), "{}", row.summary);
    assert!(!row.summary.contains("outage"), "{}", row.summary);
}

// ------------------------------------------------------------------ stored data over time

/// Read counts of all broadcasts as staff see them, by title.
async fn read_counts(t: &TestDb) -> Vec<(String, i64)> {
    let (st, v) = send(&staff(t), "GET", BASE, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let mut out: Vec<_> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            let title = b["title"].as_str().unwrap().to_owned();
            (title, b["read_count"].as_i64().unwrap())
        })
        .collect();
    out.sort();
    out
}

async fn exec(t: &TestDb, sql: &'static str) -> Result<u64, sqlx::Error> {
    sqlx::query(sql)
        .execute(t.db().pool())
        .await
        .map(|r| r.rows_affected())
}

#[tokio::test]
async fn account_deletion_erases_only_that_users_inbox() {
    use ports::account::AccountDataPort;

    let t = db().await;
    let inbox = dir_inbox(&t, vec![(uid(1), "active"), (uid(2), "active")]);
    let app = router_for(&inbox, uid(900), &[SEND_PERM]);
    let (st, v) = post_send(&app, Some("k"), msg(&[uid(1), uid(2)])).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let id = broadcast(&t, plain("all", "News")).await;
    for user in [uid(1), uid(2)] {
        let uri = format!("/api/v1/notifications/{id}/read");
        let (st, _) = call(&router_for(&inbox, user, &[]), "POST", &uri, None).await;
        assert_eq!(st, StatusCode::OK);
    }
    let left = async || -> (Vec<Uuid>, Vec<Uuid>) {
        let users = |sql: &'static str| sqlx::query_scalar(sql).fetch_all(t.db().pool());
        (
            users("SELECT user_id FROM inbox.notifications ORDER BY 1")
                .await
                .unwrap(),
            users("SELECT user_id FROM inbox.broadcast_reads ORDER BY 1")
                .await
                .unwrap(),
        )
    };

    // Part of the caller's transaction: a rollback keeps everything.
    let mut tx = t.db().pool().begin().await.unwrap();
    let port = mod_inbox::AccountDataService;
    port.anonymise(&mut tx, uid(1)).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(left().await, (vec![uid(1), uid(2)], vec![uid(1), uid(2)]));

    let mut tx = t.db().pool().begin().await.unwrap();
    port.anonymise(&mut tx, uid(1)).await.unwrap();
    port.anonymise(&mut tx, uid(1)).await.unwrap(); // idempotent
    tx.commit().await.unwrap();
    assert_eq!(left().await, (vec![uid(2)], vec![uid(2)]));
    // The total is not personal data and stays.
    assert_eq!(read_counts(&t).await, [("News".to_owned(), 2)]);
}

fn plan(user: Uuid, key: &str) -> mod_inbox::NewNotification<support::NotificationKind> {
    mod_inbox::NewNotification {
        user_id: user,
        kind: support::NotificationKind::InvoicePaid,
        params: json!({}),
        link: None,
        dedupe_key: key.to_owned(),
    }
}

async fn erase(conn: &mut PgConnection, user: Uuid) {
    use ports::account::AccountDataPort;
    mod_inbox::AccountDataService
        .anonymise(conn, user)
        .await
        .unwrap();
}

#[tokio::test]
async fn nothing_is_stored_for_an_erased_account() {
    let t = db().await;
    let pool = t.db().pool();
    let mut conn = pool.acquire().await.unwrap();
    erase(&mut conn, uid(1)).await;
    drop(conn);
    // A late event of the erased user, alone and among others.
    let insert = async |plans| mod_inbox::insert_plans::<support::Catalog>(pool, plans).await;
    assert!(!insert(vec![plan(uid(1), "a")]).await.unwrap());
    assert!(
        insert(vec![plan(uid(1), "b"), plan(uid(2), "c")])
            .await
            .unwrap()
    );
    // A staff message, even when the directory still answers `active`.
    let inbox = dir_inbox(&t, vec![(uid(1), "active"), (uid(2), "active")]);
    let app = router_for(&inbox, uid(900), &[SEND_PERM]);
    let (st, v) = post_send(&app, Some("k"), msg(&[uid(1), uid(2), uid(3)])).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        [
            &v["delivered"],
            &v["skipped_deleted"],
            &v["skipped_unknown"]
        ],
        [1, 1, 1]
    );
    let users: BTreeSet<Uuid> = sqlx::query_scalar("SELECT user_id FROM inbox.notifications")
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(users, BTreeSet::from([uid(2)]));
}

/// Inserts that run while the account is being erased, on either side of its commit.
#[tokio::test]
async fn an_insert_during_the_erasure_leaves_nothing_behind() {
    let t = db().await;
    let pool = t.db().pool();
    let inbox = dir_inbox(&t, vec![(uid(1), "active")]);
    let app = router_for(&inbox, uid(900), &[SEND_PERM]);

    // The erasure is not committed yet: the inserts must wait for it, not go by the old state.
    let mut tx = pool.begin().await.unwrap();
    erase(&mut tx, uid(1)).await;
    let late = tokio::spawn({
        let pool = pool.clone();
        async move { mod_inbox::insert_plans::<support::Catalog>(&pool, vec![plan(uid(1), "a")]).await }
    });
    let message = tokio::spawn(async move { post_send(&app, Some("k"), msg(&[uid(1)])).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!late.is_finished() && !message.is_finished());
    tx.commit().await.unwrap();
    assert!(!late.await.unwrap().unwrap());
    let (st, v) = message.await.unwrap();
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["skipped_deleted"], 1);
    assert_eq!(sqlx_count(&t).await, 0);

    // The other way round: an insert in progress holds the erasure up, which then removes its row.
    // Its last step waits for this lock on the key.
    let mut block = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO inbox.notifications (id, user_id, kind, dedupe_key)
         VALUES (gen_random_uuid(), gen_random_uuid(), 'invoice_paid', 'z')",
    )
    .execute(&mut *block)
    .await
    .unwrap();
    let insert = tokio::spawn({
        let pool = pool.clone();
        let plans = vec![plan(uid(2), "y"), plan(uid(2), "z")];
        async move { mod_inbox::insert_plans::<support::Catalog>(&pool, plans).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let erasure = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            erase(&mut tx, uid(2)).await;
            tx.commit().await.unwrap();
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!insert.is_finished() && !erasure.is_finished());
    block.rollback().await.unwrap();
    assert!(insert.await.unwrap().unwrap());
    erasure.await.unwrap();
    assert_eq!(sqlx_count(&t).await, 0);
}

/// Processes of the release before store a read and know nothing of `read_count`.
#[tokio::test]
async fn reads_stored_by_an_older_process_are_counted() {
    let t = db().await;
    let mut ids = Vec::new();
    for title in ["First", "Second"] {
        ids.push(broadcast(&t, plain("all", title)).await);
    }
    for _ in 0..2 {
        exec(
            &t,
            "INSERT INTO inbox.broadcast_reads (broadcast_id, user_id)
             SELECT id, '00000000-0000-0000-0000-000000000001' FROM inbox.broadcasts
             ON CONFLICT DO NOTHING",
        )
        .await
        .unwrap();
    }
    let uri = format!("/api/v1/notifications/{}/read", ids[0]);
    let (st, _) = call(&app(&t, uid(2)), "POST", &uri, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        read_counts(&t).await,
        [("First".to_owned(), 2), ("Second".to_owned(), 1)]
    );
}

#[tokio::test]
async fn read_counts_follow_new_reads_only_and_survive_concurrent_read_alls() {
    let t = db().await;
    let first = broadcast(&t, plain("all", "First")).await;
    for title in ["Second", "Third"] {
        broadcast(&t, plain("all", title)).await;
    }
    let uri = format!("/api/v1/notifications/{first}/read");
    for _ in 0..2 {
        let (st, _) = call(&app(&t, uid(1)), "POST", &uri, None).await;
        assert_eq!(st, StatusCode::OK);
    }
    // User 1 already read the first one; everyone reads the rest, twice.
    let answers = futures_util::future::join_all((0..12u128).map(|i| {
        let app = app(&t, uid(1 + i % 6));
        async move { call(&app, "POST", "/api/v1/notifications/read-all", None).await }
    }))
    .await;
    assert!(answers.iter().all(|(st, _)| *st == StatusCode::OK));
    let updated: i64 = answers
        .iter()
        .map(|(_, v)| v["updated"].as_i64().unwrap())
        .sum();
    assert_eq!(updated, 6 * 3 - 1);
    assert_eq!(
        read_counts(&t).await,
        ["First", "Second", "Third"].map(|t| (t.to_owned(), 6))
    );
}

/// Nobody who reads or edits a broadcast waits for somebody else whose read is not committed yet.
#[tokio::test]
async fn readers_of_one_broadcast_do_not_wait_for_each_other() {
    let t = db().await;
    let ids = [
        broadcast(&t, plain("all", "First")).await,
        broadcast(&t, plain("all", "Second")).await,
    ];
    // Another reader of both, whose transaction stays open.
    let mut slow = t.db().pool().begin().await.unwrap();
    sqlx::query(
        "INSERT INTO inbox.broadcast_reads (broadcast_id, user_id)
         SELECT id, gen_random_uuid() FROM inbox.broadcasts",
    )
    .execute(&mut *slow)
    .await
    .unwrap();
    let reads = futures_util::future::join_all((1..=20u128).map(|n| {
        let app = app(&t, uid(n));
        let one = format!("/api/v1/notifications/{}/read", ids[0]);
        async move {
            for uri in [one.as_str(), "/api/v1/notifications/read-all"] {
                let (st, v) = call(&app, "POST", uri, None).await;
                assert_eq!(st, StatusCode::OK, "{v}");
            }
        }
    }));
    let limit = std::time::Duration::from_secs(20);
    tokio::time::timeout(limit, reads)
        .await
        .expect("the readers wait for the open transaction");
    let uri = format!("{BASE}/{}", ids[0]);
    let edit = async { send(&staff(&t), "PATCH", &uri, Some(json!({"body": "New"}))).await };
    let (st, v) = tokio::time::timeout(limit, edit)
        .await
        .expect("the edit waits for the open transaction");
    assert_eq!((st, &v["read_count"]), (StatusCode::OK, &json!(20)));

    let counts = |n| ["First", "Second"].map(|t| (t.to_owned(), n));
    assert_eq!(read_counts(&t).await, counts(20));
    slow.commit().await.unwrap();
    assert_eq!(read_counts(&t).await, counts(21));
}

/// Marking again what is read already writes nothing and announces nothing.
#[tokio::test]
async fn a_repeated_read_is_silent() {
    let t = db().await;
    let user = uid(1);
    invoice_paid(&t, user, 1, "10000").await;
    broadcast(&t, plain("all", "News")).await;
    let app = app(&t, user);
    let (_, list) = call(&app, "GET", "/api/v1/notifications", None).await;
    let uris: Vec<String> = list["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| format!("/api/v1/notifications/{}/read", n["id"].as_str().unwrap()))
        .chain(["/api/v1/notifications/read-all".to_owned()])
        .collect();
    assert_eq!(uris.len(), 3);
    let mut listener = sqlx::postgres::PgListener::connect_with(t.db().pool())
        .await
        .unwrap();
    listener.listen("inbox_changed").await.unwrap();
    let versions = "SELECT string_agg(xmin::text || ctid::text, ',') FROM inbox.notifications";
    let mut stored: Vec<String> = Vec::new();
    for _ in 0..2 {
        for uri in &uris {
            let (st, v) = call(&app, "POST", uri, None).await;
            assert_eq!(st, StatusCode::OK, "{v}");
        }
        stored.push(
            sqlx::query_scalar(versions)
                .fetch_one(t.db().pool())
                .await
                .unwrap(),
        );
    }
    assert_eq!(stored[0], stored[1]);
    // A read is announced on a task of its own, after the answer.
    for _ in 0..2 {
        let heard = tokio::time::timeout(WAIT, listener.recv())
            .await
            .expect("a signal per new read")
            .unwrap();
        assert_eq!(heard.payload(), format!("u:{user}"));
    }
    let more = tokio::time::timeout(std::time::Duration::from_millis(300), listener.recv()).await;
    assert!(more.is_err(), "a signal for nothing");
}

/// Reads counted before the slots existed stay in the total.
#[tokio::test]
async fn reads_from_before_the_slots_are_kept() {
    let before = kit_db::ModuleMigrations::new("inbox", mod_inbox::MIGRATIONS.items.split_at(5).0);
    let t = TestDb::new(&[&before]).await;
    exec(
        &t,
        "INSERT INTO inbox.broadcasts (id, audience, title, body, created_by)
         VALUES (gen_random_uuid(), 'all', 'News', 'B', gen_random_uuid())",
    )
    .await
    .unwrap();
    let read = "INSERT INTO inbox.broadcast_reads (broadcast_id, user_id)
                SELECT id, gen_random_uuid() FROM inbox.broadcasts, generate_series(1, 3)";
    exec(&t, read).await.unwrap();
    kit_db::migrate(t.db(), &[&mod_inbox::MIGRATIONS])
        .await
        .unwrap();
    assert_eq!(read_counts(&t).await, [("News".to_owned(), 3)]);
    exec(&t, read).await.unwrap();
    assert_eq!(read_counts(&t).await, [("News".to_owned(), 6)]);
}

#[tokio::test]
async fn existing_reads_are_counted_by_the_migration() {
    let before = kit_db::ModuleMigrations::new("inbox", mod_inbox::MIGRATIONS.items.split_at(4).0);
    let t = TestDb::new(&[&before]).await;
    for (n, title) in [(1, "Read"), (2, "Unread")] {
        sqlx::query(
            "INSERT INTO inbox.broadcasts (id, audience, title, body, created_by)
             VALUES ($1, 'all', $2, 'B', $1)",
        )
        .bind(uid(n))
        .bind(title)
        .execute(t.db().pool())
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO inbox.broadcast_reads (broadcast_id, user_id) SELECT $1, gen_random_uuid() FROM generate_series(1, 3)")
        .bind(uid(1))
        .execute(t.db().pool())
        .await
        .unwrap();
    kit_db::migrate(t.db(), &[&mod_inbox::MIGRATIONS])
        .await
        .unwrap();
    assert_eq!(
        read_counts(&t).await,
        [("Read".to_owned(), 3), ("Unread".to_owned(), 0)]
    );
}

#[tokio::test]
async fn the_broadcast_history_cannot_be_rewritten() {
    let t = db().await;
    broadcast(&t, plain("all", "News")).await;
    for sql in [
        "UPDATE inbox.broadcast_audit SET action = 'x'",
        "DELETE FROM inbox.broadcast_audit",
        "TRUNCATE inbox.broadcast_audit",
    ] {
        let e = exec(&t, sql).await.unwrap_err();
        assert!(e.to_string().contains("append-only"), "{sql}: {e}");
    }
}

/// A kind written by a newer version: the list cannot show it, so nothing may count it or mark it
/// as read, and it is still unread once this version knows it.
#[tokio::test]
async fn an_unknown_stored_kind_is_neither_listed_counted_nor_read() {
    let t = db().await;
    let user = uid(1);
    assert!(invoice_paid(&t, user, 1, "100").await);
    sqlx::query(
        "INSERT INTO inbox.notifications (id, user_id, kind, dedupe_key, created_at)
         VALUES ($1, $2, 'from_the_future', 'future', now() + interval '1 hour')",
    )
    .bind(uid(77))
    .bind(user)
    .execute(t.db().pool())
    .await
    .unwrap();
    let a = app(&t, user);
    for uri in [
        "/api/v1/notifications",
        "/api/v1/notifications?unread=true",
        "/api/v1/notifications?page_size=1",
    ] {
        let (_, v) = call(&a, "GET", uri, None).await;
        assert_eq!(v["count"], 1, "{uri}: {v}");
        assert_eq!(v["results"].as_array().unwrap().len(), 1, "{uri}: {v}");
    }
    let (_, list) = call(&a, "GET", "/api/v1/notifications", None).await;
    let (_, c) = call(&a, "GET", "/api/v1/notifications/unread-count", None).await;
    assert_eq!(c["count"], 1);
    assert_eq!(c["latest_at"], list["results"][0]["created_at"]);

    let uri = format!("/api/v1/notifications/{}/read", uid(77));
    let (st, _) = call(&a, "POST", &uri, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (_, all) = call(&a, "POST", "/api/v1/notifications/read-all", None).await;
    assert_eq!(all["updated"], 1);
    let unread: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM inbox.notifications WHERE read_at IS NULL")
            .fetch_all(t.db().pool())
            .await
            .unwrap();
    assert_eq!(unread, ["from_the_future"]);
}

/// Nothing is written when a scheduled broadcast starts or ends, yet an open stream must follow.
#[tokio::test]
async fn stream_follows_the_schedule_of_a_broadcast() {
    let t = db().await;
    let inbox = live(&t).await;
    let mut sse = Sse::open(&router_for(&inbox, uid(1), &[])).await;
    assert_eq!(sse.unread(WAIT).await.unwrap()["count"], 0);

    let now = Utc::now();
    let mut b = plain("all", "Scheduled");
    b["starts_at"] = json!(now + Duration::seconds(5));
    b["ends_at"] = json!(now + Duration::seconds(12));
    broadcast(&t, b).await;
    let wait = WAIT * 2;
    assert_eq!(sse.unread(wait).await.expect("it started")["count"], 1);
    assert!(Utc::now() >= now + Duration::seconds(5));
    assert_eq!(sse.unread(wait).await.expect("it ended")["count"], 0);
}

#[tokio::test]
async fn planned_notifications_announce_all_users_in_one_statement() {
    let t = db().await;
    // One connection, so its prepared statements show everything that ran.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(t.connect_options())
        .await
        .unwrap();
    let mut heard = sqlx::postgres::PgListener::connect_with(t.db().pool())
        .await
        .unwrap();
    heard.listen("inbox_changed").await.unwrap();
    // Three users, the first one with two notifications.
    let plans = [1u128, 1, 2, 3]
        .into_iter()
        .enumerate()
        .map(|(i, user)| mod_inbox::NewNotification {
            user_id: uid(user),
            kind: support::NotificationKind::InvoicePaid,
            params: json!({}),
            link: None,
            dedupe_key: format!("plan:{i}"),
        })
        .collect();
    assert!(
        mod_inbox::insert_plans::<support::Catalog>(&pool, plans)
            .await
            .unwrap()
    );
    let runs: i64 = sqlx::query_scalar(
        "SELECT sum(generic_plans + custom_plans)::bigint FROM pg_prepared_statements
          WHERE statement LIKE 'SELECT pg_notify(%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(runs, 1);
    let mut got = Vec::new();
    for _ in 0..3 {
        let n = tokio::time::timeout(WAIT, heard.recv())
            .await
            .expect("a signal per user")
            .unwrap();
        got.push(n.payload().to_owned());
    }
    got.sort();
    assert_eq!(got, [1, 2, 3].map(|n| format!("u:{}", uid(n))));
}

#[tokio::test]
async fn the_stream_catches_up_after_the_listener_lost_its_connection() {
    let t = db().await;
    let inbox = live(&t).await;
    let mut sse = Sse::open(&router_for(&inbox, uid(1), &[])).await;
    assert_eq!(sse.unread(WAIT).await.unwrap()["count"], 0);
    exec(
        &t,
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
          WHERE datname = current_database() AND query LIKE 'LISTEN%' AND pid <> pg_backend_pid()",
    )
    .await
    .unwrap();
    assert!(invoice_paid(&t, uid(1), 1, "100").await);
    assert_eq!(sse.unread(WAIT * 2).await.expect("caught up")["count"], 1);
}

#[tokio::test]
async fn the_export_holds_the_users_own_notifications() {
    use ports::account::AccountDataPort;
    let t = db().await;
    let plans = vec![plan(uid(1), "a"), plan(uid(1), "b"), plan(uid(2), "c")];
    mod_inbox::insert_plans::<support::Catalog>(t.db().pool(), plans)
        .await
        .unwrap();
    let mut conn = t.db().pool().acquire().await.unwrap();
    let out = mod_inbox::AccountDataService
        .export(&mut conn, uid(1))
        .await
        .unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].key, "notifications");
    let text = out[0].data.to_string();
    assert_eq!(text.matches("created_at").count(), 2, "{text}");
    assert!(!text.contains("dedupe_key"), "{text}");
}

#[tokio::test]
async fn broadcasts_of_a_given_up_audience_leave_the_staff_list_and_need_a_new_one() {
    let t = db().await;
    let gone = broadcast(&t, plain("all", "Old")).await;
    broadcast(&t, plain("all", "Kept")).await;
    sqlx::query("UPDATE inbox.broadcasts SET audience = 'given_up' WHERE id = $1::uuid")
        .bind(gone.to_string())
        .execute(t.db().pool())
        .await
        .unwrap();
    assert_eq!(read_counts(&t).await, [("Kept".to_owned(), 0)]);
    let uri = format!("{BASE}/{gone}");
    let (st, v) = send(&staff(&t), "PATCH", &uri, Some(json!({"active": false}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(v["error"]["fields"]["audience"].is_array(), "{v}");
    let (st, v) = send(&staff(&t), "PATCH", &uri, Some(json!({"audience": "all"}))).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(read_counts(&t).await.len(), 2);
}

#[tokio::test]
async fn a_broadcast_time_outside_the_supported_years_is_refused() {
    let t = db().await;
    let far = "+012026-01-01T00:00:00Z";
    for field in ["starts_at", "ends_at"] {
        let mut b = plain("all", "Far");
        b[field] = json!(far);
        let (st, v) = send(&staff(&t), "POST", BASE, Some(b)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{field}: {v}");
        assert!(v["error"]["fields"][field].is_array(), "{v}");
    }
    let uri = format!("{BASE}/{}", broadcast(&t, plain("all", "Near")).await);
    let (st, v) = send(&staff(&t), "PATCH", &uri, Some(json!({"ends_at": far}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
}

#[tokio::test]
async fn plans_with_the_same_keys_in_another_order_do_not_deadlock() {
    let t = db().await;
    let pool = t.db().pool();
    let plans = |keys: &mut dyn Iterator<Item = u128>| -> Vec<_> {
        keys.map(|n| plan(uid(n), &format!("k{n:03}"))).collect()
    };
    for _ in 0..10 {
        let (a, b) = tokio::join!(
            mod_inbox::insert_plans::<support::Catalog>(pool, plans(&mut (0..200))),
            mod_inbox::insert_plans::<support::Catalog>(pool, plans(&mut (0..200).rev())),
        );
        assert!(a.unwrap() || b.unwrap());
        assert_eq!(sqlx_count(&t).await, 200);
        sqlx::query("DELETE FROM inbox.notifications")
            .execute(pool)
            .await
            .unwrap();
    }
}

#[test]
fn every_documented_example_fits_its_schema() {
    Api::<Inbox>::new()
        .module(support::routes())
        .validate_examples(&kit_api::ApiInfo {
            title: "t",
            version: "1",
            description: "",
        })
        .expect("examples");
}

/// A read stored after the erasure would link the account to the broadcast for good.
#[tokio::test]
async fn a_read_during_the_erasure_leaves_nothing_behind() {
    let t = db().await;
    let pool = t.db().pool();
    let first = broadcast(&t, plain("all", "First")).await;
    let inbox = dir_inbox(&t, vec![(uid(1), "active")]);
    let app = router_for(&inbox, uid(1), &[]);
    let mut tx = pool.begin().await.unwrap();
    erase(&mut tx, uid(1)).await;
    let one = format!("/api/v1/notifications/{first}/read");
    let commit = async {
        t.wait_for_locks(2).await;
        tx.commit().await.unwrap();
    };
    let ((read, _), (all, v), ()) = tokio::join!(
        call(&app, "POST", &one, None),
        call(&app, "POST", "/api/v1/notifications/read-all", None),
        commit
    );
    assert_eq!((read, all), (StatusCode::NOT_FOUND, StatusCode::OK));
    assert_eq!(v["updated"], 0);
    let reads: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM inbox.broadcast_reads")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(reads, 0);
}

/// The database keeps microseconds: an end in the same one as the start was a 500.
#[tokio::test]
async fn times_are_compared_as_they_are_stored() {
    let t = db().await;
    let s = staff(&t);
    let mut b = plain("all", "Short");
    b["starts_at"] = json!("2027-01-01T00:00:00.0000001Z");
    b["ends_at"] = json!("2027-01-01T00:00:00.0000005Z");
    let (st, v) = send(&s, "POST", BASE, Some(b.clone())).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(v["error"]["fields"]["ends_at"].is_array());
    b["ends_at"] = json!("2027-01-02T00:00:00Z");
    let uri = format!("{BASE}/{}", broadcast(&t, b).await);
    let near = json!({"ends_at": "2027-01-01T00:00:00.0000005Z"});
    let (st, _) = send(&s, "PATCH", &uri, Some(near)).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let same = json!({"ends_at": "2027-01-02T00:00:00.0000005Z"});
    let (st, _) = send(&s, "PATCH", &uri, Some(same)).await;
    assert_eq!(st, StatusCode::OK);
    let edits: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM inbox.broadcast_audit WHERE action <> 'create'",
    )
    .fetch_one(t.db().pool())
    .await
    .unwrap();
    assert_eq!(edits, 0, "nothing changed");
}

#[test]
fn debug_shows_no_message() {
    let secret = "Your card 6037";
    let plan = mod_inbox::NewNotification {
        user_id: uid(1),
        kind: "k",
        params: json!({"text": secret}),
        link: None,
        dedupe_key: secret.into(),
    };
    let message: mod_inbox::SendNotification = serde_json::from_value(
        json!({"user_ids": [uid(1)], "title": secret, "body": secret, "reason": secret}),
    )
    .unwrap();
    let shown = format!("{plan:?} {message:?}");
    assert!(
        shown.contains("recipients: 1") && !shown.contains("6037"),
        "{shown}"
    );
}
