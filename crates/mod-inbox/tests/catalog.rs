//! The module with catalogs: the shop's (as the app keeps it) and a second one with another link
//! prefix, other audiences and other kind keys, so nothing of the shop is assumed.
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
use chrono::{Duration, Utc};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::{Uuid, testing::TestDb};
use kit_http::i18n::Locale;
use mod_inbox::{AudienceFilter, InboxCatalog, NewNotification, check_catalog};
use ports::{
    PgConnection, PortError,
    users::{StaffMember, UserDirectoryPort, UserSummary},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

const BASE: &str = "/api/v1/admin/notifications/broadcasts";
const MANAGE: &str = "notifications.manage";

// ------------------------------------------------------------------ a second catalog

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Ping,
    Announcement,
    Direct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Crowd {
    Everyone,
    Members,
    Guests,
}

struct Toy;

impl InboxCatalog for Toy {
    type Kind = Kind;
    type Audience = Crowd;
    const LINK_PREFIX: &'static str = "/app/";

    fn kinds() -> &'static [Kind] {
        &[Kind::Ping, Kind::Announcement, Kind::Direct]
    }
    fn kind_key(kind: Kind) -> &'static str {
        match kind {
            Kind::Ping => "ping",
            Kind::Announcement => "announcement",
            Kind::Direct => "direct",
        }
    }
    fn broadcast() -> Kind {
        Kind::Announcement
    }
    fn staff_message() -> Kind {
        Kind::Direct
    }
    fn render(kind: Kind, params: &Value, locale: Locale) -> (String, String) {
        let who = params.get("who").and_then(Value::as_str).unwrap_or("");
        match (kind, locale) {
            (Kind::Ping, Locale::En) => ("Ping".to_owned(), format!("Ping from {who}")),
            (Kind::Ping, _) => ("پینگ".to_owned(), format!("پینگ از {who}")),
            (Kind::Direct, _) => (
                params["title"].as_str().unwrap_or("").to_owned(),
                params["body"].as_str().unwrap_or("").to_owned(),
            ),
            (Kind::Announcement, _) => (String::new(), String::new()),
        }
    }
    fn audiences() -> &'static [Crowd] {
        &[Crowd::Everyone, Crowd::Members, Crowd::Guests]
    }
    fn audience_key(a: Crowd) -> &'static str {
        match a {
            Crowd::Everyone => "everyone",
            Crowd::Members => "members",
            Crowd::Guests => "guests",
        }
    }
    fn audience_filter(a: Crowd) -> AudienceFilter {
        match a {
            Crowd::Everyone => AudienceFilter::All,
            Crowd::Members => AudienceFilter::HasPermission("club.member"),
            Crowd::Guests => AudienceFilter::LacksPermission("club.member"),
        }
    }
    fn notification_example() -> Value {
        json!({"id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a60", "kind": "ping", "title": "Ping",
            "body": "Ping from Sara", "link": null, "created_at": "2026-12-13T10:15:00Z",
            "read_at": null, "params": {"who": "Sara"}})
    }
}

// ------------------------------------------------------------------ harness

struct Users(Vec<Uuid>);

#[async_trait::async_trait]
impl UserDirectoryPort for Users {
    async fn summaries(
        &self,
        _: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        Ok(ids
            .iter()
            .filter(|id| self.0.is_empty() || self.0.contains(id))
            .map(|id| UserSummary {
                id: *id,
                created_at: Utc::now() - Duration::days(3650),
                status: "active".to_owned(),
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

fn router<C: InboxCatalog>(t: &TestDb, user: Uuid, perms: &[&str]) -> Router {
    let principal = Principal {
        user_id: Some(user.to_string()),
        permissions: perms
            .iter()
            .map(|p| (*p).to_owned())
            .collect::<BTreeSet<_>>(),
        ..Default::default()
    };
    let inbox = mod_inbox::Inbox::<C>::new(t.db().clone(), Arc::new(Users(vec![])));
    Api::<mod_inbox::Inbox<C>>::new()
        .module(mod_inbox::routes::<mod_inbox::Inbox<C>, C>())
        .router()
        .layer(middleware::from_fn(move |mut req: Request, next: Next| {
            let p = principal.clone();
            async move {
                req.extensions_mut().insert(p);
                Ok::<Response, std::convert::Infallible>(next.run(req).await)
            }
        }))
        .layer(middleware::from_fn(kit_http::i18n::localize))
        .with_state(inbox)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header(header::ACCEPT_LANGUAGE, "en");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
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

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

async fn titles(app: &Router) -> Vec<String> {
    let (st, v) = call(app, "GET", "/api/v1/notifications?page_size=100", &[], None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let mut t: Vec<String> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["title"].as_str().unwrap().to_owned())
        .collect();
    t.sort();
    t
}

/// Links an attacker would try, whatever the prefix.
fn hostile(prefix: &str) -> Vec<String> {
    vec![
        "https://evil".to_owned(),
        "//evil".to_owned(),
        "javascript:alert(1)".to_owned(),
        format!("{prefix}../x"),
        format!("{prefix}a/../../x"),
        format!("{prefix}%2e%2E/x"),
        format!("{prefix}a/.%2e/x"),
        prefix.to_owned(),
        "/elsewhere/x".to_owned(),
        format!("{prefix}a b"),
        format!("{prefix}/evil"),
    ]
}

// ------------------------------------------------------------------ tests

#[test]
fn catalogs_pass_the_check_and_broken_ones_fail() {
    check_catalog::<support::Catalog>().expect("shop catalog");
    check_catalog::<Toy>().expect("toy catalog");

    struct BadPrefix;
    impl InboxCatalog for BadPrefix {
        type Kind = Kind;
        type Audience = Crowd;
        const LINK_PREFIX: &'static str = "https://x/";
        fn kinds() -> &'static [Kind] {
            Toy::kinds()
        }
        fn kind_key(k: Kind) -> &'static str {
            Toy::kind_key(k)
        }
        fn broadcast() -> Kind {
            Kind::Announcement
        }
        fn staff_message() -> Kind {
            Kind::Direct
        }
        fn render(k: Kind, p: &Value, l: Locale) -> (String, String) {
            Toy::render(k, p, l)
        }
        fn audiences() -> &'static [Crowd] {
            Toy::audiences()
        }
        fn audience_key(a: Crowd) -> &'static str {
            Toy::audience_key(a)
        }
        fn audience_filter(a: Crowd) -> AudienceFilter {
            Toy::audience_filter(a)
        }
        fn notification_example() -> Value {
            Value::Null
        }
    }
    assert!(check_catalog::<BadPrefix>().unwrap_err().contains("prefix"));

    struct SameKinds;
    impl InboxCatalog for SameKinds {
        type Kind = Kind;
        type Audience = Crowd;
        const LINK_PREFIX: &'static str = "/app/";
        fn kinds() -> &'static [Kind] {
            Toy::kinds()
        }
        fn kind_key(k: Kind) -> &'static str {
            match k {
                Kind::Direct => "ping",
                _ => Toy::kind_key(k),
            }
        }
        fn broadcast() -> Kind {
            Kind::Announcement
        }
        fn staff_message() -> Kind {
            Kind::Announcement
        }
        fn render(k: Kind, p: &Value, l: Locale) -> (String, String) {
            Toy::render(k, p, l)
        }
        fn audiences() -> &'static [Crowd] {
            &[]
        }
        fn audience_key(a: Crowd) -> &'static str {
            Toy::audience_key(a)
        }
        fn audience_filter(a: Crowd) -> AudienceFilter {
            Toy::audience_filter(a)
        }
        fn notification_example() -> Value {
            Value::Null
        }
    }
    assert!(check_catalog::<SameKinds>().unwrap_err().contains("twice"));
}

#[tokio::test]
async fn audience_and_link_constraints_are_gone_from_the_database() {
    let t = TestDb::new(&[&mod_inbox::MIGRATIONS]).await;
    let insert = |audience: &'static str, link: String| {
        let pool = t.db().pool().clone();
        async move {
            sqlx::query(
                "INSERT INTO inbox.broadcasts (id, audience, title, body, link, created_by)
                 VALUES ($1, $2, 'T', 'B', $3, $4)",
            )
            .bind(kit_db::new_id())
            .bind(audience)
            .bind(link)
            .bind(uid(9))
            .execute(&pool)
            .await
        }
    };
    insert("members", "/app/x".to_owned())
        .await
        .expect("free audience and prefix");
    // The length limit stays in the database.
    let long = format!("/app/{}", "a".repeat(496));
    assert!(insert("everyone", long).await.is_err());
}

#[tokio::test]
async fn a_second_catalog_drives_audiences_links_kinds_and_staff_messages() {
    let t = TestDb::new(&[&mod_inbox::MIGRATIONS]).await;
    let staff = router::<Toy>(&t, uid(900), &[MANAGE, "notifications.send"]);
    for (audience, title) in [
        ("everyone", "For everyone"),
        ("members", "For members"),
        ("guests", "For guests"),
    ] {
        let body = json!({"audience": audience, "title": title, "body": "B", "link": "/app/news"});
        let (st, v) = call(&staff, "POST", BASE, &[], Some(body)).await;
        assert_eq!(st, StatusCode::CREATED, "{v}");
        assert_eq!(v["audience"], audience);
    }
    // The shop's audiences and prefix mean nothing here.
    let (st, _) = call(
        &staff,
        "POST",
        BASE,
        &[],
        Some(json!({"audience": "resellers", "title": "x", "body": "B"})),
    )
    .await;
    assert!(st.is_client_error());
    let (st, v) = call(
        &staff,
        "POST",
        BASE,
        &[],
        Some(json!({"audience": "everyone", "title": "x", "body": "B", "link": "/panel/x"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(v["error"]["fields"]["link"].is_array());

    let member = router::<Toy>(&t, uid(1), &["club.member"]);
    let guest = router::<Toy>(&t, uid(2), &[]);
    assert_eq!(titles(&member).await, ["For everyone", "For members"]);
    assert_eq!(titles(&guest).await, ["For everyone", "For guests"]);

    // App-planned items: stored under the catalog's key, rendered by the catalog.
    let plans = vec![NewNotification {
        user_id: uid(1),
        kind: Kind::Ping,
        params: json!({"who": "Sara"}),
        link: Some("/app/pings/1".to_owned()),
        dedupe_key: "ping:1".to_owned(),
    }];
    assert!(
        mod_inbox::insert_plans::<Toy>(t.db().pool(), plans.clone())
            .await
            .unwrap()
    );
    assert!(
        !mod_inbox::insert_plans::<Toy>(t.db().pool(), plans)
            .await
            .unwrap()
    );
    let (_, v) = call(
        &member,
        "GET",
        "/api/v1/notifications?page_size=100",
        &[],
        None,
    )
    .await;
    let ping = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["kind"] == "ping")
        .unwrap()
        .clone();
    assert_eq!(ping["body"], "Ping from Sara");
    assert_eq!(ping["link"], "/app/pings/1");
    let broadcast = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["source"] == "broadcast")
        .unwrap()
        .clone();
    assert_eq!(broadcast["kind"], "announcement");

    // A staff message is stored under the catalog's staff-message key.
    let (st, v) = call(
        &staff,
        "POST",
        "/api/v1/admin/notifications/send",
        &[("idempotency-key", "k-1")],
        Some(
            json!({"user_ids": [uid(2)], "title": "Hello", "body": "Plain note",
            "reason": "Follow-up"}),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let kind: String =
        sqlx::query_scalar("SELECT kind FROM inbox.notifications WHERE user_id = $1")
            .bind(uid(2))
            .fetch_one(t.db().pool())
            .await
            .unwrap();
    assert_eq!(kind, "direct");
    let (_, v) = call(
        &guest,
        "GET",
        "/api/v1/notifications?page_size=100",
        &[],
        None,
    )
    .await;
    assert!(
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["kind"] == "direct" && n["body"] == "Plain note")
    );
}

/// The one link rule on every write path: broadcast create and update, and app-planned items.
async fn link_rule_holds<C: InboxCatalog>(audience: &str, kind: C::Kind) {
    let t = TestDb::new(&[&mod_inbox::MIGRATIONS]).await;
    let staff = router::<C>(&t, uid(900), &[MANAGE]);
    let p = C::LINK_PREFIX;
    let body = |link: &str| json!({"audience": audience, "title": "T", "body": "B", "link": link});
    let (st, v) = call(&staff, "POST", BASE, &[], Some(body(&format!("{p}ok")))).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let id = v["id"].as_str().unwrap().to_owned();
    let at_limit = format!("{p}{}", "a".repeat(500 - p.len()));
    let over = format!("{at_limit}a");
    for bad in hostile(p).iter().chain([&over]) {
        let (st, v) = call(&staff, "POST", BASE, &[], Some(body(bad))).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "create {bad}");
        assert!(v["error"]["fields"]["link"].is_array(), "create {bad}");
        let (st, v) = call(
            &staff,
            "PATCH",
            &format!("{BASE}/{id}"),
            &[],
            Some(json!({"link": bad})),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "update {bad}");
        assert!(v["error"]["fields"]["link"].is_array(), "update {bad}");
    }
    let (st, v) = call(&staff, "POST", BASE, &[], Some(body(&at_limit))).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let (st, v) = call(
        &staff,
        "PATCH",
        &format!("{BASE}/{id}"),
        &[],
        Some(json!({"link": at_limit})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");

    // App-planned items: a refused link is not stored, the item is.
    let mut links: Vec<String> = hostile(p);
    links.push(over);
    let plans: Vec<NewNotification<C::Kind>> = links
        .iter()
        .enumerate()
        .map(|(i, l)| NewNotification {
            user_id: uid(1),
            kind,
            params: json!({}),
            link: Some(l.clone()),
            dedupe_key: format!("bad:{i}"),
        })
        .chain([NewNotification {
            user_id: uid(1),
            kind,
            params: json!({}),
            link: Some(format!("{p}fine")),
            dedupe_key: "good".to_owned(),
        }])
        .collect();
    assert!(
        mod_inbox::insert_plans::<C>(t.db().pool(), plans)
            .await
            .unwrap()
    );
    let stored: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT dedupe_key, link FROM inbox.notifications ORDER BY dedupe_key")
            .fetch_all(t.db().pool())
            .await
            .unwrap();
    assert_eq!(stored.len(), links.len() + 1);
    for (key, link) in stored {
        if key == "good" {
            assert_eq!(link, Some(format!("{p}fine")));
        } else {
            assert_eq!(link, None, "{key}");
        }
    }
}

#[tokio::test]
async fn link_rule_on_every_write_path_for_the_shop() {
    link_rule_holds::<support::Catalog>("all", support::NotificationKind::InvoicePaid).await;
}

#[tokio::test]
async fn link_rule_on_every_write_path_for_another_prefix() {
    link_rule_holds::<Toy>("everyone", Kind::Ping).await;
}
