#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{StatusCode, header},
    middleware::{self, Next},
    response::Response,
};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::{Uuid, testing::TestDb};
use mod_settings::Settings;

mod support;
use serde_json::{Value, json};
use support::Toy;
use tower::ServiceExt;

const URL: &str = "/api/v1/admin/saved-filters";

struct Env {
    _t: TestDb,
    state: Settings<Toy>,
}

impl Env {
    async fn new() -> Env {
        kit_http::i18n::register(mod_settings::MESSAGES);
        let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
        let state = Settings::new(t.db().clone(), Toy, support::lists());
        Env { _t: t, state }
    }

    fn as_user(&self, user: u128, perms: &[&str]) -> Router {
        let principal = Principal {
            user_id: Some(Uuid::from_u128(user).to_string()),
            permissions: perms
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>(),
            ..Default::default()
        };
        Api::<Settings<Toy>>::new()
            .module(mod_settings::routes::<Settings<Toy>, Toy>())
            .router()
            .layer(middleware::from_fn(move |mut req: Request, next: Next| {
                let p = principal.clone();
                async move {
                    req.extensions_mut().insert(p);
                    Ok::<Response, std::convert::Infallible>(next.run(req).await)
                }
            }))
            .layer(middleware::from_fn(kit_http::i18n::localize))
            .with_state(self.state.clone())
    }

    /// Staff holding the view permission of every list.
    fn staff(&self, user: u128) -> Router {
        self.as_user(
            user,
            &[
                "admin.access",
                "tickets.view",
                "users.view",
                "catalog.view",
                "orders.view",
                "invoices.view",
            ],
        )
    }

    /// Staff who may open tickets only.
    fn tickets_only(&self, user: u128) -> Router {
        self.as_user(user, &["admin.access", "tickets.view"])
    }
}

struct Reply {
    status: StatusCode,
    json: Value,
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> Reply {
    let b = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("accept-language", "en");
    let req = match body {
        Some(v) => b
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .expect("req");
    let resp = app.clone().oneshot(req).await.expect("resp");
    let status = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    Reply {
        status,
        json: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn create(app: &Router, list: &str, name: &str, query: Value, shared: bool) -> Reply {
    call(
        app,
        "POST",
        URL,
        Some(json!({"list": list, "name": name, "query": query, "shared": shared})),
    )
    .await
}

async fn names(app: &Router, list: &str) -> Vec<String> {
    let r = call(app, "GET", &format!("{URL}?list={list}"), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    r.json
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap().to_owned())
        .collect()
}

/// The English texts of the field's errors mapped back to their codes.
fn field_codes(r: &Reply, field: &str) -> Vec<&'static str> {
    r.json["error"]["fields"][field]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|text| {
                    mod_settings::MESSAGES
                        .iter()
                        .find(|m| m.en == text)
                        .map_or("?", |m| m.code)
                })
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn create_list_update_delete_round_trip() {
    let env = Env::new().await;
    let a = env.staff(10);
    let r = create(
        &a,
        "tickets",
        "  Open urgent ",
        json!({"status": ["open", "pending"], "priority": "urgent"}),
        false,
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert_eq!(r.json["name"], "Open urgent");
    assert_eq!(r.json["list"], "tickets");
    assert_eq!(r.json["mine"], true);
    assert_eq!(r.json["shared"], false);
    assert_eq!(r.json["query"]["status"], json!(["open", "pending"]));
    let id = r.json["id"].as_str().unwrap().to_owned();

    // Rename only: the query stays.
    let r = call(
        &a,
        "PUT",
        &format!("{URL}/{id}"),
        Some(json!({"name": "Urgent"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["name"], "Urgent");
    assert_eq!(r.json["query"]["priority"], "urgent");
    // Replace the query and share it.
    let r = call(
        &a,
        "PUT",
        &format!("{URL}/{id}"),
        Some(json!({"query": {"q": "x"}, "shared": true})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["query"], json!({"q": "x"}));
    assert_eq!(r.json["shared"], true);

    let r = call(&a, "DELETE", &format!("{URL}/{id}"), None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(names(&a, "tickets").await.is_empty());
    let r = call(&a, "DELETE", &format!("{URL}/{id}"), None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn staff_only_see_and_edit_their_own() {
    let env = Env::new().await;
    let (a, b) = (env.staff(10), env.staff(11));
    let mine = create(&a, "customers", "A private", json!({"q": "a"}), false).await;
    assert_eq!(mine.status, StatusCode::CREATED);
    create(&b, "customers", "B private", json!({"q": "b"}), false).await;

    assert_eq!(names(&a, "customers").await, vec!["A private"]);
    assert_eq!(names(&b, "customers").await, vec!["B private"]);

    // B cannot read, rename or delete A's filter: 404, and it is untouched.
    let id = mine.json["id"].as_str().unwrap();
    let r = call(
        &b,
        "PUT",
        &format!("{URL}/{id}"),
        Some(json!({"name": "Hijack"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = call(&b, "DELETE", &format!("{URL}/{id}"), None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(names(&a, "customers").await, vec!["A private"]);

    // Lists are separate too.
    assert!(names(&a, "products").await.is_empty());
}

#[tokio::test]
async fn shared_filters_are_visible_to_list_viewers_and_editable_by_owner_only() {
    let env = Env::new().await;
    let (a, b) = (env.staff(10), env.staff(11));
    let shared = create(&a, "tickets", "Team queue", json!({"status": "open"}), true).await;
    assert_eq!(shared.status, StatusCode::CREATED);
    create(
        &a,
        "tickets",
        "Mine only",
        json!({"status": "closed"}),
        false,
    )
    .await;
    let id = shared.json["id"].as_str().unwrap();

    // B sees the shared one, flagged as not theirs; the private one stays hidden.
    let r = call(&b, "GET", &format!("{URL}?list=tickets"), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let rows = r.json.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "Team queue");
    assert_eq!(rows[0]["mine"], false);
    assert_eq!(rows[0]["owner_id"], Uuid::from_u128(10).to_string());
    // The owner sees both, own first.
    assert_eq!(names(&a, "tickets").await, vec!["Mine only", "Team queue"]);

    // Only the creator edits or deletes it.
    let r = call(
        &b,
        "PUT",
        &format!("{URL}/{id}"),
        Some(json!({"shared": false})),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = call(&b, "DELETE", &format!("{URL}/{id}"), None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(names(&b, "tickets").await, vec!["Team queue"]);

    // Staff without the list's view permission see nothing of it (403), and others' shared
    // filters of another list never leak across lists.
    let blind = env.as_user(12, &["admin.access", "orders.view"]);
    let r = call(&blind, "GET", &format!("{URL}?list=tickets"), None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(names(&blind, "orders").await.is_empty());
    let r = create(&blind, "tickets", "Nope", json!({}), false).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    // Unsharing hides it again.
    let r = call(
        &a,
        "PUT",
        &format!("{URL}/{id}"),
        Some(json!({"shared": false})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(names(&b, "tickets").await.is_empty());
}

#[tokio::test]
async fn access_needs_staff_and_a_list() {
    let env = Env::new().await;
    // A customer (no admin.access) is refused outright.
    let customer = env.as_user(1, &[]);
    let r = call(&customer, "GET", &format!("{URL}?list=tickets"), None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    let a = env.tickets_only(10);
    let r = call(&a, "GET", URL, None).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_codes(&r, "list"), vec!["setting_required"]);
    let r = call(&a, "GET", &format!("{URL}?list=wallets"), None).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_codes(&r, "list"), vec!["saved_filter_list_invalid"]);
    let r = create(&a, "wallets", "x", json!({}), false).await;
    assert_eq!(field_codes(&r, "list"), vec!["saved_filter_list_invalid"]);
}

#[tokio::test]
async fn limits_name_count_and_uniqueness() {
    let env = Env::new().await;
    let a = env.staff(10);
    // Name: 1..=60 characters (counted as characters, not bytes), trimmed.
    let r = create(&a, "orders", "   ", json!({}), false).await;
    assert_eq!(field_codes(&r, "name"), vec!["setting_required"]);
    let r = create(&a, "orders", &"x".repeat(61), json!({}), false).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_codes(&r, "name"), vec!["setting_too_long"]);
    let r = create(&a, "orders", "bad\nname", json!({}), false).await;
    assert_eq!(field_codes(&r, "name"), vec!["setting_invalid"]);
    let sixty_persian = "ف".repeat(60);
    let r = create(&a, "orders", &sixty_persian, json!({}), false).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let r = create(&a, "orders", &"y".repeat(60), json!({}), false).await;
    assert_eq!(r.status, StatusCode::CREATED);

    // Names are unique per person per list, ignoring case; another list or person may reuse.
    let r = create(&a, "orders", &"Y".repeat(60), json!({}), false).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert!(
        create(&a, "invoices", &"Y".repeat(60), json!({}), false)
            .await
            .status
            == StatusCode::CREATED
    );
    let b = env.staff(11);
    assert!(
        create(&b, "orders", &"y".repeat(60), json!({}), false)
            .await
            .status
            == StatusCode::CREATED
    );
    // A rename onto an existing name collides too.
    let other = create(&a, "orders", "other", json!({}), false).await;
    let id = other.json["id"].as_str().unwrap();
    let r = call(
        &a,
        "PUT",
        &format!("{URL}/{id}"),
        Some(json!({"name": "Y".repeat(60)})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT);

    // 50 per person per list (the two above plus 'other' are already 3 in orders).
    for i in 3..50 {
        let r = create(&a, "orders", &format!("f{i}"), json!({}), false).await;
        assert_eq!(r.status, StatusCode::CREATED, "{i}: {}", r.json);
    }
    let r = create(&a, "orders", "one too many", json!({}), false).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_codes(&r, "name"), vec!["saved_filter_limit"]);
    // Other people and other lists have their own budget; deleting frees a slot.
    assert_eq!(
        create(&a, "products", "fresh", json!({}), false)
            .await
            .status,
        StatusCode::CREATED
    );
    assert_eq!(
        create(&b, "orders", "fresh", json!({}), false).await.status,
        StatusCode::CREATED
    );
    let r = call(&a, "DELETE", &format!("{URL}/{id}"), None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(
        create(&a, "orders", "one too many", json!({}), false)
            .await
            .status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn query_size_limit_is_four_kilobytes() {
    let env = Env::new().await;
    let a = env.staff(10);
    // Exactly 4096 bytes of compact JSON passes: {"k":"<n x>"} is 8 bytes of framing.
    let ok = json!({"k": "x".repeat(4096 - 8)});
    assert_eq!(serde_json::to_string(&ok).unwrap().len(), 4096);
    assert_eq!(
        create(&a, "products", "edge", ok, false).await.status,
        StatusCode::CREATED
    );
    let big = json!({"k": "x".repeat(4096 - 8 + 1)});
    let r = create(&a, "products", "big", big, false).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        field_codes(&r, "query"),
        vec!["saved_filter_query_too_large"]
    );
    // Same rule on update.
    let id = names_first_id(&a, "products").await;
    let r = call(
        &a,
        "PUT",
        &format!("{URL}/{id}"),
        Some(json!({"query": {"k": "x".repeat(5000)}})),
    )
    .await;
    assert_eq!(
        field_codes(&r, "query"),
        vec!["saved_filter_query_too_large"]
    );
}

async fn names_first_id(app: &Router, list: &str) -> String {
    let r = call(app, "GET", &format!("{URL}?list={list}"), None).await;
    r.json[0]["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn invalid_query_shapes_are_rejected() {
    let env = Env::new().await;
    let a = env.staff(10);
    let bad = [
        json!("status=open"),          // not an object
        json!(["a"]),                  // array at the top
        json!(null),                   // null
        json!({"status": 1}),          // number
        json!({"status": true}),       // bool
        json!({"status": null}),       // null value
        json!({"status": {"a": "b"}}), // nested object
        json!({"status": [["a"]]}),    // nested array
        json!({"status": ["a", 2]}),   // mixed array
        json!({"Status": "a"}),        // upper case key
        json!({"paid_at-gte": "a"}),   // dash in key
        json!({"a1": "a"}),            // digit in key
        json!({"": "a"}),              // empty key
        json!({"k".repeat(41): "a"}),  // key too long
        json!({"page size": "a"}),     // space in key
    ];
    for (i, q) in bad.into_iter().enumerate() {
        let r = create(&a, "customers", &format!("bad{i}"), q.clone(), false).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{q}");
        assert_eq!(
            field_codes(&r, "query"),
            vec!["saved_filter_query_invalid"],
            "{q}"
        );
    }
    // The same checks guard an update, and nothing was stored.
    let good = create(&a, "customers", "good", json!({"q": "a"}), false).await;
    let id = good.json["id"].as_str().unwrap();
    let r = call(
        &a,
        "PUT",
        &format!("{URL}/{id}"),
        Some(json!({"query": {"q": 1}})),
    )
    .await;
    assert_eq!(field_codes(&r, "query"), vec!["saved_filter_query_invalid"]);
    assert_eq!(names(&a, "customers").await, vec!["good"]);

    // Valid edge shapes: empty object, empty array, a 40-character key, unicode values.
    for (i, q) in [
        json!({}),
        json!({"tags": []}),
        json!({"k".repeat(40): "ok"}),
        json!({"search": "پایدار", "status": ["a", "b"]}),
        json!({"paid_at__gte": "2026-12-01"}),
    ]
    .into_iter()
    .enumerate()
    {
        let r = create(&a, "invoices", &format!("ok{i}"), q.clone(), false).await;
        assert_eq!(r.status, StatusCode::CREATED, "{q}: {}", r.json);
        assert_eq!(r.json["query"], q);
    }
}

#[tokio::test]
async fn new_codes_are_translated() {
    kit_http::i18n::register(mod_settings::MESSAGES);
    for code in [
        "saved_filter_list_invalid",
        "saved_filter_query_invalid",
        "saved_filter_query_too_large",
        "saved_filter_limit",
        "saved_filter_name_taken",
    ] {
        let m = mod_settings::MESSAGES
            .iter()
            .find(|m| m.code == code)
            .unwrap_or_else(|| panic!("{code} missing"));
        assert!(
            !m.fa.is_empty() && !m.ar.is_empty() && !m.en.is_empty(),
            "{code}"
        );
    }
}
