//! Message templates: overrides, validation, versions and their history.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

#[path = "support/catalog.rs"]
mod shop;

use std::collections::BTreeSet;

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::Response,
};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::{Uuid, testing::TestDb};
use mod_notify::{AUTH_OTP, Channel, Notify, Overrides, render_otp_with};
use serde_json::{Value, json};
use shop::{CATALOG, INVENTORY_LOW_STOCK};
use tower::ServiceExt;

const VIEWER: u128 = 100;
const MANAGER: u128 = 101;
const OTHER: u128 = 102;
const CUSTOMER: u128 = 1;

const OTP_EN: &str = "/api/v1/admin/notification-templates/auth.otp/email/en";
const OTP_FA: &str = "/api/v1/admin/notification-templates/auth.otp/email/fa";
const LOW: &str = "/api/v1/admin/notification-templates/inventory.low_stock/telegram/fa";

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

struct Env {
    t: TestDb,
    state: Notify,
}

impl Env {
    async fn new() -> Env {
        kit_http::i18n::register(mod_notify::MESSAGES);
        let t = TestDb::new(&[&mod_notify::MIGRATIONS]).await;
        kit_jobs::migrate(t.db().pool()).await.expect("kit_jobs");
        let state = Notify::new(t.db().clone(), &CATALOG);
        Env { t, state }
    }

    fn as_user(&self, user: Option<u128>, perms: &[&str]) -> Router {
        self.as_user_on(self.state.clone(), user, perms)
    }

    fn as_user_on(&self, state: Notify, user: Option<u128>, perms: &[&str]) -> Router {
        let principal = Principal {
            user_id: user.map(|u| uid(u).to_string()),
            permissions: perms
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>(),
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

    fn viewer_on(&self, state: Notify) -> Router {
        self.as_user_on(state, Some(VIEWER), &["notifications.templates.view"])
    }

    fn viewer(&self) -> Router {
        self.as_user(Some(VIEWER), &["notifications.templates.view"])
    }

    fn manager(&self) -> Router {
        self.as_user(
            Some(MANAGER),
            &[
                "notifications.templates.view",
                "notifications.templates.manage",
            ],
        )
    }

    fn other_manager(&self) -> Router {
        self.as_user(
            Some(OTHER),
            &[
                "notifications.templates.view",
                "notifications.templates.manage",
            ],
        )
    }

    fn writer_only(&self) -> Router {
        self.as_user(Some(MANAGER), &["notifications.templates.manage"])
    }

    async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql)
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
    Reply {
        status,
        json: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        headers,
        raw: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

async fn get(app: &Router, uri: &str) -> Reply {
    call(app, "GET", uri, None, &[("accept-language", "en")]).await
}

async fn put_raw(app: &Router, uri: &str, if_match: Option<&str>, body: Value) -> Reply {
    let mut h = vec![("accept-language", "en")];
    if let Some(m) = if_match {
        h.push(("if-match", m));
    }
    call(app, "PUT", uri, Some(body), &h).await
}

async fn put(app: &Router, uri: &str, version: i64, body: Value) -> Reply {
    put_raw(app, uri, Some(&format!("\"{version}\"")), body).await
}

async fn delete(app: &Router, uri: &str, if_match: Option<&str>) -> Reply {
    let mut h = vec![("accept-language", "en")];
    if let Some(m) = if_match {
        h.push(("if-match", m));
    }
    call(app, "DELETE", uri, None, &h).await
}

fn field_codes(r: &Reply, field: &str) -> Vec<&'static str> {
    r.json["error"]["fields"][field]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|text| {
                    mod_notify::MESSAGES
                        .iter()
                        .find(|m| m.en == text)
                        .map_or("?", |m| m.code)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn raw_field(r: &Reply, field: &str) -> Vec<String> {
    r.json["error"]["fields"][field]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn good_otp() -> Value {
    json!({"subject": "{{brand}}: your code", "body": "{{code}} is your {{brand}} code ({{valid_minutes}} min)."})
}

// ------------------------------------------------------------------ catalog and access

#[tokio::test]
async fn catalog_lists_defaults_with_variables_and_version_zero() {
    let env = Env::new().await;
    let r = get(&env.viewer(), "/api/v1/admin/notification-templates").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.json["count"], 41);
    let all = r.json["results"].as_array().unwrap();
    let otp = all
        .iter()
        .find(|e| e["event"] == "auth.otp" && e["locale"] == "en")
        .unwrap();
    assert_eq!(otp["channel"], "email");
    assert_eq!(otp["version"], 0);
    assert!(otp["override"].is_null());
    assert_eq!(otp["has_subject"], true);
    assert_eq!(otp["max_body_length"], 5000);
    assert_eq!(otp["default"]["subject"], "{{brand}} sign-in code");
    assert!(
        otp["default"]["body"]
            .as_str()
            .unwrap()
            .contains("{{code}}")
    );
    let code = otp["variables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "code")
        .unwrap();
    assert_eq!(code["required"], true);
    assert_eq!(code["allowed_in_subject"], false);
    let low = all
        .iter()
        .find(|e| e["event"] == "inventory.low_stock")
        .unwrap();
    assert_eq!(low["channel"], "telegram");
    assert!(low["default"]["subject"].is_null());
    assert_eq!(low["max_body_length"], 4000);
    // Single read: ETag is the version.
    let one = get(&env.viewer(), OTP_EN).await;
    assert_eq!(one.status, StatusCode::OK);
    assert_eq!(one.headers[header::ETAG], "\"0\"");
    assert_eq!(one.json["event"], "auth.otp");
}

#[tokio::test]
async fn unknown_catalog_keys_are_404() {
    let env = Env::new().await;
    for uri in [
        "/api/v1/admin/notification-templates/auth.otp/email/ar",
        "/api/v1/admin/notification-templates/auth.otp/telegram/fa",
        "/api/v1/admin/notification-templates/auth.otp/sms/fa",
        "/api/v1/admin/notification-templates/nope/email/fa",
    ] {
        assert_eq!(
            get(&env.viewer(), uri).await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
        assert_eq!(
            put(&env.manager(), uri, 0, good_otp()).await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
        assert_eq!(
            delete(&env.manager(), uri, Some("\"0\"")).await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn permissions_are_independent() {
    let env = Env::new().await;
    let preview = format!("{OTP_EN}/preview");
    let list = "/api/v1/admin/notification-templates";
    let audit = "/api/v1/admin/notification-templates/audit";
    // Anonymous: 401 everywhere.
    let anon = env.as_user(None, &[]);
    for uri in [list, audit, OTP_EN] {
        assert_eq!(
            get(&anon, uri).await.status,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
    }
    assert_eq!(
        put(&anon, OTP_EN, 0, good_otp()).await.status,
        StatusCode::UNAUTHORIZED
    );
    // A signed-in customer: 403.
    let customer = env.as_user(Some(CUSTOMER), &[]);
    for uri in [list, audit, OTP_EN] {
        assert_eq!(
            get(&customer, uri).await.status,
            StatusCode::FORBIDDEN,
            "{uri}"
        );
    }
    // `.view` reads and previews but cannot change.
    for uri in [list, audit, OTP_EN] {
        assert_eq!(
            get(&env.viewer(), uri).await.status,
            StatusCode::OK,
            "{uri}"
        );
    }
    assert_eq!(
        call(&env.viewer(), "POST", &preview, Some(good_otp()), &[])
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        put(&env.viewer(), OTP_EN, 0, good_otp()).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        delete(&env.viewer(), OTP_EN, Some("\"1\"")).await.status,
        StatusCode::FORBIDDEN
    );
    // `.manage` alone changes but does not read.
    assert_eq!(
        get(&env.writer_only(), OTP_EN).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&env.writer_only(), audit).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        put(&env.writer_only(), OTP_EN, 0, good_otp()).await.status,
        StatusCode::OK
    );
}

// ------------------------------------------------------------------ save, If-Match, delete

#[tokio::test]
async fn create_via_zero_then_update_audit_and_events() {
    let env = Env::new().await;
    let r = put(&env.manager(), OTP_EN, 0, good_otp()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.headers[header::ETAG], "\"1\"");
    assert_eq!(r.json["version"], 1);
    assert_eq!(r.json["override"]["body"], good_otp()["body"]);
    assert_eq!(r.json["override"]["enabled"], true);
    assert_eq!(r.json["override"]["updated_by"], uid(MANAGER).to_string());
    // The default stays visible next to the override.
    assert_eq!(r.json["default"]["subject"], "{{brand}} sign-in code");

    let g = get(&env.viewer(), OTP_EN).await;
    assert_eq!(g.json["version"], 1);
    assert_eq!(g.json["override"]["subject"], "{{brand}}: your code");

    let mut body = good_otp();
    body["body"] = json!("Your {{brand}} code: {{code}}");
    let r = put(&env.other_manager(), OTP_EN, 1, body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.json["version"], 2);
    assert_eq!(r.json["override"]["updated_by"], uid(OTHER).to_string());

    // Audit: a create then an update with before and after; outbox events carry keys only.
    assert_eq!(env.count("SELECT count(*) FROM notify.audit").await, 2);
    let a = get(&env.viewer(), "/api/v1/admin/notification-templates/audit").await;
    assert_eq!(a.json["count"], 2);
    let newest = &a.json["results"][0];
    assert_eq!(newest["action"], "update");
    assert_eq!(newest["actor_id"], uid(OTHER).to_string());
    assert_eq!(newest["before"]["body"], good_otp()["body"]);
    assert_eq!(newest["after"]["body"], "Your {{brand}} code: {{code}}");
    assert_eq!(newest["version"], 2);
    let oldest = &a.json["results"][1];
    assert_eq!(oldest["action"], "create");
    assert!(oldest["before"].is_null());
    let events: Vec<(Value,)> = sqlx::query_as("SELECT payload FROM kit_jobs.jobs WHERE kind = 'notify.template_changed' ORDER BY created_at")
        .fetch_all(env.t.db().pool())
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0].0,
        json!({"event": "auth.otp", "channel": "email", "locale": "en", "action": "create"})
    );
    assert!(!events[1].0.to_string().contains("code"));
}

#[tokio::test]
async fn if_match_rules() {
    let env = Env::new().await;
    // Missing header: 428, nothing written.
    let r = put_raw(&env.manager(), OTP_EN, None, good_otp()).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(
        delete(&env.manager(), OTP_EN, None).await.status,
        StatusCode::PRECONDITION_REQUIRED
    );
    // No override yet: only "0" creates.
    for bad in ["\"1\"", "\"7\"", "*", "junk", "\"-1\""] {
        let r = put_raw(&env.manager(), OTP_EN, Some(bad), good_otp()).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{bad}");
    }
    assert_eq!(env.count("SELECT count(*) FROM notify.templates").await, 0);
    // Weak and unquoted forms of 0 are accepted.
    assert_eq!(
        put_raw(&env.manager(), OTP_EN, Some("W/\"0\""), good_otp())
            .await
            .status,
        StatusCode::OK
    );
    // Now "0" and stale versions fail, the current one works.
    assert_eq!(
        put(&env.manager(), OTP_EN, 0, good_otp()).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        put(&env.manager(), OTP_EN, 2, good_otp()).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        put_raw(&env.manager(), OTP_EN, Some("*"), good_otp())
            .await
            .status,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        delete(&env.manager(), OTP_EN, Some("\"0\"")).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        delete(&env.manager(), OTP_EN, Some("\"9\"")).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    // Validation comes before the version check but after the header presence check.
    let r = put(
        &env.manager(),
        OTP_EN,
        9,
        json!({"subject": "s", "body": "no code"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    // An identical document is a no-op: same version, no new audit row.
    let before = env.count("SELECT count(*) FROM notify.audit").await;
    let r = put(&env.manager(), OTP_EN, 1, good_otp()).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json["version"], 1);
    assert_eq!(env.count("SELECT count(*) FROM notify.audit").await, before);
}

#[tokio::test]
async fn delete_restores_default_audits_and_versions_never_repeat() {
    let env = Env::new().await;
    assert_eq!(
        put(
            &env.manager(),
            LOW,
            0,
            json!({"body": "low {{variant_id}} {{available}}"})
        )
        .await
        .status,
        StatusCode::OK
    );
    let r = delete(&env.manager(), LOW, Some("\"1\"")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.json["version"], 0);
    assert!(r.json["override"].is_null());
    assert!(
        r.json["default"]["body"]
            .as_str()
            .unwrap()
            .contains("موجودی کم")
    );
    assert_eq!(env.count("SELECT count(*) FROM notify.templates").await, 0);
    let (action, before, after, version): (String, Option<Value>, Option<Value>, i32) =
        sqlx::query_as(
            "SELECT action, before, after, version FROM notify.audit WHERE action = 'delete'",
        )
        .fetch_one(env.t.db().pool())
        .await
        .unwrap();
    assert_eq!((action.as_str(), version), ("delete", 1));
    assert_eq!(before.unwrap()["body"], "low {{variant_id}} {{available}}");
    assert!(after.is_none());
    // Deleting again with "0" is a quiet no-op; no second audit row.
    let again = delete(&env.manager(), LOW, Some("\"0\"")).await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(
        env.count("SELECT count(*) FROM notify.audit WHERE action = 'delete'")
            .await,
        1
    );
    // Re-creating continues the version sequence, so the stale "1" cannot overwrite it.
    let r = put(
        &env.manager(),
        LOW,
        0,
        json!({"body": "again {{available}}"}),
    )
    .await;
    assert_eq!(r.json["version"], 2);
    assert_eq!(
        put(&env.manager(), LOW, 1, json!({"body": "stale"}))
            .await
            .status,
        StatusCode::PRECONDITION_FAILED
    );
    // The effect at render time: default, override, default again.
    let pool = env.t.db().pool();
    let vals = [
        ("variant_id", "v"),
        ("available", "3"),
        ("threshold_note", ""),
        ("link", "L"),
    ];
    let o = Overrides::load(pool, INVENTORY_LOW_STOCK, Channel::Telegram).await;
    assert_eq!(
        o.render(
            &CATALOG,
            INVENTORY_LOW_STOCK,
            Channel::Telegram,
            "fa",
            &vals
        )
        .unwrap()
        .body,
        "again 3"
    );
    assert_eq!(
        delete(&env.manager(), LOW, Some("\"2\"")).await.status,
        StatusCode::OK
    );
    let o = Overrides::load(pool, INVENTORY_LOW_STOCK, Channel::Telegram).await;
    let d = o
        .render(
            &CATALOG,
            INVENTORY_LOW_STOCK,
            Channel::Telegram,
            "fa",
            &vals,
        )
        .unwrap()
        .body;
    assert_eq!(d, "⚠️ موجودی کم\nتنوع v: 3 عدد باقی مانده\nL");
}

// ------------------------------------------------------------------ validation

#[tokio::test]
async fn unknown_variable_is_422_with_the_name() {
    let env = Env::new().await;
    let r = put(
        &env.manager(),
        OTP_EN,
        0,
        json!({"subject": "s", "body": "{{code}} {{password}} {{ api_key }}"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.raw);
    assert_eq!(r.json["error"]["code"], "validation_failed");
    assert_eq!(
        field_codes(&r, "body"),
        vec!["template_unknown_variable", "template_unknown_variable"]
    );
    assert_eq!(raw_field(&r, "variable"), vec!["password", "api_key"]);
    assert_eq!(raw_field(&r, "body_variable"), vec!["password", "api_key"]);
    assert!(raw_field(&r, "subject_variable").is_empty());
    // In the subject too (secrets are not allowed there).
    let r = put(
        &env.manager(),
        OTP_EN,
        0,
        json!({"subject": "{{code}}", "body": "{{code}}"}),
    )
    .await;
    assert_eq!(
        field_codes(&r, "subject"),
        vec!["template_unknown_variable"]
    );
    assert_eq!(raw_field(&r, "variable"), vec!["code"]);
    assert_eq!(raw_field(&r, "subject_variable"), vec!["code"]);
    assert!(raw_field(&r, "body_variable").is_empty());
    // Names that are not names, and logic-looking text, are refused the same way.
    for bad in [
        "{{ x.y }}",
        "{{#if a}}",
        "{{> inc}}",
        "{{ a | b }}",
        "{{{code}}}",
    ] {
        let r = put(
            &env.manager(),
            OTP_EN,
            0,
            json!({"subject": "s", "body": format!("{{{{code}}}} {bad}")}),
        )
        .await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}: {}",
            r.raw
        );
    }
    // Variables of another event are not allowed either.
    let r = put(&env.manager(), LOW, 0, json!({"body": "{{code}}"})).await;
    assert_eq!(raw_field(&r, "variable"), vec!["code"]);
    assert_eq!(env.count("SELECT count(*) FROM notify.templates").await, 0);
}

#[tokio::test]
async fn otp_must_keep_the_code() {
    let env = Env::new().await;
    for body in [
        "Your login code is on its way",
        "{{brand}} only",
        "{ {code} }",
    ] {
        let r = put(
            &env.manager(),
            OTP_FA,
            0,
            json!({"subject": "s", "body": body}),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            field_codes(&r, "body"),
            vec!["template_missing_variable"],
            "{body}"
        );
        assert_eq!(raw_field(&r, "variable"), vec!["code"]);
    }
    // Spaces inside the braces are fine.
    assert_eq!(
        put(
            &env.manager(),
            OTP_FA,
            0,
            json!({"subject": "s", "body": "{{ code }}"})
        )
        .await
        .status,
        StatusCode::OK
    );
    // Disabling is allowed but the text still has to be valid.
    let r = put(
        &env.manager(),
        OTP_EN,
        0,
        json!({"subject": "s", "body": "no code", "enabled": false}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn syntax_lengths_and_channel_rules() {
    let env = Env::new().await;
    let m = env.manager();
    let code_of = |r: &Reply, f: &str| field_codes(r, f);
    let r = put(
        &m,
        OTP_EN,
        0,
        json!({"subject": "s", "body": "{{code}} {{brand"}),
    )
    .await;
    assert_eq!(code_of(&r, "body"), vec!["template_syntax"]);
    let r = put(
        &m,
        OTP_EN,
        0,
        json!({"subject": "s", "body": "{{code}} }}"}),
    )
    .await;
    assert_eq!(code_of(&r, "body"), vec!["template_syntax"]);
    // E-mail needs a subject; Telegram must not have one.
    let r = put(&m, OTP_EN, 0, json!({"body": "{{code}}"})).await;
    assert_eq!(code_of(&r, "subject"), vec!["template_required"]);
    let r = put(&m, OTP_EN, 0, json!({"subject": "  ", "body": "{{code}}"})).await;
    assert_eq!(code_of(&r, "subject"), vec!["template_required"]);
    let r = put(&m, LOW, 0, json!({"subject": "x", "body": "hi"})).await;
    assert_eq!(code_of(&r, "subject"), vec!["template_subject_not_allowed"]);
    // One-line subject, 200 characters.
    let r = put(
        &m,
        OTP_EN,
        0,
        json!({"subject": "a\nBcc: x@y", "body": "{{code}}"}),
    )
    .await;
    assert_eq!(code_of(&r, "subject"), vec!["template_invalid"]);
    let r = put(
        &m,
        OTP_EN,
        0,
        json!({"subject": "a".repeat(201), "body": "{{code}}"}),
    )
    .await;
    assert_eq!(code_of(&r, "subject"), vec!["template_too_long"]);
    // Empty body; control characters.
    let r = put(&m, OTP_EN, 0, json!({"subject": "s", "body": "   "})).await;
    assert_eq!(code_of(&r, "body"), vec!["template_required"]);
    let r = put(
        &m,
        OTP_EN,
        0,
        json!({"subject": "s", "body": "{{code}}\u{0007}"}),
    )
    .await;
    assert_eq!(code_of(&r, "body"), vec!["template_invalid"]);
    // Body caps: 5000 for e-mail, 4000 for Telegram (counted in characters, not bytes).
    let fill = |n: usize, head: &str| format!("{head}{}", "ی".repeat(n - head.chars().count()));
    let r = put(
        &m,
        OTP_EN,
        0,
        json!({"subject": "s", "body": fill(5001, "{{code}}")}),
    )
    .await;
    assert_eq!(code_of(&r, "body"), vec!["template_too_long"]);
    let r = put(
        &m,
        OTP_EN,
        0,
        json!({"subject": "s", "body": fill(5000, "{{code}}")}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    let r = put(&m, LOW, 0, json!({"body": "ی".repeat(4001)})).await;
    assert_eq!(code_of(&r, "body"), vec!["template_too_long"]);
    assert_eq!(
        put(&m, LOW, 0, json!({"body": "ی".repeat(4000)}))
            .await
            .status,
        StatusCode::OK
    );
    // Wrong shapes and unknown fields are refused before anything is stored.
    let r = put(
        &m,
        OTP_FA,
        0,
        json!({"subject": "s", "body": "{{code}}", "locale": "en"}),
    )
    .await;
    assert!(r.status.is_client_error());
    assert_eq!(env.count("SELECT count(*) FROM notify.templates").await, 2);
}

#[tokio::test]
async fn crlf_is_normalised_and_text_is_stored_as_given() {
    let env = Env::new().await;
    let r = put(
        &env.manager(),
        OTP_EN,
        0,
        json!({"subject": " Hi ", "body": "<b>{{code}}</b>\r\nline 2\r\n"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.json["override"]["subject"], "Hi");
    assert_eq!(r.json["override"]["body"], "<b>{{code}}</b>\nline 2");
}

// ------------------------------------------------------------------ preview

#[tokio::test]
async fn preview_renders_samples_and_changes_nothing() {
    let env = Env::new().await;
    let uri = format!("{OTP_EN}/preview");
    let r = call(
        &env.viewer(),
        "POST",
        &uri,
        Some(good_otp()),
        &[("accept-language", "en")],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.json["subject"], "Acme: your code");
    assert_eq!(r.json["body"], "123456 is your Acme code (2 min).");
    // Persian digits for the Persian text.
    let fa = format!("{OTP_FA}/preview");
    let r = call(
        &env.viewer(),
        "POST",
        &fa,
        Some(json!({"subject": "s", "body": "{{code}} {{valid_minutes}}"})),
        &[],
    )
    .await;
    assert_eq!(r.json["body"], "123456 ۲");
    // Same validation as save.
    let r = call(
        &env.viewer(),
        "POST",
        &uri,
        Some(json!({"subject": "s", "body": "{{nope}} {{code}}"})),
        &[("accept-language", "en")],
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(raw_field(&r, "variable"), vec!["nope"]);
    let r = call(
        &env.viewer(),
        "POST",
        &uri,
        Some(json!({"subject": "s", "body": "no code"})),
        &[("accept-language", "en")],
    )
    .await;
    assert_eq!(field_codes(&r, "body"), vec!["template_missing_variable"]);
    // The preview needs no If-Match and never stores, audits or queues.
    assert_eq!(env.count("SELECT count(*) FROM notify.templates").await, 0);
    assert_eq!(env.count("SELECT count(*) FROM notify.audit").await, 0);
    assert_eq!(env.count("SELECT count(*) FROM kit_jobs.jobs").await, 0);
}

// ------------------------------------------------------------------ render time

#[tokio::test]
async fn render_uses_the_override_and_falls_back_on_broken_rows() {
    let env = Env::new().await;
    let pool = env.t.db().pool();
    let default = render_otp_with(&Overrides::none(), "Acme", "123456", 2, "en");
    assert_eq!(default.subject, "Acme sign-in code");

    // Through the API: an English override changes the English block and the English subject.
    assert_eq!(
        put(&env.manager(), OTP_EN, 0, good_otp()).await.status,
        StatusCode::OK
    );
    let o = Overrides::load(pool, AUTH_OTP, Channel::Email).await;
    let m = render_otp_with(&o, "Acme", "123456", 2, "en");
    assert_eq!(m.subject, "Acme: your code");
    assert!(m.text.starts_with("123456 is your Acme code (2 min)."));
    assert!(
        m.text.contains("کد ورود شما به Acme"),
        "the other language keeps its default"
    );

    // A disabled override is ignored.
    assert_eq!(
        put(
            &env.manager(),
            OTP_EN,
            1,
            json!({"subject": "x", "body": "{{code}}", "enabled": false})
        )
        .await
        .status,
        StatusCode::OK
    );
    let o = Overrides::load(pool, AUTH_OTP, Channel::Email).await;
    assert_eq!(render_otp_with(&o, "Acme", "123456", 2, "en"), default);

    // A hand-edited row that cannot render (the API would have refused it) falls back.
    for (subject, body) in [
        ("s", "{{code}} {{removed_variable}}"),
        ("s", "no code at all"),
        ("s", "{{code"),
        ("{{code}}", "{{code}}"),
    ] {
        sqlx::query(
            "UPDATE notify.templates SET subject = $1, body = $2, enabled = true
              WHERE event = 'auth.otp' AND channel = 'email' AND locale = 'en'",
        )
        .bind(subject)
        .bind(body)
        .execute(pool)
        .await
        .unwrap();
        let o = Overrides::load(pool, AUTH_OTP, Channel::Email).await;
        assert_eq!(
            render_otp_with(&o, "Acme", "123456", 2, "en"),
            default,
            "{body}"
        );
    }
}

#[tokio::test]
async fn render_falls_back_when_the_table_is_unreachable() {
    let env = Env::new().await;
    sqlx::query("DROP TABLE notify.templates")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    let o = Overrides::load(env.t.db().pool(), AUTH_OTP, Channel::Email).await;
    let m = render_otp_with(&o, "Acme", "123456", 2, "fa");
    assert_eq!(m.subject, "کد ورود Acme");
}

#[tokio::test]
async fn html_never_carries_template_markup() {
    let env = Env::new().await;
    let body = "<img src=x onerror=alert(1)> {{brand}}\n\n{{code}}";
    assert_eq!(
        put(
            &env.manager(),
            OTP_EN,
            0,
            json!({"subject": "s", "body": body})
        )
        .await
        .status,
        StatusCode::OK
    );
    let o = Overrides::load(env.t.db().pool(), AUTH_OTP, Channel::Email).await;
    let m = render_otp_with(&o, "<i>Co</i>", "123456", 2, "en");
    assert!(!m.html.contains("<img"));
    assert!(!m.html.contains("<i>"));
    assert!(
        m.html
            .contains("&lt;img src=x onerror=alert(1)&gt; &lt;i&gt;Co&lt;/i&gt;")
    );
}

// ------------------------------------------------------------------ audit paging

#[tokio::test]
async fn audit_is_paged_filtered_and_ordered() {
    let env = Env::new().await;
    let m = env.manager();
    put(&m, OTP_EN, 0, good_otp()).await;
    put(&m, OTP_FA, 0, json!({"subject": "s", "body": "{{code}}"})).await;
    put(&m, LOW, 0, json!({"body": "x"})).await;
    delete(&env.other_manager(), LOW, Some("\"1\"")).await;
    let base = "/api/v1/admin/notification-templates/audit";
    let r = get(&env.viewer(), &format!("{base}?page_size=3")).await;
    assert_eq!(r.json["count"], 4);
    assert_eq!(r.json["results"].as_array().unwrap().len(), 3);
    assert_eq!(r.json["results"][0]["action"], "delete");
    let r = get(&env.viewer(), &format!("{base}?ordering=at&page_size=1")).await;
    assert_eq!(r.json["results"][0]["event"], "auth.otp");
    let r = get(&env.viewer(), &format!("{base}?event=inventory.low_stock")).await;
    assert_eq!(r.json["count"], 2);
    let r = get(&env.viewer(), &format!("{base}?channel=email&locale=fa")).await;
    assert_eq!(r.json["count"], 1);
    let r = get(&env.viewer(), &format!("{base}?actor_id={}", uid(OTHER))).await;
    assert_eq!(r.json["count"], 1);
    assert_eq!(
        get(&env.viewer(), &format!("{base}?ordering=bogus"))
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get(&env.viewer(), &format!("{base}?page=9")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn list_shows_overrides_next_to_defaults() {
    let env = Env::new().await;
    put(&env.manager(), OTP_EN, 0, good_otp()).await;
    let r = get(&env.viewer(), "/api/v1/admin/notification-templates").await;
    let all = r.json["results"].as_array().unwrap();
    let en = all
        .iter()
        .find(|e| e["event"] == "auth.otp" && e["locale"] == "en")
        .unwrap();
    assert_eq!(en["version"], 1);
    assert_eq!(en["override"]["subject"], "{{brand}}: your code");
    let fa = all
        .iter()
        .find(|e| e["event"] == "auth.otp" && e["locale"] == "fa")
        .unwrap();
    assert_eq!(fa["version"], 0);
    assert!(fa["override"].is_null());
}

#[tokio::test]
async fn concurrent_creates_yield_one_winner() {
    let env = Env::new().await;
    let (m1, m2) = (env.manager(), env.other_manager());
    let a = put(&m1, OTP_EN, 0, good_otp());
    let b = put(
        &m2,
        OTP_EN,
        0,
        json!({"subject": "s", "body": "{{code}} b"}),
    );
    let (a, b) = tokio::join!(a, b);
    let mut s = [a.status.as_u16(), b.status.as_u16()];
    s.sort_unstable();
    assert_eq!(s, [200, 412], "{} / {}", a.raw, b.raw);
    assert_eq!(env.count("SELECT count(*) FROM notify.templates").await, 1);
    assert_eq!(env.count("SELECT count(*) FROM notify.audit").await, 1);
}

// ------------------------------------------------------------------ localized catalog

#[tokio::test]
async fn catalog_descriptions_follow_the_request_locale() {
    let env = Env::new().await;
    let desc = |lang: Option<&'static str>| {
        let app = env.viewer();
        async move {
            let h: Vec<(&str, &str)> = lang.map(|l| ("accept-language", l)).into_iter().collect();
            let r = call(&app, "GET", OTP_EN, None, &h).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
            let code = r.json["variables"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["name"] == "code")
                .unwrap()["description"]
                .as_str()
                .unwrap()
                .to_owned();
            (r.json["description"].as_str().unwrap().to_owned(), code)
        }
    };
    let (d_en, v_en) = desc(Some("en")).await;
    let (d_fa, v_fa) = desc(Some("fa")).await;
    let (d_ar, v_ar) = desc(Some("ar")).await;
    let (d_none, v_none) = desc(None).await;
    assert!(d_en.starts_with("Login code e-mail"), "{d_en}");
    assert!(v_en.starts_with("The one-time login code"), "{v_en}");
    assert!(d_fa.starts_with("ایمیل کد ورود"), "{d_fa}");
    assert!(d_ar.starts_with("رسالة رمز الدخول"), "{d_ar}");
    assert_ne!(d_fa, d_ar);
    assert_ne!(v_fa, v_ar);
    assert_ne!(v_fa, v_en);
    // No Accept-Language: Persian.
    assert_eq!((d_none, v_none), (d_fa, v_fa));
    // The list endpoint localizes too; field names are unchanged.
    let r = call(
        &env.viewer(),
        "GET",
        "/api/v1/admin/notification-templates",
        None,
        &[("accept-language", "ar")],
    )
    .await;
    assert!(r.json["results"].as_array().unwrap().iter().all(|e| {
        !e["description"].as_str().unwrap().is_empty()
            && e["variables"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| !v["description"].as_str().unwrap().is_empty())
    }));
}

#[test]
fn every_description_has_all_three_languages() {
    for e in CATALOG.all() {
        for t in std::iter::once(&e.description).chain(e.vars.iter().map(|v| &v.description)) {
            assert!(!t.fa.is_empty() && !t.en.is_empty() && !t.ar.is_empty());
            assert!(t.fa != t.en && t.ar != t.en, "{}: {}", e.event, t.en);
        }
    }
}

#[tokio::test]
async fn per_field_variable_errors() {
    let env = Env::new().await;
    // Unknown variables in both fields, plus a missing required one.
    let r = put(
        &env.manager(),
        OTP_EN,
        0,
        json!({"subject": "{{code}} {{secret_a}}", "body": "{{x1}} {{x1}} {{x2}}"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.raw);
    assert_eq!(raw_field(&r, "body_variable"), vec!["x1", "x2", "code"]);
    assert_eq!(raw_field(&r, "subject_variable"), vec!["code", "secret_a"]);
    // The shared field stays: unique names over both fields.
    assert_eq!(
        raw_field(&r, "variable"),
        vec!["x1", "x2", "code", "secret_a"]
    );
    // Preview shares the shape.
    let p = call(
        &env.viewer(),
        "POST",
        &format!("{OTP_EN}/preview"),
        Some(json!({"subject": "{{nope}}", "body": "{{code}}"})),
        &[("accept-language", "en")],
    )
    .await;
    assert_eq!(p.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", p.raw);
    assert_eq!(raw_field(&p, "subject_variable"), vec!["nope"]);
    assert!(raw_field(&p, "body_variable").is_empty());
    assert_eq!(raw_field(&p, "variable"), vec!["nope"]);
    // Errors without a variable name carry neither field.
    let r = put(
        &env.manager(),
        OTP_EN,
        0,
        json!({"subject": "s", "body": "{{code"}),
    )
    .await;
    assert!(raw_field(&r, "body_variable").is_empty());
    assert!(raw_field(&r, "subject_variable").is_empty());
}

// ------------------------------------------------------------------ actor names

struct FakeDirectory {
    users: Vec<ports::users::UserSummary>,
    calls: std::sync::atomic::AtomicUsize,
    fail: bool,
}

impl FakeDirectory {
    fn new(users: &[(u128, Option<&str>)], fail: bool) -> std::sync::Arc<Self> {
        std::sync::Arc::new(FakeDirectory {
            users: users
                .iter()
                .map(|(id, name)| ports::users::UserSummary {
                    id: uid(*id),
                    created_at: chrono::Utc::now(),
                    status: "active".into(),
                    verified_phone: Some("+989121234567".into()),
                    display_name: name.map(String::from),
                    verified_email: Some("secret.person@example.com".into()),
                })
                .collect(),
            calls: std::sync::atomic::AtomicUsize::new(0),
            fail,
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl ports::users::UserDirectoryPort for FakeDirectory {
    async fn summaries(
        &self,
        _conn: &mut ports::PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<ports::users::UserSummary>, ports::PortError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail {
            return Err(ports::PortError("directory down".into()));
        }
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
        _conn: &mut ports::PgConnection,
        _permission: &str,
    ) -> Result<Vec<ports::users::StaffMember>, ports::PortError> {
        Ok(vec![])
    }
}

async fn seed_audit(env: &Env) {
    let m = env.manager();
    put(&m, OTP_EN, 0, good_otp()).await;
    put(
        &m,
        OTP_EN,
        1,
        json!({"subject": "s", "body": "{{code}} v2"}),
    )
    .await;
    put(&m, OTP_FA, 0, json!({"subject": "s", "body": "{{code}}"})).await;
    delete(&env.other_manager(), OTP_FA, Some("\"1\"")).await;
}

const AUDIT: &str = "/api/v1/admin/notification-templates/audit";

#[tokio::test]
async fn audit_actor_name_is_batched_and_display_name_only() {
    let env = Env::new().await;
    seed_audit(&env).await;
    let dir = FakeDirectory::new(
        &[(MANAGER, Some("  Sara Ahmadi ")), (OTHER, Some("Reza"))],
        false,
    );
    let state = env.state.clone().with_user_directory(dir.clone());
    let r = get(&env.viewer_on(state), &format!("{AUDIT}?page_size=10")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
    assert_eq!(r.json["count"], 4);
    assert_eq!(dir.calls(), 1, "one directory call per page");
    for e in r.json["results"].as_array().unwrap() {
        let expected = if e["actor_id"] == uid(MANAGER).to_string() {
            "Sara Ahmadi"
        } else {
            "Reza"
        };
        assert_eq!(e["actor_name"], expected);
    }
    assert!(!r.raw.contains("secret.person"), "no e-mail or phone");
    assert!(!r.raw.contains("+98912"));
}

#[tokio::test]
async fn audit_actor_name_is_absent_when_unresolved() {
    let env = Env::new().await;
    seed_audit(&env).await;
    // Not wired.
    let r = get(&env.viewer(), AUDIT).await;
    assert!(r.json["results"][0].get("actor_name").is_none());
    // Wired but the user is unknown, has no or a blank name.
    for dir in [
        FakeDirectory::new(&[], false),
        FakeDirectory::new(&[(MANAGER, None), (OTHER, Some("  "))], false),
        FakeDirectory::new(&[(MANAGER, Some("Sara"))], true),
    ] {
        let r = get(
            &env.viewer_on(env.state.clone().with_user_directory(dir.clone())),
            AUDIT,
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.raw);
        assert_eq!(r.json["count"], 4);
        for e in r.json["results"].as_array().unwrap() {
            assert!(e.get("actor_name").is_none(), "{e}");
        }
        assert_eq!(dir.calls(), 1);
    }
}
