//! An app with the CMS routes over a test database, and requests as staff with chosen permissions.

#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "each test file uses a part of this; a failed test should panic"
)]

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::Uuid;
use kit_db::testing::TestDb;
use mod_cms::Cms;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use tower::ServiceExt;

pub(crate) const VIEW: &[&str] = &["cms.view"];
pub(crate) const EDITOR: &[&str] = &["cms.view", "cms.edit"];
pub(crate) const PUBLISHER: &[&str] = &["cms.view", "cms.edit", "cms.publish"];

pub(crate) fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

pub(crate) const ED: u128 = 10;
pub(crate) const PUB: u128 = 11;

pub(crate) struct Env {
    pub(crate) t: TestDb,
    pub(crate) state: Cms,
}

impl Env {
    pub(crate) async fn new() -> Env {
        kit_http::i18n::register(mod_cms::MESSAGES);
        let t = TestDb::new(&[&mod_cms::MIGRATIONS]).await;
        kit_jobs::migrate(t.db().pool()).await.expect("kit_jobs");
        let state = Cms::new(t.db().clone());
        Env { t, state }
    }

    pub(crate) fn router(&self, principal: Option<Principal>) -> Router {
        let r = Api::<Cms>::new()
            .module(mod_cms::routes())
            .router()
            .layer(middleware::from_fn(move |mut req: Request, next: Next| {
                let p = principal.clone();
                async move {
                    if let Some(p) = p {
                        req.extensions_mut().insert(p);
                    }
                    Ok::<Response, std::convert::Infallible>(next.run(req).await)
                }
            }))
            .layer(middleware::from_fn(kit_http::i18n::localize));
        r.with_state(self.state.clone())
    }

    pub(crate) fn as_user(&self, user: u128, perms: &[&str]) -> Router {
        self.router(Some(Principal {
            user_id: Some(uid(user).to_string()),
            permissions: perms
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>(),
            ..Default::default()
        }))
    }

    pub(crate) fn viewer(&self) -> Router {
        self.as_user(9, VIEW)
    }
    pub(crate) fn editor(&self) -> Router {
        self.as_user(ED, EDITOR)
    }
    pub(crate) fn publisher(&self) -> Router {
        self.as_user(PUB, PUBLISHER)
    }
    pub(crate) fn anon(&self) -> Router {
        self.router(None)
    }

    pub(crate) async fn count(&self, sql: &'static str) -> i64 {
        kit_db::sqlx::query_scalar(sql)
            .fetch_one(self.t.db().pool())
            .await
            .unwrap()
    }

    pub(crate) async fn exec(&self, sql: &'static str) {
        kit_db::sqlx::query(sql)
            .execute(self.t.db().pool())
            .await
            .unwrap();
    }
}

pub(crate) async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> (StatusCode, Value, axum::http::HeaderMap) {
    let mut b = axum::http::Request::builder().method(method).uri(uri);
    for (k, v) in headers {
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
    let st = resp.status();
    let hdrs = resp.headers().clone();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (st, v, hdrs)
}

pub(crate) async fn get(app: &Router, uri: &str) -> (StatusCode, Value) {
    let (s, v, _) = call(app, "GET", uri, None, &[]).await;
    (s, v)
}

pub(crate) async fn post(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let (s, v, _) = call(app, "POST", uri, Some(body), &[]).await;
    (s, v)
}

pub(crate) async fn put(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let (s, v, _) = call(app, "PUT", uri, Some(body), &[]).await;
    (s, v)
}

pub(crate) fn content(slug: &str, title: &str) -> Value {
    json!({"slug": slug, "title": title, "excerpt": "ex", "body": "# Body\n\n<script>x</script> **md**"})
}

pub(crate) fn entry_body(kind: &str, locale: &str, slug: &str) -> Value {
    json!({"kind": kind, "locale": locale, "content": content(slug, &format!("Title {slug}"))})
}

/// Creates a draft; returns the detail.
pub(crate) async fn create(env: &Env, kind: &str, locale: &str, slug: &str) -> Value {
    let (st, v) = post(
        &env.editor(),
        "/api/v1/admin/cms/entries",
        entry_body(kind, locale, slug),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    v
}

pub(crate) async fn set_status(
    env: &Env,
    e: &Value,
    status: &str,
    publish_at: Option<&str>,
) -> (StatusCode, Value) {
    post(
        &env.publisher(),
        &format!(
            "/api/v1/admin/cms/entries/{}/status",
            e["id"].as_str().unwrap()
        ),
        json!({"version": e["version"], "status": status, "publish_at": publish_at}),
    )
    .await
}

pub(crate) async fn publish(env: &Env, e: &Value) -> Value {
    let (st, v) = set_status(env, e, "published", None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    v
}

/// The (default, Persian) text the API sends for a message code.
pub(crate) fn m(code: &str) -> &'static str {
    mod_cms::MESSAGES
        .iter()
        .find(|x| x.code == code)
        .expect("code")
        .fa
}

pub(crate) fn id(v: &Value) -> &str {
    v["id"].as_str().unwrap()
}

pub(crate) fn fields(v: &Value) -> &Value {
    &v["error"]["fields"]
}
