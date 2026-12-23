//! Settings groups through the API: validation, versions, history and migrations.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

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
use ports::audit::{AuditFilter, AuditSource as _};
use serde_json::{Value, json};
use sqlx::Connection as _;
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
    // It leaves no trace of a save.
    let after = call(&a, "GET", "/api/v1/admin/settings", &[], None).await;
    assert_eq!(after.json, r.json);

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

    // The panel's trail names the group and the changed keys, never the values.
    let mut conn = t.db().pool().acquire().await.unwrap();
    let entries = mod_settings::AuditService
        .entries(&mut conn, &AuditFilter::default(), None, 10)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].action, "settings.update");
    assert_eq!(entries[0].actor_id, Some(Uuid::from_u128(7)));
    let summary = &entries[0].summary;
    assert!(
        summary.contains("flags") && summary.contains("maintenance"),
        "{summary}"
    );
    assert!(
        !summary.contains("true") && !summary.contains("false"),
        "{summary}"
    );

    let events: Vec<Value> =
        sqlx::query_scalar("SELECT payload FROM kit_jobs.jobs WHERE kind = 'settings.changed'")
            .fetch_all(t.db().pool())
            .await
            .unwrap();
    assert_eq!(events, [json!({"group": "flags"})]);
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
    let public = &doc["paths"]["/api/v1/settings/public"]["get"]["responses"];
    assert!(public.get("304").is_some(), "{public}");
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
        "constraint audit.audit_group_key_check CHECK ((group_key = ANY (ARRAY['brand'::text, 'contact'::text, 'commerce'::text])))".to_owned(),
        "constraint groups.groups_key_check CHECK ((key = ANY (ARRAY['brand'::text, 'contact'::text, 'commerce'::text])))".to_owned(),
        "constraint saved_filters.saved_filters_list_check CHECK ((list = ANY (ARRAY['tickets'::text, 'customers'::text, 'products'::text, 'orders'::text, 'invoices'::text])))".to_owned(),
    ];
    expected.sort();
    assert_eq!(d.only_history, expected);
    assert_eq!(d.rows, vec![("groups".to_owned(), 3, 0)]);
}

/// Names one staff member; `fail` makes its statement fail in the database.
struct Names {
    fail: bool,
    /// Whether the last lookup ran inside a transaction.
    in_transaction: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl ports::users::UserDirectoryPort for Names {
    async fn summaries(
        &self,
        conn: &mut sqlx::PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<ports::users::UserSummary>, ports::PortError> {
        self.in_transaction
            .store(conn.is_in_transaction(), Ordering::Relaxed);
        let sql = if self.fail { "SELECT 1/0" } else { "SELECT 1" };
        sqlx::query(sql).execute(&mut *conn).await?;
        Ok(ids
            .iter()
            .map(|id| ports::users::UserSummary {
                id: *id,
                created_at: chrono::Utc::now(),
                status: "active".into(),
                verified_phone: None,
                display_name: Some("Sara".into()),
                verified_email: None,
            })
            .collect())
    }

    async fn locale(
        &self,
        _c: &mut sqlx::PgConnection,
        _u: Uuid,
    ) -> Result<Option<String>, ports::PortError> {
        Ok(None)
    }

    async fn staff_with_permission(
        &self,
        _c: &mut sqlx::PgConnection,
        _p: &str,
    ) -> Result<Vec<ports::users::StaffMember>, ports::PortError> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn staff_names_use_the_request_connection_and_never_break_the_save() {
    let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
    kit_jobs::migrate(t.db().pool()).await.unwrap();
    // One connection: taking a second one while the transaction is open would time out.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(3))
        .connect_with(t.connect_options())
        .await
        .unwrap();
    let in_transaction = Arc::new(AtomicBool::new(false));
    for (fail, etag, title, name) in [
        (false, "\"1\"", "a", json!("Sara")),
        (true, "\"2\"", "b", Value::Null),
    ] {
        let s = Settings::new(kit_db::Db::from_pool(pool.clone()), Toy, support::lists())
            .with_user_directory(Arc::new(Names {
                fail,
                in_transaction: in_transaction.clone(),
            }));
        let a = app(&s, ALL);
        let r = call(
            &a,
            "PUT",
            "/api/v1/admin/settings/general",
            &[("if-match", etag)],
            Some(json!({"title": title})),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        assert_eq!(r.json["general_by"], name);
        assert!(in_transaction.load(Ordering::Relaxed));
        let r = call(&a, "GET", "/api/v1/admin/settings", &[], None).await;
        assert_eq!(r.json["general"], json!({"title": title}));
        assert_eq!(r.json["general_by"], name);
        // A read costs no BEGIN and COMMIT around the lookup.
        assert!(!in_transaction.load(Ordering::Relaxed));
    }
}

#[tokio::test]
async fn the_change_history_cannot_be_rewritten() {
    let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
    kit_db::sqlx::query(
        "INSERT INTO settings.audit (id, group_key, actor_id, before, after)
         VALUES ($1, 'g', $1, '{}', '{}')",
    )
    .bind(Uuid::from_u128(1))
    .execute(t.db().pool())
    .await
    .unwrap();
    for sql in [
        "UPDATE settings.audit SET group_key = 'x'",
        "DELETE FROM settings.audit",
        "TRUNCATE settings.audit",
    ] {
        let e = kit_db::sqlx::query(sql)
            .execute(t.db().pool())
            .await
            .unwrap_err();
        assert!(e.to_string().contains("append-only"), "{sql}: {e}");
    }
}

const ADMIN: &str = "/api/v1/admin/settings";

#[tokio::test]
async fn staff_routes_need_their_permission() {
    let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
    let s = Settings::new(t.db().clone(), Toy, support::lists());
    let audit = format!("{ADMIN}/audit");
    let flags = format!("{ADMIN}/flags");
    let put = async |perms: &[&str]| {
        call(
            &app(&s, perms),
            "PUT",
            &flags,
            &[("if-match", "\"1\"")],
            Some(json!({"maintenance": true})),
        )
        .await
        .status
    };
    // Each permission opens its own routes only.
    for perms in [&[][..], &["admin.access"], &["settings.manage"]] {
        for uri in [ADMIN, audit.as_str()] {
            let r = call(&app(&s, perms), "GET", uri, &[], None).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{uri} {perms:?}");
        }
    }
    for perms in [&[][..], &["admin.access"], &["settings.view"]] {
        assert_eq!(put(perms).await, StatusCode::FORBIDDEN, "{perms:?}");
    }
    let rows: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM settings.audit")
        .fetch_one(t.db().pool())
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn of_two_concurrent_saves_of_one_version_only_one_wins() {
    let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
    kit_jobs::migrate(t.db().pool()).await.unwrap();
    let s = Settings::new(t.db().clone(), Toy, support::lists());
    let a = app(&s, ALL);
    let uri = format!("{ADMIN}/general");
    let save = async |title: &str| {
        call(
            &a,
            "PUT",
            &uri,
            &[("if-match", "\"1\"")],
            Some(json!({"title": title})),
        )
        .await
    };
    let (x, y) = tokio::join!(save("x"), save("y"));
    let mut statuses = [x.status, y.status];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::PRECONDITION_FAILED]);
    let winner = if x.status == StatusCode::OK { "x" } else { "y" };
    let r = call(&a, "GET", ADMIN, &[], None).await;
    assert_eq!(r.json["general"]["title"], winner);
    assert_eq!(r.json["general_version"], 2);
    let r = call(&a, "GET", &format!("{ADMIN}/audit"), &[], None).await;
    assert_eq!(r.json["count"], 1);
}

/// Records every event's fields as text.
struct Log(std::sync::Arc<std::sync::Mutex<String>>);

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Text<'a>(&'a mut String);
        impl tracing::field::Visit for Text<'_> {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                use std::fmt::Write;
                let _ = writeln!(self.0, "{f}={v:?}");
            }
        }
        event.record(&mut Text(&mut self.0.lock().unwrap()));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn an_unreadable_stored_document_can_be_replaced() {
    let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
    kit_jobs::migrate(t.db().pool()).await.unwrap();
    let broken = json!({"maintenance": "stored-value"});
    kit_db::sqlx::query(
        "INSERT INTO settings.groups (key, value, version) VALUES ('flags', $1, 3)",
    )
    .bind(&broken)
    .execute(t.db().pool())
    .await
    .unwrap();
    let s = Settings::new(t.db().clone(), Toy, support::lists());
    let a = app(&s, ALL);
    let log = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    // With one subscriber alive, a line first reached by another test's thread is switched off for all.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let guard = tracing::subscriber::set_default(Log(log.clone()));

    // Only staff see defaults in its place, and are told so.
    let r = call(&a, "GET", "/api/v1/settings/public", &[], None).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
    let r = call(&a, "GET", ADMIN, &[], None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json["broken_groups"], json!(["flags"]));
    let mut conn = t.db().pool().acquire().await.unwrap();
    let e = mod_settings::read_group::<Flags>(&mut conn, "flags")
        .await
        .unwrap_err();
    assert!(!e.to_string().contains("stored-value"), "{e}");
    drop(conn);

    let uri = format!("{ADMIN}/flags");
    let fixed = json!({"maintenance": true});
    for (version, status) in [
        ("\"2\"", StatusCode::PRECONDITION_FAILED),
        ("\"3\"", StatusCode::OK),
    ] {
        let hdr = [("if-match", version)];
        let r = call(&a, "PUT", &uri, &hdr, Some(fixed.clone())).await;
        assert_eq!(r.status, status, "{}", r.json);
    }
    drop(guard);

    let r = call(&a, "GET", ADMIN, &[], None).await;
    assert_eq!(r.json["flags"], fixed);
    assert_eq!(r.json["flags_version"], 4);
    let r = call(&a, "GET", &format!("{ADMIN}/audit"), &[], None).await;
    assert_eq!(r.json["results"][0]["before"], broken);
    assert_eq!(r.json["results"][0]["after"], fixed);
    let log = log.lock().unwrap();
    assert!(log.contains("does not fit its type"), "{log}");
    assert!(!log.contains("stored-value"), "{log}");
}

#[tokio::test]
async fn a_document_with_a_nul_character_is_a_field_error() {
    let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
    let s = Settings::new(t.db().clone(), Toy, support::lists());
    let r = call(
        &app(&s, ALL),
        "PUT",
        &format!("{ADMIN}/general"),
        &[("if-match", "\"1\"")],
        Some(json!({"title": "a\u{0}b"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.json);
    // The kit has texts for this code and answers in Persian unless asked otherwise.
    let text = kit_http::i18n::KIT_FIELD_MESSAGES
        .iter()
        .find(|m| m.code == "field_invalid")
        .unwrap()
        .fa;
    assert_eq!(r.json["error"]["fields"]["title"][0], text);
}

/// A maintenance switch must reach visitors within the promised minute.
#[tokio::test]
async fn no_cache_may_serve_public_settings_for_more_than_a_minute() {
    let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
    let s = Settings::new(t.db().clone(), Toy, support::lists());
    for tag in ["\"other\"", "\"t1.1\""] {
        let req = axum::http::Request::builder()
            .uri("/api/v1/settings/public")
            .header(header::IF_NONE_MATCH, tag)
            .body(Body::empty())
            .unwrap();
        let resp = app(&s, &[]).oneshot(req).await.unwrap();
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=60"
        );
    }
}

#[tokio::test]
async fn two_broken_groups_are_repaired_one_after_the_other() {
    let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
    kit_jobs::migrate(t.db().pool()).await.unwrap();
    kit_db::sqlx::query(
        r#"INSERT INTO settings.groups (key, value, version)
           VALUES ('general', '{"title": 7}', 5), ('flags', '{"maintenance": "x"}', 3)"#,
    )
    .execute(t.db().pool())
    .await
    .unwrap();
    let s = Settings::new(t.db().clone(), Toy, support::lists());
    let a = app(&s, ALL);

    let r = call(&a, "GET", ADMIN, &[], None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["broken_groups"], json!(["general", "flags"]));
    assert_eq!(r.json["general"], json!({"title": ""}));
    assert_eq!(r.json["general_version"], 5);
    assert_eq!(r.json["flags_version"], 3);

    let r = call(
        &a,
        "PUT",
        &format!("{ADMIN}/flags"),
        &[("if-match", "\"3\"")],
        Some(json!({"maintenance": true})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.etag.as_deref(), Some("\"4\""));
    assert_eq!(r.json["broken_groups"], json!(["general"]));
    let r = call(&a, "GET", ADMIN, &[], None).await;
    assert_eq!(r.json["flags"], json!({"maintenance": true}), "stored");

    let r = call(
        &a,
        "PUT",
        &format!("{ADMIN}/general"),
        &[("if-match", "\"5\"")],
        Some(json!({"title": "b"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert!(r.json.get("broken_groups").is_none(), "{}", r.json);
    let r = call(&a, "GET", "/api/v1/settings/public", &[], None).await;
    assert_eq!(r.json, json!({"title": "b", "maintenance": true}));
}

#[test]
fn the_repair_marker_is_an_optional_documented_field() {
    let info = ApiInfo {
        title: "t",
        version: "1",
        description: "",
    };
    let doc = api().openapi(&info);
    let view = &doc["components"]["schemas"]["ToyAdmin"];
    assert_eq!(
        view["properties"]["broken_groups"]["items"]["$ref"],
        "#/components/schemas/ToyGroup"
    );
    assert!(view["properties"]["general_version"].is_object());
    let required = view["required"].as_array().unwrap();
    assert!(!required.contains(&json!("broken_groups")), "{required:?}");
}

#[tokio::test]
async fn the_change_history_filters_orders_and_ends() {
    let t = TestDb::new(&[&mod_settings::MIGRATIONS]).await;
    // `gone` is a group the app no longer has.
    for (id, group, actor) in [
        (1, "flags", 7),
        (2, "general", 8),
        (3, "flags", 8),
        (4, "gone", 8),
    ] {
        kit_db::sqlx::query(
            "INSERT INTO settings.audit (id, group_key, actor_id, before, after, at)
             VALUES ($1, $2, $3, '{}', '{}', '2026-01-01T00:00:00Z'::timestamptz + $4 * interval '1 s')",
        )
        .bind(Uuid::from_u128(id))
        .bind(group)
        .bind(Uuid::from_u128(actor))
        .bind(i32::try_from(id).unwrap())
        .execute(t.db().pool())
        .await
        .unwrap();
    }
    let s = Settings::new(t.db().clone(), Toy, support::lists());
    let a = app(&s, ALL);
    let eight = Uuid::from_u128(8);
    for (query, count, want) in [
        (String::new(), 3, vec![3, 2, 1]),
        ("ordering=-at".into(), 3, vec![3, 2, 1]),
        ("ordering=at".into(), 3, vec![1, 2, 3]),
        (format!("actor_id={eight}"), 2, vec![3, 2]),
        (format!("actor_id={eight}&group=flags"), 1, vec![3]),
        ("group=flags&ordering=at".into(), 2, vec![1, 3]),
        ("page=2&page_size=2".into(), 3, vec![1]),
        (format!("actor_id={}", Uuid::from_u128(9)), 0, vec![]),
    ] {
        let r = call(&a, "GET", &format!("{ADMIN}/audit?{query}"), &[], None).await;
        assert_eq!(r.status, StatusCode::OK, "{query}: {}", r.json);
        let ids: Vec<u128> = r.json["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap().parse::<Uuid>().unwrap().as_u128())
            .collect();
        assert_eq!(ids, want, "{query}");
        assert_eq!(r.json["count"], count, "{query}");
    }
    for (query, status) in [
        ("page=3&page_size=2", StatusCode::NOT_FOUND),
        ("ordering=actor", StatusCode::UNPROCESSABLE_ENTITY),
        ("actor_id=me", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let r = call(&a, "GET", &format!("{ADMIN}/audit?{query}"), &[], None).await;
        assert_eq!(r.status, status, "{query}: {}", r.json);
    }
}

#[test]
fn every_documented_example_fits_its_schema() {
    Api::<S>::new()
        .module(mod_settings::routes::<S, Toy>())
        .validate_examples(&kit_api::ApiInfo {
            title: "t",
            version: "1",
            description: "",
        })
        .expect("examples");
}
