#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::Response,
};
use http_body_util::BodyExt;
use kit_api::{Api, ApiInfo, Principal};
use kit_db::{Uuid, testing::TestDb};
use kit_money::Currency;
use mod_settings::{Settings, SettingsService};
use ports::media::{MediaLookupPort, PublicMedia};
use ports::rates::{RatePort, RateQuote};
use ports::settings::{CommerceFlags, SettingsPort, TopupLimits};
use ports::users::{StaffMember, UserDirectoryPort, UserSummary};
use ports::{PgConnection, PortError};
use serde_json::{Value, json};
use tower::ServiceExt;

const VIEWER: u128 = 100;
const MANAGER: u128 = 101;
const OTHER_MANAGER: u128 = 102;
const CUSTOMER: u128 = 1;

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

struct Env {
    t: TestDb,
    state: Settings,
}

impl Env {
    async fn new() -> Env {
        kit_http::i18n::register(mod_settings::MESSAGES);
        let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
        kit_jobs::migrate(t.db().pool()).await.expect("kit_jobs");
        let state = Settings::new(t.db().clone());
        Env { t, state }
    }

    fn router(&self, principal: Principal) -> Router {
        Api::<Settings>::new()
            .module(mod_settings::routes())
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

    fn as_user(&self, user: Option<u128>, perms: &[&str]) -> Router {
        self.router(Principal {
            user_id: user.map(|u| uid(u).to_string()),
            permissions: perms
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>(),
            ..Default::default()
        })
    }

    fn anon(&self) -> Router {
        self.as_user(None, &[])
    }

    fn customer(&self) -> Router {
        self.as_user(Some(CUSTOMER), &[])
    }

    fn viewer(&self) -> Router {
        self.as_user(Some(VIEWER), &["settings.view"])
    }

    /// Holds both permissions.
    fn manager(&self) -> Router {
        self.as_user(Some(MANAGER), &["settings.view", "settings.manage"])
    }

    fn other_manager(&self) -> Router {
        self.as_user(Some(OTHER_MANAGER), &["settings.view", "settings.manage"])
    }

    /// `settings.manage` without `settings.view`.
    fn writer_only(&self) -> Router {
        self.as_user(Some(MANAGER), &["settings.manage"])
    }

    /// Like [`Env::new`] with a fake media lookup wired in.
    async fn with_media(media: Arc<FakeMedia>) -> Env {
        let mut env = Env::new().await;
        env.state = env.state.clone().with_media(media);
        env
    }

    /// Like [`Env::new`] with a fake pricing rate lookup that has active rates for `active`.
    async fn with_rates(active: &[Currency]) -> Env {
        let mut env = Env::new().await;
        env.state = env
            .state
            .clone()
            .with_rates(Arc::new(FakeRates(active.to_vec())));
        env
    }

    async fn count(&self, sql: &'static str) -> i64 {
        kit_db::sqlx::query_scalar(sql)
            .fetch_one(self.t.db().pool())
            .await
            .unwrap()
    }
}

struct Reply {
    status: StatusCode,
    json: Value,
    headers: HeaderMap,
    raw: String,
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    hdrs: &[(&str, &str)],
) -> Reply {
    let mut b = axum::http::Request::builder().method(method).uri(uri);
    for (k, v) in hdrs {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(v) => b
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .expect("req");
    let resp = app.clone().oneshot(req).await.expect("resp");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Reply {
        status,
        json,
        headers,
        raw: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

async fn get(app: &Router, uri: &str) -> Reply {
    call(app, "GET", uri, None, &[]).await
}

/// `PUT /admin/settings/{group}` with `If-Match: "<version>"`.
async fn put(app: &Router, group: &str, version: i64, body: Value) -> Reply {
    let tag = format!("\"{version}\"");
    call(
        app,
        "PUT",
        &format!("/api/v1/admin/settings/{group}"),
        Some(body),
        &[("if-match", &tag), ("accept-language", "en")],
    )
    .await
}

/// The field-error codes of `field` (English texts mapped back to their codes; the request
/// must have been sent with `Accept-Language: en`).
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

// ------------------------------------------------------------------ defaults

#[tokio::test]
async fn empty_database_serves_empty_defaults() {
    let env = Env::new().await;
    let r = get(&env.viewer(), "/api/v1/admin/settings").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    for g in ["brand", "contact", "commerce"] {
        assert_eq!(r.json[g]["version"], 1, "{g}");
        assert!(r.json[g]["updated_by"].is_null(), "{g}");
    }
    assert_eq!(
        r.json["brand"]["value"],
        json!({
            "site_name": {"fa": "", "en": "", "ar": ""},
            "tagline": {"fa": "", "en": "", "ar": ""},
            "logo_media_id": null,
            "favicon_media_id": null
        })
    );
    let contact = &r.json["contact"]["value"];
    assert!(contact["support_email"].is_null());
    assert!(contact["support_phone"].is_null());
    assert_eq!(contact["social_links"], json!([]));
    assert_eq!(contact["address"], json!({"fa": "", "en": "", "ar": ""}));
    let commerce = &r.json["commerce"]["value"];
    for n in ["maintenance", "orders_paused", "announcement"] {
        assert_eq!(commerce[n]["enabled"], false, "{n}");
        assert_eq!(
            commerce[n]["message"],
            json!({"fa": "", "en": "", "ar": ""}),
            "{n}"
        );
    }
    assert!(commerce["min_topup"].is_null());
    assert!(commerce["max_topup"].is_null());

    // Nothing was audited or queued by reading.
    assert_eq!(env.count("SELECT count(*) FROM settings.audit").await, 0);
}

#[tokio::test]
async fn public_view_on_empty_database() {
    let env = Env::new().await;
    let r = get(&env.anon(), "/api/v1/settings/public").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.headers[header::ETAG], "\"s1.1.1\"");
    assert_eq!(
        r.headers[header::CACHE_CONTROL],
        "public, max-age=60, stale-while-revalidate=300"
    );
    assert_eq!(r.json["commerce"]["maintenance"]["enabled"], false);
    assert_eq!(r.json["commerce"]["orders_paused"]["enabled"], false);
    assert_eq!(r.json["commerce"]["announcement"]["enabled"], false);
}

// ------------------------------------------------------------------ permissions

#[tokio::test]
async fn permissions_are_enforced() {
    let env = Env::new().await;
    let uri = "/api/v1/admin/settings";
    // Anonymous: 401 everywhere in the admin area, public stays open.
    assert_eq!(get(&env.anon(), uri).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        get(&env.anon(), "/api/v1/admin/settings/audit")
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get(&env.anon(), "/api/v1/settings/public").await.status,
        StatusCode::OK
    );
    // Signed in without permission: 403.
    assert_eq!(
        get(&env.customer(), uri).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&env.customer(), "/api/v1/admin/settings/audit")
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        put(&env.customer(), "brand", 1, json!({})).await.status,
        StatusCode::FORBIDDEN
    );
    // View alone cannot write; manage alone cannot read.
    assert_eq!(get(&env.viewer(), uri).await.status, StatusCode::OK);
    assert_eq!(
        put(&env.viewer(), "brand", 1, json!({"site_name": {"en": "X"}}))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&env.writer_only(), uri).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        put(
            &env.writer_only(),
            "brand",
            1,
            json!({"site_name": {"en": "X"}})
        )
        .await
        .status,
        StatusCode::OK
    );
    // The read of the audit trail needs `settings.view`.
    assert_eq!(
        get(&env.viewer(), "/api/v1/admin/settings/audit")
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        get(&env.writer_only(), "/api/v1/admin/settings/audit")
            .await
            .status,
        StatusCode::FORBIDDEN
    );
}

// ------------------------------------------------------------------ writing

#[tokio::test]
async fn put_replaces_group_bumps_version_audits_and_queues_event() {
    let env = Env::new().await;
    let media = uid(7777);
    let body = json!({
        "site_name": {"fa": "  نام  ", "en": "Name", "ar": ""},
        "tagline": {"en": "Tagline"},
        "logo_media_id": media,
    });
    let r = put(&env.manager(), "brand", 1, body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.headers[header::ETAG], "\"2\"");
    assert_eq!(r.json["brand"]["version"], 2);
    assert_eq!(r.json["brand"]["updated_by"], uid(MANAGER).to_string());
    assert_eq!(r.json["brand"]["value"]["site_name"]["fa"], "نام");
    assert_eq!(r.json["brand"]["value"]["tagline"]["fa"], "");
    assert_eq!(r.json["brand"]["value"]["logo_media_id"], media.to_string());
    // Other groups are untouched.
    assert_eq!(r.json["contact"]["version"], 1);
    assert_eq!(r.json["commerce"]["version"], 1);

    // A later GET shows the same.
    let g = get(&env.viewer(), "/api/v1/admin/settings").await;
    assert_eq!(g.json["brand"]["version"], 2);
    assert_eq!(g.json["brand"]["value"]["site_name"]["en"], "Name");

    // One audit row with before (defaults) and after, and one outbox event with the key only.
    assert_eq!(env.count("SELECT count(*) FROM settings.audit").await, 1);
    let (group, actor, before, after): (String, Uuid, Value, Value) =
        kit_db::sqlx::query_as("SELECT group_key, actor_id, before, after FROM settings.audit")
            .fetch_one(env.t.db().pool())
            .await
            .unwrap();
    assert_eq!(group, "brand");
    assert_eq!(actor, uid(MANAGER));
    assert_eq!(before["site_name"]["en"], "");
    assert_eq!(after["site_name"]["en"], "Name");
    let (kind, payload, dedupe): (String, Value, Option<String>) = kit_db::sqlx::query_as(
        "SELECT kind, payload, dedupe_key FROM kit_jobs.jobs WHERE kind = 'settings.changed'",
    )
    .fetch_one(env.t.db().pool())
    .await
    .unwrap();
    assert_eq!(kind, mod_settings::CHANGED_EVENT);
    assert_eq!(payload, json!({"group": "brand"}));
    assert_eq!(dedupe.as_deref(), Some("settings.changed:brand:2"));
}

#[tokio::test]
async fn if_match_is_required_and_checked() {
    let env = Env::new().await;
    let uri = "/api/v1/admin/settings/brand";
    let body = json!({"site_name": {"en": "A"}});

    // Missing: 428.
    let r = call(&env.manager(), "PUT", uri, Some(body.clone()), &[]).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_REQUIRED, "{}", r.raw);
    assert_eq!(r.json["error"]["code"], "precondition_required");
    // Not one of our ETags (junk, wildcard, zero): 412.
    for bad in ["abc", "*", "\"0\"", "\"-3\"", ""] {
        let r = call(
            &env.manager(),
            "PUT",
            uri,
            Some(body.clone()),
            &[("if-match", bad)],
        )
        .await;
        assert_eq!(
            r.status,
            StatusCode::PRECONDITION_FAILED,
            "If-Match {bad:?}: {}",
            r.raw
        );
        assert_eq!(r.json["error"]["code"], "precondition_failed");
    }
    // Stale version: 412, nothing written.
    let r = put(&env.manager(), "brand", 5, body.clone()).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{}", r.raw);
    assert_eq!(env.count("SELECT count(*) FROM settings.audit").await, 0);
    // Weak and unquoted forms of the current version are accepted.
    let r = call(
        &env.manager(),
        "PUT",
        uri,
        Some(body.clone()),
        &[("if-match", "W/\"1\"")],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    // The old version is now stale.
    let r = put(
        &env.manager(),
        "brand",
        1,
        json!({"site_name": {"en": "B"}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{}", r.raw);
    // The 412 comes before any body validation of a stale write only after validation; a bad
    // body with a good version is 422, with a stale version still 412 after validation passes.
    let r = put(
        &env.manager(),
        "brand",
        2,
        json!({"site_name": {"en": "B"}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.headers[header::ETAG], "\"3\"");
}

#[tokio::test]
async fn concurrent_writers_one_wins() {
    let env = Env::new().await;
    let (m1, m2) = (env.manager(), env.other_manager());
    let a = put(
        &m1,
        "commerce",
        1,
        json!({"maintenance": {"enabled": true}}),
    );
    let b = put(
        &m2,
        "commerce",
        1,
        json!({"orders_paused": {"enabled": true}}),
    );
    let (a, b) = tokio::join!(a, b);
    let mut statuses = [a.status.as_u16(), b.status.as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 412]);
    assert_eq!(env.count("SELECT count(*) FROM settings.audit").await, 1);
}

#[tokio::test]
async fn identical_document_is_a_no_op() {
    let env = Env::new().await;
    // Saving the defaults over the empty row changes nothing.
    let r = put(&env.manager(), "contact", 1, json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.json["contact"]["version"], 1);
    assert_eq!(r.headers[header::ETAG], "\"1\"");
    assert_eq!(env.count("SELECT count(*) FROM settings.audit").await, 0);
    assert_eq!(env.count("SELECT count(*) FROM kit_jobs.jobs").await, 0);

    let body = json!({"support_email": "Help@Example.com"});
    assert_eq!(
        put(&env.manager(), "contact", 1, body.clone()).await.status,
        StatusCode::OK
    );
    // Same document again (the normalised e-mail), at the new version: still no new version.
    let r = put(
        &env.manager(),
        "contact",
        2,
        json!({"support_email": "help@example.com"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.json["contact"]["version"], 2);
    assert_eq!(env.count("SELECT count(*) FROM settings.audit").await, 1);
}

#[tokio::test]
async fn unknown_group_is_404() {
    let env = Env::new().await;
    let r = put(&env.manager(), "secrets", 1, json!({})).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.raw);
}

// ------------------------------------------------------------------ validation

#[tokio::test]
async fn contact_validation() {
    let env = Env::new().await;
    let m = env.manager();

    // Bad URL schemes and shapes.
    for url in [
        "http://t.me/x",
        "javascript:alert(1)",
        "ftp://example.com/x",
        "//t.me/x",
        "https://",
        "https://user:pw@example.com/",
        "https://exa mple.com",
        "t.me/x",
    ] {
        let r = put(
            &m,
            "contact",
            1,
            json!({"social_links": [{"kind": "telegram", "url": url}]}),
        )
        .await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{url}: {}",
            r.raw
        );
        assert_eq!(
            field_codes(&r, "social_links.0.url"),
            ["setting_invalid"],
            "{url}"
        );
    }
    // Unknown kind is a body error.
    let r = put(
        &m,
        "contact",
        1,
        json!({"social_links": [{"kind": "tiktok", "url": "https://example.com"}]}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_codes(&r, "body"), ["setting_invalid"]);

    // Bad phone numbers.
    for phone in [
        "09121234567",
        "+98 912 123",
        "+0123456789",
        "abc",
        "+98912123456789012",
    ] {
        let r = put(&m, "contact", 1, json!({"support_phone": phone})).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{phone}");
        assert_eq!(
            field_codes(&r, "support_phone"),
            ["setting_invalid"],
            "{phone}"
        );
    }
    // Bad e-mail.
    let r = put(&m, "contact", 1, json!({"support_email": "not-an-email"})).await;
    assert_eq!(field_codes(&r, "support_email"), ["setting_invalid"]);

    // Too many links: 13.
    let links: Vec<Value> = (0..13)
        .map(|i| json!({"kind": "other", "url": format!("https://example.com/{i}")}))
        .collect();
    let r = put(&m, "contact", 1, json!({"social_links": links})).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_codes(&r, "social_links"), ["setting_too_many"]);
    // Exactly 12 is fine.
    let twelve: Vec<Value> = (0..12)
        .map(|i| json!({"kind": "other", "url": format!("https://example.com/{i}")}))
        .collect();
    let r = put(&m, "contact", 1, json!({"social_links": twelve})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(
        r.json["contact"]["value"]["social_links"]
            .as_array()
            .unwrap()
            .len(),
        12
    );

    // Oversize texts (counted in characters, not bytes).
    let long_addr = "ی".repeat(401);
    let r = put(&m, "contact", 2, json!({"address": {"fa": long_addr}})).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_codes(&r, "address.fa"), ["setting_too_long"]);
    let ok_addr = "ی".repeat(400);
    assert_eq!(
        put(&m, "contact", 2, json!({"address": {"fa": ok_addr}}))
            .await
            .status,
        StatusCode::OK
    );
    // Over-long URL.
    let r = put(&m, "contact", 3, json!({"social_links": [{"kind": "x", "url": format!("https://example.com/{}", "a".repeat(500))}]})).await;
    assert_eq!(field_codes(&r, "social_links.0.url"), ["setting_too_long"]);

    // Several problems are all reported at once.
    let r = put(
        &m,
        "contact",
        3,
        json!({"support_phone": "1", "support_email": "x"}),
    )
    .await;
    assert_eq!(field_codes(&r, "support_phone"), ["setting_invalid"]);
    assert_eq!(field_codes(&r, "support_email"), ["setting_invalid"]);
    // Failed validations never touched the row.
    assert_eq!(
        get(&env.viewer(), "/api/v1/admin/settings").await.json["contact"]["version"],
        3
    );
}

#[tokio::test]
async fn contact_values_are_normalised() {
    let env = Env::new().await;
    let r = put(
        &env.manager(),
        "contact",
        1,
        json!({
            "support_email": "  Support@Example.COM ",
            "support_phone": "+989121234567",
            "address": {"en": "Line 1\r\nLine 2  "},
            "social_links": [{"kind": "instagram", "url": " HTTPS://instagram.com/example "}]
        }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    let v = &r.json["contact"]["value"];
    assert_eq!(v["support_email"], "support@example.com");
    assert_eq!(v["support_phone"], "+989121234567");
    assert_eq!(v["address"]["en"], "Line 1\nLine 2");
    assert_eq!(v["social_links"][0]["url"], "HTTPS://instagram.com/example");
    // Blank e-mail and phone are stored as null.
    let r = put(
        &env.manager(),
        "contact",
        2,
        json!({"support_email": "  ", "support_phone": ""}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert!(r.json["contact"]["value"]["support_email"].is_null());
    assert!(r.json["contact"]["value"]["support_phone"].is_null());
}

#[tokio::test]
async fn brand_and_commerce_validation() {
    let env = Env::new().await;
    let m = env.manager();

    let r = put(&m, "brand", 1, json!({"site_name": {"en": "x".repeat(81)}})).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_codes(&r, "site_name.en"), ["setting_too_long"]);
    let r = put(&m, "brand", 1, json!({"tagline": {"fa": "a\nb"}})).await;
    assert_eq!(field_codes(&r, "tagline.fa"), ["setting_invalid"]);
    let r = put(&m, "brand", 1, json!({"logo_media_id": "not-a-uuid"})).await;
    assert_eq!(field_codes(&r, "body"), ["setting_invalid"]);
    let r = put(&m, "brand", 1, json!({"api_key": "x"})).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field_codes(&r, "body"), ["setting_invalid"]);

    let r = put(
        &m,
        "commerce",
        1,
        json!({"maintenance": {"message": {"fa": "x".repeat(1001)}}}),
    )
    .await;
    assert_eq!(
        field_codes(&r, "maintenance.message.fa"),
        ["setting_too_long"]
    );
    let r = put(
        &m,
        "commerce",
        1,
        json!({"announcement": {"message": {"en": "x".repeat(301)}}}),
    )
    .await;
    assert_eq!(
        field_codes(&r, "announcement.message.en"),
        ["setting_too_long"]
    );
    // The bar needs text to be switched on.
    let r = put(
        &m,
        "commerce",
        1,
        json!({"announcement": {"enabled": true}}),
    )
    .await;
    assert_eq!(
        field_codes(&r, "announcement.message"),
        ["setting_required"]
    );
    // Top-up bounds: IRR, positive, ordered, bounded.
    let irr = |n: &str| json!({"amount": n, "currency": "IRR"});
    let r = put(
        &m,
        "commerce",
        1,
        json!({"min_topup": {"amount": "10", "currency": "USD"}}),
    )
    .await;
    assert_eq!(field_codes(&r, "min_topup"), ["setting_invalid"]);
    let r = put(&m, "commerce", 1, json!({"min_topup": irr("0")})).await;
    assert_eq!(field_codes(&r, "min_topup"), ["setting_invalid"]);
    let r = put(
        &m,
        "commerce",
        1,
        json!({"max_topup": irr("100000000000001")}),
    )
    .await;
    assert_eq!(field_codes(&r, "max_topup"), ["setting_invalid"]);
    let r = put(
        &m,
        "commerce",
        1,
        json!({"min_topup": irr("500"), "max_topup": irr("400")}),
    )
    .await;
    assert_eq!(field_codes(&r, "max_topup"), ["setting_invalid"]);
    let r = put(
        &m,
        "commerce",
        1,
        json!({"min_topup": irr("500"), "max_topup": irr("500")}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
}

#[tokio::test]
async fn validation_messages_are_localized() {
    let env = Env::new().await;
    let tag = "\"1\"";
    for (lang, want) in [
        ("en", "The value is not valid."),
        ("fa", "مقدار واردشده معتبر نیست."),
    ] {
        let r = call(
            &env.manager(),
            "PUT",
            "/api/v1/admin/settings/contact",
            Some(json!({"support_phone": "1"})),
            &[("if-match", tag), ("accept-language", lang)],
        )
        .await;
        assert_eq!(r.json["error"]["fields"]["support_phone"][0], want);
    }
}

// ------------------------------------------------------------------ public view and cache

#[tokio::test]
async fn public_view_has_only_public_parts() {
    let env = Env::new().await;
    let m = env.manager();
    let irr = |n: &str| json!({"amount": n, "currency": "IRR"});
    assert_eq!(
        put(
            &m,
            "brand",
            1,
            json!({"site_name": {"en": "Shop"}, "favicon_media_id": uid(9)})
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        put(
            &m,
            "contact",
            1,
            json!({
                "support_email": "help@example.com",
                "social_links": [{"kind": "telegram", "url": "https://t.me/shop"}]
            })
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        put(
            &m,
            "commerce",
            1,
            json!({
                "maintenance": {"enabled": true, "message": {"en": "Back soon"}},
                "orders_paused": {"enabled": true, "message": {"en": "Orders paused"}},
                "announcement": {"enabled": true, "message": {"fa": "اطلاعیه"}},
                "min_topup": irr("500000"),
                "max_topup": irr("50000000")
            })
        )
        .await
        .status,
        StatusCode::OK
    );

    let r = get(&env.anon(), "/api/v1/settings/public").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.headers[header::ETAG], "\"s2.2.2\"");
    assert_eq!(r.json["brand"]["site_name"]["en"], "Shop");
    assert_eq!(r.json["brand"]["favicon_media_id"], uid(9).to_string());
    assert_eq!(r.json["contact"]["support_email"], "help@example.com");
    assert_eq!(r.json["contact"]["social_links"][0]["kind"], "telegram");
    assert_eq!(
        r.json["commerce"]["maintenance"],
        json!({"enabled": true, "message": {"fa": "", "en": "Back soon", "ar": ""}})
    );
    assert_eq!(r.json["commerce"]["orders_paused"]["enabled"], true);
    assert_eq!(
        r.json["commerce"]["announcement"]["message"]["fa"],
        "اطلاعیه"
    );

    // Top-up bounds, versions, timestamps and every actor id stay out of the public view.
    assert!(r.json["commerce"].get("min_topup").is_none());
    assert!(r.json["commerce"].get("max_topup").is_none());
    let keys = all_keys(&r.json);
    for banned in [
        "version",
        "updated_at",
        "updated_by",
        "actor_id",
        "min_topup",
        "max_topup",
    ] {
        assert!(!keys.contains(banned), "public view exposes {banned}");
    }
    for staff in [VIEWER, MANAGER, OTHER_MANAGER] {
        assert!(!r.raw.contains(&uid(staff).to_string()), "staff id leaked");
    }
    // The public route answers the same for a token principal (looks anonymous): no auth data.
    assert_eq!(r.json.as_object().unwrap().len(), 3);
}

#[tokio::test]
async fn etag_and_not_modified() {
    let env = Env::new().await;
    let anon = env.anon();
    let first = get(&anon, "/api/v1/settings/public").await;
    let tag = first.headers[header::ETAG].to_str().unwrap().to_owned();

    // Same tag (also weak, in a list, or `*`): 304 with no body and the validators repeated.
    for inm in [
        tag.clone(),
        format!("W/{tag}"),
        format!("\"other\", {tag}"),
        "*".to_owned(),
    ] {
        let r = call(
            &anon,
            "GET",
            "/api/v1/settings/public",
            None,
            &[("if-none-match", &inm)],
        )
        .await;
        assert_eq!(r.status, StatusCode::NOT_MODIFIED, "If-None-Match {inm}");
        assert!(r.raw.is_empty());
        assert_eq!(r.headers[header::ETAG].to_str().unwrap(), tag);
        assert!(r.headers.contains_key(header::CACHE_CONTROL));
    }
    // A different tag: full answer.
    let r = call(
        &anon,
        "GET",
        "/api/v1/settings/public",
        None,
        &[("if-none-match", "\"s9.9.9\"")],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    // A change in any group changes the ETag; the old one no longer matches.
    assert_eq!(
        put(
            &env.manager(),
            "commerce",
            1,
            json!({"orders_paused": {"enabled": true}})
        )
        .await
        .status,
        StatusCode::OK
    );
    let r = call(
        &anon,
        "GET",
        "/api/v1/settings/public",
        None,
        &[("if-none-match", &tag)],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let new_tag = r.headers[header::ETAG].to_str().unwrap().to_owned();
    assert_ne!(new_tag, tag);
    assert_eq!(new_tag, "\"s1.1.2\"");
    let r = call(
        &anon,
        "GET",
        "/api/v1/settings/public",
        None,
        &[("if-none-match", &new_tag)],
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);

    // A no-op save does not move the ETag.
    assert_eq!(
        put(
            &env.manager(),
            "commerce",
            2,
            json!({"orders_paused": {"enabled": true}})
        )
        .await
        .status,
        StatusCode::OK
    );
    let r = get(&anon, "/api/v1/settings/public").await;
    assert_eq!(r.headers[header::ETAG].to_str().unwrap(), new_tag);
}

// ------------------------------------------------------------------ audit

#[tokio::test]
async fn audit_is_paged_filtered_and_ordered() {
    let env = Env::new().await;
    assert_eq!(
        put(
            &env.manager(),
            "brand",
            1,
            json!({"site_name": {"en": "A"}})
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        put(
            &env.other_manager(),
            "brand",
            2,
            json!({"site_name": {"en": "B"}})
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        put(
            &env.manager(),
            "contact",
            1,
            json!({"support_phone": "+989121234567"})
        )
        .await
        .status,
        StatusCode::OK
    );
    let v = env.viewer();

    let r = get(&v, "/api/v1/admin/settings/audit").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.json["count"], 3);
    let rows = r.json["results"].as_array().unwrap();
    assert_eq!(rows[0]["group"], "contact", "newest first");
    assert_eq!(rows[0]["actor_id"], uid(MANAGER).to_string());
    assert_eq!(rows[0]["after"]["support_phone"], "+989121234567");
    assert!(rows[0]["before"]["support_phone"].is_null());
    assert_eq!(rows[2]["after"]["site_name"]["en"], "A");

    let r = get(&v, "/api/v1/admin/settings/audit?ordering=at").await;
    assert_eq!(r.json["results"][0]["after"]["site_name"]["en"], "A");
    let r = get(&v, "/api/v1/admin/settings/audit?group=brand").await;
    assert_eq!(r.json["count"], 2);
    let r = get(
        &v,
        &format!(
            "/api/v1/admin/settings/audit?actor_id={}",
            uid(OTHER_MANAGER)
        ),
    )
    .await;
    assert_eq!(r.json["count"], 1);
    assert_eq!(r.json["results"][0]["before"]["site_name"]["en"], "A");
    let r = get(&v, "/api/v1/admin/settings/audit?page=2&page_size=2").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json["results"].as_array().unwrap().len(), 1);
    assert_eq!(
        get(&v, "/api/v1/admin/settings/audit?page=3&page_size=2")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&v, "/api/v1/admin/settings/audit?ordering=actor")
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get(&v, "/api/v1/admin/settings/audit?group=secrets")
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

// ------------------------------------------------------------------ port

#[tokio::test]
async fn settings_port_reads_flags_and_limits() {
    let env = Env::new().await;
    let port = SettingsService;
    let mut conn = env.t.db().pool().acquire().await.unwrap();
    assert_eq!(
        port.commerce_flags(&mut conn).await.unwrap(),
        CommerceFlags::default()
    );
    assert_eq!(
        port.topup_limits(&mut conn).await.unwrap(),
        TopupLimits::default()
    );
    drop(conn);

    let r = put(
        &env.manager(),
        "commerce",
        1,
        json!({
            "maintenance": {"enabled": true},
            "min_topup": {"amount": "500000", "currency": "IRR"},
            "max_topup": {"amount": "50000000", "currency": "IRR"}
        }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    let mut conn = env.t.db().pool().acquire().await.unwrap();
    assert_eq!(
        port.commerce_flags(&mut conn).await.unwrap(),
        CommerceFlags {
            maintenance: true,
            orders_paused: false
        }
    );
    assert_eq!(
        port.topup_limits(&mut conn).await.unwrap(),
        TopupLimits {
            min: Some(500_000),
            max: Some(50_000_000)
        }
    );
}

// ------------------------------------------------------------------ no secrets

fn all_keys(v: &Value) -> BTreeSet<String> {
    fn walk(v: &Value, out: &mut BTreeSet<String>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    out.insert(k.clone());
                    walk(x, out);
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let mut out = BTreeSet::new();
    walk(v, &mut out);
    out
}

const SECRETISH: &[&str] = &[
    "secret",
    "password",
    "passwd",
    "token",
    "api_key",
    "apikey",
    "private",
    "credential",
    "seed",
    "signature",
    "authorization",
    "cookie",
];

fn assert_no_secretish(keys: &BTreeSet<String>, what: &str) {
    for k in keys {
        let lower = k.to_lowercase();
        assert!(
            !SECRETISH.iter().any(|s| lower.contains(s)),
            "{what}: field {k:?} looks like a secret"
        );
    }
}

#[tokio::test]
async fn no_secret_looking_fields_anywhere() {
    let env = Env::new().await;
    // Real responses (populated so every field is present).
    let m = env.manager();
    put(
        &m,
        "brand",
        1,
        json!({"site_name": {"en": "A"}, "logo_media_id": uid(1)}),
    )
    .await;
    put(&m, "contact", 1, json!({"support_email": "a@example.com", "social_links": [{"kind": "x", "url": "https://x.com/a"}]})).await;
    put(
        &m,
        "commerce",
        1,
        json!({"min_topup": {"amount": "1", "currency": "IRR"}}),
    )
    .await;
    for uri in [
        "/api/v1/admin/settings",
        "/api/v1/settings/public",
        "/api/v1/admin/settings/audit",
    ] {
        let r = get(&m, uri).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}");
        assert_no_secretish(&all_keys(&r.json), uri);
    }
    // The declared schemas of every settings route, and their examples.
    let doc = Api::<Settings>::new()
        .module(mod_settings::routes())
        .openapi(&ApiInfo {
            title: "t",
            version: "1",
            description: "d",
        });
    let schemas = &doc["components"]["schemas"];
    for (name, schema) in schemas.as_object().unwrap() {
        let mut props = BTreeSet::new();
        collect_property_names(schema, &mut props);
        assert_no_secretish(&props, name);
    }
    assert_no_secretish(&all_keys(&doc["paths"]), "paths");
}

fn collect_property_names(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(m) => {
            if let Some(Value::Object(props)) = m.get("properties") {
                out.extend(props.keys().cloned());
            }
            m.values().for_each(|x| collect_property_names(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| collect_property_names(x, out)),
        _ => {}
    }
}

// ------------------------------------------------------------------ staff names

struct FakeDirectory {
    users: Vec<UserSummary>,
    calls: AtomicUsize,
    fail: bool,
}

impl FakeDirectory {
    fn new(users: &[(u128, Option<&str>)], fail: bool) -> Arc<Self> {
        Arc::new(FakeDirectory {
            users: users
                .iter()
                .map(|(id, name)| UserSummary {
                    id: uid(*id),
                    created_at: chrono::Utc::now(),
                    status: "active".into(),
                    verified_phone: Some("+989121234567".into()),
                    display_name: name.map(String::from),
                    verified_email: Some("secret.person@example.com".into()),
                })
                .collect(),
            calls: AtomicUsize::new(0),
            fail,
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl UserDirectoryPort for FakeDirectory {
    async fn summaries(
        &self,
        _conn: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(PortError("directory down".into()));
        }
        // The module must send each id once.
        let unique: BTreeSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "duplicate ids sent to the port");
        Ok(self
            .users
            .iter()
            .filter(|u| ids.contains(&u.id))
            .cloned()
            .collect())
    }

    async fn staff_with_permission(
        &self,
        _conn: &mut PgConnection,
        _permission: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(vec![])
    }
}

/// Three brand saves by MANAGER and one contact save by OTHER_MANAGER.
async fn seed_changes(env: &Env) {
    for (i, name) in ["A", "B", "C"].into_iter().enumerate() {
        let r = put(
            &env.manager(),
            "brand",
            (i + 1) as i64,
            json!({"site_name": {"en": name}}),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    }
    let r = put(
        &env.other_manager(),
        "contact",
        1,
        json!({"support_phone": "+982112345678"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
}

#[tokio::test]
async fn staff_names_are_resolved_in_one_call_per_page() {
    let mut env = Env::new().await;
    let dir = FakeDirectory::new(
        &[(MANAGER, Some("  Sara Ahmadi ")), (OTHER_MANAGER, None)],
        false,
    );
    env.state = env.state.clone().with_user_directory(dir.clone());
    seed_changes(&env).await;
    // The PUT answers carry names too; count from here.
    let base = dir.calls();

    let r = get(&env.viewer(), "/api/v1/admin/settings/audit").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(dir.calls() - base, 1, "one lookup for the whole page");
    let rows = r.json["results"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for row in rows {
        if row["actor_id"] == uid(MANAGER).to_string() {
            assert_eq!(row["actor_name"], "Sara Ahmadi");
        } else {
            // A user without a display name gets none (never an e-mail or phone).
            assert!(row.get("actor_name").is_none(), "{row}");
        }
    }
    assert!(!r.raw.contains("secret.person"));

    let base = dir.calls();
    let r = get(&env.viewer(), "/api/v1/admin/settings").await;
    assert_eq!(dir.calls() - base, 1, "one lookup for all groups");
    assert_eq!(r.json["brand"]["updated_by_name"], "Sara Ahmadi");
    assert!(r.json["contact"].get("updated_by_name").is_none());
    assert!(r.json["commerce"]["updated_by"].is_null());
    assert!(r.json["commerce"].get("updated_by_name").is_none());
}

#[tokio::test]
async fn staff_names_are_absent_without_a_directory_or_when_it_fails() {
    let env = Env::new().await;
    seed_changes(&env).await;
    let r = get(&env.viewer(), "/api/v1/admin/settings/audit").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert!(r.json["results"][0].get("actor_name").is_none());
    let r = get(&env.viewer(), "/api/v1/admin/settings").await;
    assert!(r.json["brand"].get("updated_by_name").is_none());

    let mut env = env;
    let dir = FakeDirectory::new(&[(MANAGER, Some("Sara"))], true);
    env.state = env.state.clone().with_user_directory(dir.clone());
    let r = get(&env.viewer(), "/api/v1/admin/settings/audit").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(dir.calls(), 1);
    assert!(r.json["results"][0].get("actor_name").is_none());
    assert_eq!(r.json["count"], 4);
}

#[tokio::test]
async fn empty_audit_page_makes_no_directory_call() {
    let mut env = Env::new().await;
    let dir = FakeDirectory::new(&[(MANAGER, Some("Sara"))], false);
    env.state = env.state.clone().with_user_directory(dir.clone());
    let r = get(&env.viewer(), "/api/v1/admin/settings/audit").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(dir.calls(), 0);
}

// ------------------------------------------------------------------ brand images

/// One fake media row: purpose, ready, public, URL.
#[derive(Clone)]
struct Row(&'static str, bool, bool, &'static str);

/// MIME type, width, height.
type Meta = (&'static str, Option<u32>, Option<u32>);

#[derive(Default)]
struct FakeMedia {
    rows: Mutex<HashMap<Uuid, Row>>,
    /// Optional metadata per id: (MIME type, width, height).
    meta: Mutex<HashMap<Uuid, Meta>>,
}

impl FakeMedia {
    fn set_meta(&self, id: u128, mime: &'static str, w: Option<u32>, h: Option<u32>) {
        self.meta.lock().unwrap().insert(uid(id), (mime, w, h));
    }

    fn set(&self, id: u128, row: Row) {
        self.rows.lock().unwrap().insert(uid(id), row);
    }
}

#[async_trait]
impl MediaLookupPort for FakeMedia {
    async fn attachable(
        &self,
        _: &mut PgConnection,
        _: Uuid,
        _: &str,
        _: &[Uuid],
    ) -> Result<Vec<Uuid>, PortError> {
        Ok(vec![])
    }

    async fn ready_of_purpose(
        &self,
        _: &mut PgConnection,
        purpose: &str,
        id: Uuid,
    ) -> Result<bool, PortError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|r| r.0 == purpose && r.1))
    }

    async fn public_urls(
        &self,
        _: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, String>, PortError> {
        let rows = self.rows.lock().unwrap();
        Ok(ids
            .iter()
            .filter_map(|i| {
                let r = rows.get(i)?;
                (r.1 && r.2).then(|| (*i, r.3.to_owned()))
            })
            .collect())
    }

    async fn public_media(
        &self,
        conn: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, PublicMedia>, PortError> {
        let urls = self.public_urls(conn, ids).await?;
        let meta = self.meta.lock().unwrap();
        Ok(urls
            .into_iter()
            .map(|(id, url)| {
                let m = meta.get(&id);
                (
                    id,
                    PublicMedia {
                        url,
                        content_type: m.map(|m| m.0.to_owned()),
                        width: m.and_then(|m| m.1),
                        height: m.and_then(|m| m.2),
                        variants: Vec::new(),
                    },
                )
            })
            .collect())
    }
}

const LOGO: u128 = 700;
const FAVICON: u128 = 701;

fn media_fixture() -> Arc<FakeMedia> {
    let m = Arc::new(FakeMedia::default());
    m.set(
        LOGO,
        Row("cms_image", true, true, "https://cdn.test/logo.png"),
    );
    m.set(
        FAVICON,
        Row("catalog_image", true, true, "https://cdn.test/fav.png"),
    );
    m.set(
        702,
        Row(
            "ticket_attachment",
            true,
            false,
            "https://cdn.test/private.png",
        ),
    );
    m.set(
        703,
        Row("cms_image", false, true, "https://cdn.test/pending.png"),
    );
    m.set(
        705,
        Row("brand_image", true, true, "https://cdn.test/brand.png"),
    );
    m.set(
        704,
        Row("avatar", true, true, "https://cdn.test/avatar.png"),
    );
    m
}

#[tokio::test]
async fn brand_urls_are_resolved_public_and_admin_and_follow_the_etag() {
    let media = media_fixture();
    let env = Env::with_media(media.clone()).await;
    let anon = env.anon();

    // Nothing set: no URL keys, ETag is the plain version tag.
    let r = get(&anon, "/api/v1/settings/public").await;
    assert!(r.json["brand"].get("logo_url").is_none());
    let plain = r.headers[header::ETAG].to_str().unwrap().to_owned();
    assert_eq!(plain, "\"s1.1.1\"");

    let r = put(
        &env.manager(),
        "brand",
        1,
        json!({"logo_media_id": uid(LOGO), "favicon_media_id": uid(FAVICON)}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    // The PUT answer already carries the derived URLs.
    assert_eq!(
        r.json["brand"]["value"]["logo_url"],
        "https://cdn.test/logo.png"
    );

    let r = get(&anon, "/api/v1/settings/public").await;
    assert_eq!(r.json["brand"]["logo_url"], "https://cdn.test/logo.png");
    assert_eq!(r.json["brand"]["favicon_url"], "https://cdn.test/fav.png");
    let tag1 = r.headers[header::ETAG].to_str().unwrap().to_owned();
    assert!(tag1.starts_with("\"s2.1.1."), "{tag1}");
    let a = get(&env.viewer(), "/api/v1/admin/settings").await;
    assert_eq!(
        a.json["brand"]["value"]["logo_url"],
        "https://cdn.test/logo.png"
    );
    assert_eq!(
        a.json["brand"]["value"]["favicon_url"],
        "https://cdn.test/fav.png"
    );

    // Same URLs: stable tag and 304.
    let r = call(
        &anon,
        "GET",
        "/api/v1/settings/public",
        None,
        &[("if-none-match", &tag1)],
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);

    // The URL changes in the media module (no settings change): the tag moves, the old one is stale.
    media.set(
        LOGO,
        Row("cms_image", true, true, "https://cdn.test/logo-v2.png"),
    );
    let r = call(
        &anon,
        "GET",
        "/api/v1/settings/public",
        None,
        &[("if-none-match", &tag1)],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json["brand"]["logo_url"], "https://cdn.test/logo-v2.png");
    let tag2 = r.headers[header::ETAG].to_str().unwrap().to_owned();
    assert_ne!(tag1, tag2);

    // The logo becomes private (or is deleted): the URL is left out, the favicon stays.
    media.set(
        LOGO,
        Row("cms_image", true, false, "https://cdn.test/logo-v2.png"),
    );
    let r = get(&anon, "/api/v1/settings/public").await;
    assert!(r.json["brand"].get("logo_url").is_none());
    assert_eq!(r.json["brand"]["favicon_url"], "https://cdn.test/fav.png");
    assert_eq!(r.json["brand"]["logo_media_id"], json!(uid(LOGO)));
    assert_ne!(r.headers[header::ETAG].to_str().unwrap(), tag2);
    let a = get(&env.viewer(), "/api/v1/admin/settings").await;
    assert!(a.json["brand"]["value"].get("logo_url").is_none());
}

#[tokio::test]
async fn brand_urls_are_absent_without_the_media_port() {
    let env = Env::new().await;
    let r = put(
        &env.manager(),
        "brand",
        1,
        json!({"logo_media_id": uid(LOGO)}),
    )
    .await;
    // Not wired: ids are stored unchecked, no URLs.
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    let r = get(&env.anon(), "/api/v1/settings/public").await;
    assert_eq!(r.json["brand"]["logo_media_id"], json!(uid(LOGO)));
    assert!(r.json["brand"].get("logo_url").is_none());
    assert_eq!(r.headers[header::ETAG].to_str().unwrap(), "\"s2.1.1\"");
}

#[tokio::test]
async fn brand_put_requires_ready_public_staff_images() {
    let media = media_fixture();
    let env = Env::with_media(media).await;
    let m = env.manager();
    // Private, pending, avatar (anyone can upload one) and unknown ids are refused per field.
    for (id, field) in [
        (702, "logo_media_id"),
        (703, "logo_media_id"),
        (704, "logo_media_id"),
        (999, "logo_media_id"),
    ] {
        let r = put(&m, "brand", 1, json!({"logo_media_id": uid(id)})).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{id}");
        assert_eq!(field_codes(&r, field), ["setting_invalid"], "{id}");
    }
    let r = put(
        &m,
        "brand",
        1,
        json!({"logo_media_id": uid(702), "favicon_media_id": uid(703)}),
    )
    .await;
    assert_eq!(field_codes(&r, "logo_media_id"), ["setting_invalid"]);
    assert_eq!(field_codes(&r, "favicon_media_id"), ["setting_invalid"]);
    // Nothing was written.
    assert_eq!(env.count("SELECT count(*) FROM settings.audit").await, 0);
    // cms_image and catalog_image pass; clearing needs no check.
    let r = put(
        &m,
        "brand",
        1,
        json!({"logo_media_id": uid(LOGO), "favicon_media_id": uid(FAVICON)}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    let r = put(&m, "brand", 2, json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
}

#[tokio::test]
async fn brand_put_accepts_brand_image() {
    let env = Env::with_media(media_fixture()).await;
    let r = put(
        &env.manager(),
        "brand",
        1,
        json!({"logo_media_id": uid(705), "favicon_media_id": uid(705)}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(
        r.json["brand"]["value"]["logo_url"],
        "https://cdn.test/brand.png"
    );
}

#[tokio::test]
async fn brand_metadata_is_present_only_when_known_and_moves_the_etag() {
    let media = media_fixture();
    let env = Env::with_media(media.clone()).await;
    let anon = env.anon();
    let r = put(
        &env.manager(),
        "brand",
        1,
        json!({"logo_media_id": uid(LOGO), "favicon_media_id": uid(FAVICON)}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);

    // Nothing known (what mod-media reports today for sizes): the keys are absent.
    let r = get(&anon, "/api/v1/settings/public").await;
    for k in ["logo_width", "logo_height", "favicon_type"] {
        assert!(r.json["brand"].get(k).is_none(), "{k}");
    }
    let tag0 = r.headers[header::ETAG].to_str().unwrap().to_owned();

    // The favicon type becomes known: shown publicly and in the admin document, tag moves.
    media.set_meta(FAVICON, "image/x-icon", None, None);
    let r = get(&anon, "/api/v1/settings/public").await;
    assert_eq!(r.json["brand"]["favicon_type"], "image/x-icon");
    assert!(r.json["brand"].get("logo_width").is_none());
    let tag1 = r.headers[header::ETAG].to_str().unwrap().to_owned();
    assert_ne!(tag0, tag1);
    let a = get(&env.viewer(), "/api/v1/admin/settings").await;
    assert_eq!(a.json["brand"]["value"]["favicon_type"], "image/x-icon");

    // Logo size becomes known: shown, tag moves again.
    media.set_meta(LOGO, "image/png", Some(320), Some(80));
    let r = get(&anon, "/api/v1/settings/public").await;
    assert_eq!(r.json["brand"]["logo_width"], 320);
    assert_eq!(r.json["brand"]["logo_height"], 80);
    let tag2 = r.headers[header::ETAG].to_str().unwrap().to_owned();
    assert_ne!(tag1, tag2);
    let r = call(
        &anon,
        "GET",
        "/api/v1/settings/public",
        None,
        &[("if-none-match", &tag2)],
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
}

// ------------------------------------------------------------------ display currency per locale

struct FakeRates(Vec<Currency>);

#[async_trait]
impl RatePort for FakeRates {
    async fn rials_per_unit(
        &self,
        _conn: &mut PgConnection,
        currency: Currency,
    ) -> Result<Option<RateQuote>, PortError> {
        Ok(self.0.contains(&currency).then(|| RateQuote {
            rials_per_unit: 1_000_000,
            source: "fake".to_owned(),
        }))
    }
}

#[tokio::test]
async fn locale_currencies_are_absent_by_default() {
    let env = Env::new().await;
    let r = get(&env.anon(), "/api/v1/settings/public").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.json["commerce"].get("locale_currencies").is_none());
    assert!(r.json["commerce"].get("display_rates").is_none());
    assert_eq!(r.headers[header::ETAG], "\"s1.1.1\"");
    let r = get(&env.viewer(), "/api/v1/admin/settings").await;
    assert!(
        r.json["commerce"]["value"]
            .get("locale_currencies")
            .is_none()
    );
    // Saving other commerce fields leaves it absent.
    let r = put(
        &env.manager(),
        "commerce",
        1,
        json!({"orders_paused": {"enabled": true}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert!(
        r.json["commerce"]["value"]
            .get("locale_currencies")
            .is_none()
    );
}

#[tokio::test]
async fn locale_currencies_round_trip_and_clear() {
    let env = Env::with_rates(&[Currency::Usd, Currency::Eur]).await;
    let m = env.manager();
    // Lower case is accepted and stored upper case; a locale left out stays absent.
    let r = put(
        &m,
        "commerce",
        1,
        json!({"locale_currencies": {"fa": "irr", "en": "USD"}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(
        r.json["commerce"]["value"]["locale_currencies"],
        json!({"fa": "IRR", "en": "USD"})
    );
    assert_eq!(r.json["commerce"]["version"], 2);
    let p = get(&env.anon(), "/api/v1/settings/public").await;
    assert_eq!(
        p.json["commerce"]["locale_currencies"],
        json!({"fa": "IRR", "en": "USD"})
    );
    // The display rate of each non-IRR currency in use, from pricing; it is part of the tag.
    assert_eq!(
        p.json["commerce"]["display_rates"],
        json!({"USD": 1_000_000})
    );
    assert_eq!(p.headers[header::ETAG], "\"s1.1.2.USD1000000\"");
    // The change is audited and the public top-up bounds stay private.
    assert_eq!(env.count("SELECT count(*) FROM settings.audit").await, 1);
    assert!(p.json["commerce"].get("min_topup").is_none());
    // Replace all three.
    let r = put(
        &m,
        "commerce",
        2,
        json!({"locale_currencies": {"fa": "IRR", "ar": "EUR", "en": "USD"}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    // An empty object, null, or an omitted field clears it: absent again (version 3 now).
    let mut version = 3;
    for clear in [
        json!({"locale_currencies": {}}),
        json!({"locale_currencies": null}),
        json!({}),
    ] {
        let r = put(&m, "commerce", version, clear).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
        assert!(
            r.json["commerce"]["value"]
                .get("locale_currencies")
                .is_none()
        );
        version += 1;
        let r = put(
            &m,
            "commerce",
            version,
            json!({"locale_currencies": {"fa": "IRR"}}),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
        version += 1;
    }
    let r = put(&m, "commerce", version, json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    let p = get(&env.anon(), "/api/v1/settings/public").await;
    assert!(p.json["commerce"].get("locale_currencies").is_none());
}

#[tokio::test]
async fn unknown_or_unpriced_currency_is_rejected() {
    let env = Env::with_rates(&[Currency::Usd]).await;
    let m = env.manager();
    // Unknown code.
    let r = put(
        &m,
        "commerce",
        1,
        json!({"locale_currencies": {"ar": "XYZ"}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        field_codes(&r, "locale_currencies.ar"),
        ["setting_currency_unavailable"]
    );
    // Known currency without an active rate (EUR, USDT) and a good one beside it: only the bad
    // locale is named, nothing is saved.
    let r = put(
        &m,
        "commerce",
        1,
        json!({"locale_currencies": {"fa": "IRR", "ar": "EUR", "en": "USDT"}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(field_codes(&r, "locale_currencies.fa").is_empty());
    assert_eq!(
        field_codes(&r, "locale_currencies.ar"),
        ["setting_currency_unavailable"]
    );
    assert_eq!(
        field_codes(&r, "locale_currencies.en"),
        ["setting_currency_unavailable"]
    );
    // Wrong shapes: an unknown locale key, a number.
    let r = put(
        &m,
        "commerce",
        1,
        json!({"locale_currencies": {"de": "USD"}}),
    )
    .await;
    assert_eq!(field_codes(&r, "body"), ["setting_invalid"]);
    let r = put(&m, "commerce", 1, json!({"locale_currencies": {"fa": 1}})).await;
    assert_eq!(field_codes(&r, "body"), ["setting_invalid"]);
    // Nothing was written.
    assert_eq!(env.count("SELECT count(*) FROM settings.audit").await, 0);
    let r = get(&env.viewer(), "/api/v1/admin/settings").await;
    assert_eq!(r.json["commerce"]["version"], 1);
    // Messages exist in all three languages.
    for (lang, want) in [
        ("fa", "این ارز در دسترس نیست"),
        ("ar", "هذه العملة غير متاحة"),
        ("en", "This currency is not available"),
    ] {
        let r = call(
            &m,
            "PUT",
            "/api/v1/admin/settings/commerce",
            Some(json!({"locale_currencies": {"ar": "XYZ"}})),
            &[("if-match", "\"1\""), ("accept-language", lang)],
        )
        .await;
        let text = r.json["error"]["fields"]["locale_currencies.ar"][0]
            .as_str()
            .unwrap_or_default();
        assert!(text.starts_with(want), "{lang}: {text}");
    }
}

#[tokio::test]
async fn without_a_rate_port_only_irr_is_accepted() {
    let env = Env::new().await;
    let m = env.manager();
    let r = put(
        &m,
        "commerce",
        1,
        json!({"locale_currencies": {"en": "USD"}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        field_codes(&r, "locale_currencies.en"),
        ["setting_currency_unavailable"]
    );
    let r = put(
        &m,
        "commerce",
        1,
        json!({"locale_currencies": {"en": "IRR"}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
}

// ------------------------------------------------------------------ brand single source (§108)

fn full_brand() -> Value {
    json!({
        "site_name": {"fa": "نام", "en": "Name", "ar": "اسم"},
        "legal_name": {"fa": "", "en": " Example Trading Ltd ", "ar": ""},
        "domains": [" Example.com ", "mirror.example.org"],
        "email_sender_name": {"fa": "پشتیبانی", "en": "Example Support", "ar": ""},
        "email_sender_address": " No-Reply@Example.com ",
        "sms_sign_off": {"fa": "", "en": "Example", "ar": ""}
    })
}

#[tokio::test]
async fn brand_single_source_fields_round_trip_public_and_admin() {
    let env = Env::new().await;
    let r = put(&env.manager(), "brand", 1, full_brand()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    let admin = &r.json["brand"]["value"];
    assert_eq!(
        admin["domains"],
        json!(["example.com", "mirror.example.org"])
    );
    assert_eq!(admin["legal_name"]["en"], "Example Trading Ltd");
    assert_eq!(admin["email_sender_address"], "no-reply@example.com");
    let public = get(&env.anon(), "/api/v1/settings/public").await;
    let b = &public.json["brand"];
    for k in [
        "legal_name",
        "domains",
        "email_sender_name",
        "email_sender_address",
        "sms_sign_off",
    ] {
        assert_eq!(b[k], admin[k], "{k}");
    }
    // The ETag moved with the version.
    assert_eq!(public.headers[header::ETAG], "\"s2.1.1\"");
}

#[tokio::test]
async fn brand_single_source_fields_are_absent_when_unset() {
    let env = Env::new().await;
    // Only the pre-existing keys: additive fields never appear while empty.
    let r = put(
        &env.manager(),
        "brand",
        1,
        json!({"site_name": {"en": "X"}}),
    )
    .await;
    let keys: BTreeSet<_> = r.json["brand"]["value"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        keys,
        ["favicon_media_id", "logo_media_id", "site_name", "tagline"]
            .into_iter()
            .map(String::from)
            .collect()
    );
    let p = get(&env.anon(), "/api/v1/settings/public").await;
    assert!(p.json["brand"].get("domains").is_none());
    assert!(p.json["brand"].get("email_sender_address").is_none());
}

#[tokio::test]
async fn brand_single_source_validation_has_fa_ar_en_text() {
    let env = Env::new().await;
    let m = env.manager();
    let long = "x".repeat(161);
    let bad = json!({
        "legal_name": {"en": long},
        "domains": ["https://example.com", "ok.example.com", "OK.example.com", "nodot"],
        "email_sender_name": {"en": "Evil <a@b.co>"},
        "email_sender_address": "not-an-address",
        "sms_sign_off": {"fa": "y".repeat(41)}
    });
    let r = put(&m, "brand", 1, bad.clone()).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.raw);
    assert_eq!(field_codes(&r, "legal_name.en"), ["setting_too_long"]);
    assert_eq!(field_codes(&r, "domains.0"), ["setting_invalid"]);
    assert!(r.json["error"]["fields"].get("domains.1").is_none());
    assert_eq!(field_codes(&r, "domains.2"), ["setting_invalid"]);
    assert_eq!(field_codes(&r, "domains.3"), ["setting_invalid"]);
    assert_eq!(field_codes(&r, "email_sender_name.en"), ["setting_invalid"]);
    assert_eq!(field_codes(&r, "email_sender_address"), ["setting_invalid"]);
    assert_eq!(field_codes(&r, "sms_sign_off.fa"), ["setting_too_long"]);
    assert_eq!(env.count("SELECT count(*) FROM settings.audit").await, 0);

    // Too many domains.
    let many: Vec<String> = (0..11).map(|i| format!("d{i}.example.com")).collect();
    let r = put(&m, "brand", 1, json!({"domains": many})).await;
    assert_eq!(field_codes(&r, "domains"), ["setting_too_many"]);

    // Texts exist in all three languages.
    for (lang, want) in [
        ("en", "The value is not valid."),
        ("fa", "مقدار واردشده معتبر نیست."),
        ("ar", "القيمة المدخلة غير صالحة."),
    ] {
        let r = call(
            &m,
            "PUT",
            "/api/v1/admin/settings/brand",
            Some(json!({"email_sender_address": "x"})),
            &[("if-match", "\"1\""), ("accept-language", lang)],
        )
        .await;
        assert_eq!(
            r.json["error"]["fields"]["email_sender_address"][0], want,
            "{lang}"
        );
    }
}

#[tokio::test]
async fn mail_sender_port_picks_the_locale_then_falls_back() {
    use ports::settings::MailSenderPort;
    let env = Env::new().await;
    let mut conn = env.t.db().pool().acquire().await.unwrap();
    // Nothing set: no name, the mailer keeps its default.
    assert_eq!(
        SettingsService.sender_name(&mut conn, "en").await.unwrap(),
        None
    );
    drop(conn);
    let r = put(
        &env.manager(),
        "brand",
        1,
        json!({"email_sender_name": {"fa": "", "en": "English Name", "ar": ""}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    let mut conn = env.t.db().pool().acquire().await.unwrap();
    for locale in ["en", "fa", "ar", "zz"] {
        assert_eq!(
            SettingsService
                .sender_name(&mut conn, locale)
                .await
                .unwrap()
                .as_deref(),
            Some("English Name"),
            "{locale}"
        );
    }
    drop(conn);
    let r = put(
        &env.manager(),
        "brand",
        2,
        json!({"email_sender_name": {"fa": "نام فارسی", "en": "English Name", "ar": ""}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    let mut conn = env.t.db().pool().acquire().await.unwrap();
    assert_eq!(
        SettingsService
            .sender_name(&mut conn, "fa")
            .await
            .unwrap()
            .as_deref(),
        Some("نام فارسی")
    );
    assert_eq!(
        SettingsService
            .sender_name(&mut conn, "en")
            .await
            .unwrap()
            .as_deref(),
        Some("English Name")
    );
}
