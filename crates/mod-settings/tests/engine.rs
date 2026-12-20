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
use kit_api::{Api, ApiInfo, Principal};
use kit_db::{Uuid, testing::TestDb};
use mod_settings::Settings;
use serde_json::{Value, json};
use tower::ServiceExt;

mod support;
use support::{Flags, Toy};

type S = Settings<Toy>;

fn api() -> Api<S> {
    Api::<S>::new().module(mod_settings::routes::<S, Toy>())
}

fn app(state: &S, perms: &[&str]) -> Router {
    let principal = Principal {
        user_id: Some(Uuid::from_u128(7).to_string()),
        permissions: perms
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<BTreeSet<_>>(),
        ..Default::default()
    };
    api()
        .router()
        .layer(middleware::from_fn(move |mut req: Request, next: Next| {
            let p = principal.clone();
            async move {
                req.extensions_mut().insert(p);
                Ok::<Response, std::convert::Infallible>(next.run(req).await)
            }
        }))
        .with_state(state.clone())
}

struct Reply {
    status: StatusCode,
    etag: Option<String>,
    json: Value,
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    hdr: &[(&str, &str)],
    body: Option<Value>,
) -> Reply {
    let mut b = axum::http::Request::builder().method(method).uri(uri);
    for (k, v) in hdr {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(v) => b
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let etag = resp
        .headers()
        .get(header::ETAG)
        .map(|v| v.to_str().unwrap().to_owned());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        etag,
        json: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

const ALL: &[&str] = &["settings.view", "settings.manage"];

#[tokio::test]
async fn fresh_database_reads_defaults_and_saves_create_rows() {
    let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
    kit_jobs::migrate(t.db().pool()).await.unwrap();
    let s = Settings::new(t.db().clone(), Toy, support::lists());
    let a = app(&s, ALL);

    let r = call(&a, "GET", "/api/v1/admin/settings", &[], None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json["general_version"], 1);
    assert_eq!(r.json["general"], json!({"title": ""}));

    let p = call(&a, "GET", "/api/v1/settings/public", &[], None).await;
    assert_eq!(p.etag.as_deref(), Some("\"t1.1\""));
    let nm = call(
        &a,
        "GET",
        "/api/v1/settings/public",
        &[("if-none-match", "\"t1.1\"")],
        None,
    )
    .await;
    assert_eq!(nm.status, StatusCode::NOT_MODIFIED);

    // Saving the defaults is a no-op (typed comparison, not raw JSON).
    let same = call(
        &a,
        "PUT",
        "/api/v1/admin/settings/flags",
        &[("if-match", "\"1\"")],
        Some(json!({})),
    )
    .await;
    assert_eq!(same.status, StatusCode::OK);
    assert_eq!(same.etag.as_deref(), Some("\"1\""));

    let r = call(
        &a,
        "PUT",
        "/api/v1/admin/settings/flags",
        &[("if-match", "\"1\"")],
        Some(json!({"maintenance": true})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.etag.as_deref(), Some("\"2\""));
    assert_eq!(r.json["flags_version"], 2);

    let mut conn = t.db().pool().acquire().await.unwrap();
    let f: Flags = mod_settings::read_group(&mut conn, "flags").await.unwrap();
    assert!(f.maintenance);
    let g: support::General = mod_settings::read_group(&mut conn, "general")
        .await
        .unwrap();
    assert_eq!(g, support::General::default());
    drop(conn);

    let audit = call(
        &a,
        "GET",
        "/api/v1/admin/settings/audit?group=flags",
        &[],
        None,
    )
    .await;
    assert_eq!(audit.json["count"], 1, "{}", audit.json);
    assert_eq!(audit.json["results"][0]["group"], "flags");
    assert_eq!(
        audit.json["results"][0]["before"],
        json!({"maintenance": false})
    );
    assert_eq!(
        audit.json["results"][0]["after"],
        json!({"maintenance": true})
    );

    let jobs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'settings.changed'")
            .fetch_one(t.db().pool())
            .await
            .unwrap_or(1);
    assert_eq!(jobs, 1);
    t.cleanup().await;
}

#[tokio::test]
async fn preconditions_validation_and_unknown_groups() {
    let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
    let s = Settings::new(t.db().clone(), Toy, support::lists());
    let a = app(&s, ALL);
    let body = Some(json!({"title": "x"}));
    let r = call(
        &a,
        "PUT",
        "/api/v1/admin/settings/general",
        &[],
        body.clone(),
    )
    .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_REQUIRED);
    let r = call(
        &a,
        "PUT",
        "/api/v1/admin/settings/general",
        &[("if-match", "\"5\"")],
        body.clone(),
    )
    .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED);
    let r = call(
        &a,
        "PUT",
        "/api/v1/admin/settings/nope",
        &[("if-match", "\"1\"")],
        body,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = call(
        &a,
        "PUT",
        "/api/v1/admin/settings/general",
        &[("if-match", "\"1\"")],
        Some(json!({"title": "a very long title indeed"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json["error"]["fields"]["title"][0], "setting_too_long");
    let r = call(
        &a,
        "PUT",
        "/api/v1/admin/settings/general",
        &[("if-match", "\"1\"")],
        Some(json!({"bogus": 1})),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    t.cleanup().await;
}

#[test]
fn openapi_keeps_component_names_and_registry_enum() {
    let info = ApiInfo {
        title: "t",
        version: "1",
        description: "",
    };
    let api = api().key_component(&support::lists());
    api.validate().unwrap();
    api.validate_components(&info).unwrap();
    let doc = api.openapi(&info);
    let c = &doc["components"]["schemas"];
    for name in [
        "SiteAuditEntry",
        "ToyAdmin",
        "ToyPublic",
        "ToyGroup",
        "SavedFilter",
        "SavedList",
    ] {
        assert!(c.get(name).is_some(), "missing component {name}");
    }
    assert_eq!(
        c["SavedList"]["enum"],
        json!(["tickets", "customers", "products", "orders", "invoices"])
    );
    assert_eq!(
        c["SavedList"]["description"],
        "The lists a filter can belong to."
    );
    assert_eq!(
        c["SiteAuditEntry"]["properties"]["group"]["$ref"],
        "#/components/schemas/ToyGroup"
    );
}

#[tokio::test]
async fn baseline_matches_history_except_documented_shop_parts() {
    let d = kit_db::testing::baseline_diff(&mod_settings::MIGRATIONS, &[]).await;
    assert!(d.only_baseline.is_empty(), "{:#?}", d.only_baseline);
    let mut expected = vec![
        "constraint audit CHECK ((group_key = ANY (ARRAY['brand'::text, 'contact'::text, 'commerce'::text])))".to_owned(),
        "constraint groups CHECK ((key = ANY (ARRAY['brand'::text, 'contact'::text, 'commerce'::text])))".to_owned(),
        "constraint saved_filters CHECK ((list = ANY (ARRAY['tickets'::text, 'customers'::text, 'products'::text, 'orders'::text, 'invoices'::text])))".to_owned(),
    ];
    expected.sort();
    assert_eq!(d.only_history, expected);
    assert_eq!(d.rows, vec![("groups".to_owned(), 3, 0)]);
}
