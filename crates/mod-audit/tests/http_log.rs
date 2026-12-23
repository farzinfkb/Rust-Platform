#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]
//! The HTTP-level log of mutating calls through the audit API: the permission gate, fields,
//! filters, keyset paging over ties, append-only storage.

use std::time::Duration;

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::{Uuid, new_id, sqlx, testing::TestDb};
use mod_audit::{Audit, HttpLog, HttpRecord};
use serde_json::Value;
use tower::ServiceExt;

async fn fake_auth(mut req: Request, next: Next) -> Response {
    let perms: Option<String> = req
        .headers()
        .get("x-test-perms")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    if let Some(p) = perms {
        req.extensions_mut().insert(Principal {
            user_id: Some(new_id().to_string()),
            permissions: p
                .split(',')
                .filter(|p| !p.is_empty())
                .map(String::from)
                .collect(),
            ..Default::default()
        });
    }
    next.run(req).await
}

fn t(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

fn rec(
    who: Uuid,
    kind: &'static str,
    method: &'static str,
    route: &str,
    status: u16,
    at: &str,
) -> HttpRecord {
    HttpRecord {
        id: new_id(),
        at: t(at),
        principal_id: who,
        principal_kind: kind,
        method,
        route: route.into(),
        status,
        duration_ms: 12,
        request_id: "req-1".into(),
        ip_prefix: Some("203.0.113.0/24".into()),
    }
}

async fn env() -> (TestDb, Router, HttpLog) {
    let db = TestDb::new(&[&mod_audit::MIGRATIONS]).await;
    let audit = Audit::new(db.db().clone(), vec![]);
    let app = Api::<Audit>::new()
        .module(mod_audit::routes())
        .router()
        .layer(middleware::from_fn(fake_auth))
        .with_state(audit);
    let log = HttpLog::start(db.db().clone(), "x-real-ip");
    (db, app, log)
}

async fn get(app: &Router, perms: Option<&str>, path: &str) -> (StatusCode, Value) {
    let mut b = axum::http::Request::builder().uri(path);
    if let Some(p) = perms {
        b = b.header("x-test-perms", p);
    }
    let resp = app
        .clone()
        .oneshot(b.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let st = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn list(app: &Router, q: &str) -> Value {
    let (s, v) = get(
        app,
        Some("audit.view"),
        &format!("/api/v1/admin/audit/http?{q}"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{q}: {v}");
    v
}

async fn wait_rows(db: &TestDb, n: i64) {
    for _ in 0..100 {
        let have: i64 = sqlx::query_scalar("SELECT count(*) FROM audit.http_log")
            .fetch_one(db.db().pool())
            .await
            .unwrap();
        if have >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("rows did not arrive");
}

#[tokio::test]
async fn the_route_needs_audit_view() {
    let (_db, app, _log) = env().await;
    let path = "/api/v1/admin/audit/http";
    assert_eq!(get(&app, None, path).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        get(&app, Some("orders.assign"), path).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(get(&app, Some("audit.view"), path).await.0, StatusCode::OK);
}

/// The filter takes back every route the log shows: a catch-all one, as long as the column allows.
#[tokio::test]
async fn the_route_filter_takes_what_the_log_shows() {
    let (db, app, log) = env().await;
    let long = format!("/api/v1/{}/{{*path}}", "f".repeat(184));
    assert_eq!(long.len(), 200);
    log.record(rec(
        new_id(),
        "token",
        "PUT",
        &long,
        200,
        "2026-12-01T09:00:00Z",
    ));
    wait_rows(&db, 1).await;
    let found = list(&app, &format!("route={long}")).await;
    assert_eq!(found["results"][0]["route"], long.as_str());
}

#[tokio::test]
async fn rows_filters_and_paging() {
    let (db, app, log) = env().await;
    let (sara, ali) = (new_id(), new_id());
    // Three rows share one instant: paging must neither repeat nor skip across them.
    let same = "2026-12-19T10:00:00Z";
    log.record(rec(
        sara,
        "staff",
        "PATCH",
        "/api/v1/admin/orders/{id}",
        200,
        same,
    ));
    log.record(rec(
        sara,
        "staff",
        "POST",
        "/api/v1/admin/orders/{id}/notes",
        201,
        same,
    ));
    log.record(rec(
        sara,
        "staff",
        "DELETE",
        "/api/v1/admin/media/{id}",
        500,
        same,
    ));
    log.record(rec(
        ali,
        "customer",
        "POST",
        "/api/v1/cart/lines",
        422,
        "2026-12-19T09:00:00Z",
    ));
    log.record(rec(
        ali,
        "token",
        "PUT",
        "/api/v1/reseller/orders/{id}",
        404,
        "2026-12-18T09:00:00Z",
    ));
    wait_rows(&db, 5).await;

    let all = list(&app, "").await;
    assert_eq!(all["results"].as_array().unwrap().len(), 5);
    assert!(all.get("next_cursor").is_none());
    let first = &all["results"][0];
    for k in [
        "id",
        "at",
        "principal_id",
        "principal_kind",
        "method",
        "route",
        "status",
        "duration_ms",
        "request_id",
        "ip_prefix",
    ] {
        assert!(first.get(k).is_some(), "missing {k}");
    }
    // Nothing else is exposed: no body, query or header fields.
    assert_eq!(first.as_object().unwrap().len(), 10);

    // Every page size walks the same 5 rows once.
    let expected: Vec<String> = all["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect();
    for size in 1..=4 {
        let mut seen = Vec::new();
        let mut cursor = String::new();
        loop {
            let v = list(&app, &format!("limit={size}{cursor}")).await;
            seen.extend(
                v["results"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["id"].as_str().unwrap().to_owned()),
            );
            match v["next_cursor"].as_str() {
                Some(c) => cursor = format!("&cursor={c}"),
                None => break,
            }
        }
        assert_eq!(seen, expected, "page size {size}");
    }

    let n = |v: &Value| v["results"].as_array().unwrap().len();
    assert_eq!(n(&list(&app, &format!("principal={sara}")).await), 3);
    assert_eq!(n(&list(&app, &format!("principal={ali}")).await), 2);
    assert_eq!(n(&list(&app, "kind=token").await), 1);
    assert_eq!(n(&list(&app, "route=/api/v1/admin/orders").await), 2);
    assert_eq!(
        n(&list(&app, "route=/api/v1/admin/orders/%7Bid%7D").await),
        2
    );
    assert_eq!(n(&list(&app, "method=delete").await), 1);
    assert_eq!(n(&list(&app, "status=5xx").await), 1);
    assert_eq!(n(&list(&app, "status=4xx").await), 2);
    assert_eq!(n(&list(&app, "status=201").await), 1);
    assert_eq!(n(&list(&app, "from=2026-12-19T00:00:00Z").await), 4);
    assert_eq!(
        n(&list(&app, "from=2026-12-19T00:00:00Z&to=2026-12-19T09:30:00Z").await),
        1
    );
    assert_eq!(
        n(&list(&app, &format!("principal={sara}&status=2xx&method=POST")).await),
        1
    );

    for bad in [
        "limit=0",
        "limit=201",
        "cursor=zzz",
        "kind=admin",
        "method=GET",
        "status=700",
        "status=x",
        "route=orders",
        "route=/a%20b",
        "principal=nope",
        "from=2026-12-19T10:00:00Z&to=2026-12-19T09:00:00Z",
        "from=%2B12345-01-01T00:00:00Z",
        "to=%2B12345-01-01T00:00:00Z",
    ] {
        let (s, _) = get(
            &app,
            Some("audit.view"),
            &format!("/api/v1/admin/audit/http?{bad}"),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
}

#[tokio::test]
async fn the_table_is_append_only() {
    let (db, _app, log) = env().await;
    log.record(rec(
        new_id(),
        "staff",
        "POST",
        "/api/v1/x",
        200,
        "2026-12-19T10:00:00Z",
    ));
    wait_rows(&db, 1).await;
    for sql in [
        "UPDATE audit.http_log SET status = 500",
        "DELETE FROM audit.http_log",
    ] {
        let err = sqlx::query(sql).execute(db.db().pool()).await.unwrap_err();
        assert!(err.to_string().contains("append-only"), "{sql}: {err}");
    }
}

#[tokio::test]
async fn shutdown_writes_every_queued_record_and_refuses_later_ones() {
    let db = TestDb::new(&[&mod_audit::MIGRATIONS]).await;
    let log = HttpLog::start(db.db().clone(), "x-real-ip");
    let who = new_id();
    for i in 0..450 {
        log.record(rec(
            who,
            "staff",
            "POST",
            &format!("/api/v1/x/{i}"),
            200,
            "2026-12-01T10:00:00Z",
        ));
    }
    log.shutdown(Duration::from_secs(10)).await;
    // No waiting: every queued record is in the table once shutdown returns.
    let have: i64 = sqlx::query_scalar("SELECT count(*) FROM audit.http_log")
        .fetch_one(db.db().pool())
        .await
        .unwrap();
    assert_eq!(have, 450);
    assert_eq!(log.dropped(), 0);

    log.record(rec(
        who,
        "staff",
        "POST",
        "/api/v1/late",
        200,
        "2026-12-01T10:00:00Z",
    ));
    assert_eq!(log.dropped(), 1);
    // A second call, from another clone, returns at once.
    log.clone().shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn shutdown_without_a_writer_returns_at_once() {
    let (log, _rx) = HttpLog::channel(4, "x-real-ip");
    log.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn one_refused_record_does_not_take_its_batch_along() {
    let (db, _app, log) = env().await;
    let who = new_id();
    let at = "2026-01-01T00:00:00Z";
    // Longer than the column allows.
    log.record(rec(who, "staff", "POST", &"/x".repeat(200), 200, at));
    for _ in 0..5 {
        log.record(rec(who, "staff", "POST", "/ok", 200, at));
    }
    log.shutdown(std::time::Duration::from_secs(10)).await;
    wait_rows(&db, 5).await;
    assert_eq!(log.failed(), 1);
}

#[tokio::test]
async fn the_log_cannot_be_changed_deleted_or_truncated() {
    let (db, _app, log) = env().await;
    log.record(rec(
        new_id(),
        "staff",
        "POST",
        "/ok",
        200,
        "2026-01-01T00:00:00Z",
    ));
    wait_rows(&db, 1).await;
    for sql in [
        "UPDATE audit.http_log SET status = 500",
        "DELETE FROM audit.http_log",
        "TRUNCATE audit.http_log",
    ] {
        let e = sqlx::query(sql).execute(db.db().pool()).await.unwrap_err();
        assert!(e.to_string().contains("append-only"), "{sql}: {e}");
    }
}

/// Makes inserts fail with SQLSTATE `code` until the returned statement is run.
async fn break_inserts(db: &TestDb, code: &str) -> &'static str {
    for sql in [
        format!(
            "CREATE FUNCTION audit.broken() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'broken' USING ERRCODE = '{code}'; END $$"
        ),
        "CREATE TRIGGER broken BEFORE INSERT ON audit.http_log
             FOR EACH STATEMENT EXECUTE FUNCTION audit.broken()"
            .to_owned(),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(db.db().pool())
            .await
            .unwrap();
    }
    "DROP TRIGGER broken ON audit.http_log"
}

fn plain() -> HttpRecord {
    let at = "2026-01-01T00:00:00Z";
    rec(new_id(), "staff", "POST", "/ok", 200, at)
}

#[tokio::test]
async fn a_short_outage_loses_nothing() {
    // The server is starting up or shutting down; it is a standby and not promoted yet.
    for code in ["57P03", "25006"] {
        let (db, _app, log) = env().await;
        let repair = break_inserts(&db, code).await;
        for _ in 0..300 {
            log.record(plain());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        sqlx::query(repair).execute(db.db().pool()).await.unwrap();
        log.shutdown(Duration::from_secs(20)).await;
        wait_rows(&db, 300).await;
        assert_eq!((log.failed(), log.dropped()), (0, 0), "{code}");
    }
}

#[tokio::test]
async fn an_outage_does_not_hold_up_the_shutdown() {
    let (db, _app, log) = env().await;
    break_inserts(&db, "57P03").await;
    for _ in 0..300 {
        log.record(plain());
    }
    // Long enough for the writer to be waiting between two tries.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let started = std::time::Instant::now();
    log.shutdown(Duration::from_secs(60)).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(log.failed(), 300);
}

#[tokio::test]
async fn records_a_shutdown_leaves_behind_are_counted() {
    let (db, _app, log) = env().await;
    let mut blocker = db.db().pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE audit.http_log IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    // More than a batch: one insert waits for the lock, the rest is still queued.
    for _ in 0..450 {
        log.record(plain());
    }
    db.wait_for_locks(1).await;
    log.shutdown(Duration::from_millis(100)).await;
    assert_eq!((log.failed(), log.dropped()), (450, 0));
    log.record(plain());
    assert_eq!((log.failed(), log.dropped()), (450, 1));
}

#[tokio::test]
async fn a_failure_that_will_not_pass_is_not_retried() {
    let (db, _app, log) = env().await;
    // 42501: insufficient privilege.
    break_inserts(&db, "42501").await;
    log.record(plain());
    for _ in 0..100 {
        if log.failed() == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("still trying");
}

#[tokio::test]
async fn a_record_stored_before_its_answer_was_lost_is_not_counted_as_lost() {
    let (db, _app, log) = env().await;
    let twice = plain();
    log.record(twice.clone());
    log.record(twice);
    log.shutdown(Duration::from_secs(10)).await;
    wait_rows(&db, 1).await;
    assert_eq!(log.failed(), 0);
}
