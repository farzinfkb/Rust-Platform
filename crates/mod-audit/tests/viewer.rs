#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]
//! The merged audit trail through the API: several sources in one order, filters, paging over
//! equal timestamps, names, the CSV twin and what a failing source does.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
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
use kit_db::{Uuid, testing::TestDb};
use mod_audit::Audit;
use ports::{
    PgConnection, PortError,
    audit::{AuditCursor, AuditEntry, AuditFilter, AuditSource},
    users::{StaffMember, UserDirectoryPort, UserSummary},
};
use serde_json::Value;
use tokio::sync::RwLock;
use tower::ServiceExt;

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn at(s: u32) -> DateTime<Utc> {
    format!("2026-12-19T10:00:{s:02}Z").parse().unwrap()
}

/// A trail in memory with the ordering and cursor rules of the SQL sources.
struct Memory {
    name: &'static str,
    rows: Vec<AuditEntry>,
    broken: Arc<AtomicBool>,
    /// Reads wait while a test holds it for writing.
    gate: Arc<RwLock<()>>,
}

#[async_trait]
impl AuditSource for Memory {
    fn source(&self) -> &'static str {
        self.name
    }

    async fn entries(
        &self,
        _: &mut PgConnection,
        f: &AuditFilter,
        after: Option<&AuditCursor>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, PortError> {
        let _open = self.gate.read().await;
        if self.broken.load(Ordering::Relaxed) {
            return Err(PortError("connection lost".into()));
        }
        let mut v: Vec<AuditEntry> = self
            .rows
            .iter()
            .filter(|e| f.from.is_none_or(|t| e.at >= t) && f.to.is_none_or(|t| e.at < t))
            .filter(|e| f.actor.is_none_or(|a| e.actor_id == Some(a)))
            .filter(|e| {
                f.action_prefix
                    .as_ref()
                    .is_none_or(|p| e.action.starts_with(p))
            })
            .filter(|e| f.object_id.is_none_or(|o| e.object_id == Some(o)))
            .filter(|e| after.is_none_or(|c| (e.at, e.id) < (c.at, c.id)))
            .cloned()
            .collect();
        v.sort_by_key(|e| std::cmp::Reverse((e.at, e.id)));
        v.truncate(usize::try_from(limit).unwrap());
        Ok(v)
    }

    async fn actors(&self, _: &mut PgConnection, _: i64) -> Result<Vec<Uuid>, PortError> {
        Ok(self.rows.iter().filter_map(|e| e.actor_id).collect())
    }

    fn object_kinds(&self) -> Vec<&'static str> {
        vec!["thing"]
    }
}

/// Knows user 1 only, and counts how many ids it was asked for.
#[derive(Default)]
struct Names(AtomicUsize);

#[async_trait]
impl UserDirectoryPort for Names {
    async fn summaries(
        &self,
        _: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        self.0.fetch_add(ids.len(), Ordering::Relaxed);
        Ok(ids
            .iter()
            .filter(|id| **id == uid(1))
            .map(|id| UserSummary {
                id: *id,
                created_at: at(0),
                status: "active".into(),
                verified_phone: None,
                display_name: Some("=Sara".into()),
                verified_email: Some("sara@example.test".into()),
            })
            .collect())
    }

    async fn locale(&self, _: &mut PgConnection, _: Uuid) -> Result<Option<String>, PortError> {
        Ok(None)
    }

    async fn staff_with_permission(
        &self,
        _: &mut PgConnection,
        _: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(vec![])
    }
}

fn entry(source: &'static str, id: u128, second: u32, actor: u128, action: &str) -> AuditEntry {
    AuditEntry {
        source,
        id: uid(id),
        actor_id: Some(uid(actor)),
        action: action.into(),
        object_kind: "thing".into(),
        object_id: Some(uid(1000 + id)),
        at: at(second),
        summary: String::new(),
    }
}

struct Env {
    _db: TestDb,
    app: Router,
    broken: Arc<AtomicBool>,
    gate: Arc<RwLock<()>>,
    names: Arc<Names>,
}

async fn signed_in(permission: &str, mut req: Request, next: Next) -> Response {
    req.extensions_mut().insert(Principal {
        user_id: Some(uid(1).to_string()),
        permissions: [permission.to_owned()].into(),
        ..Default::default()
    });
    next.run(req).await
}

async fn staff(req: Request, next: Next) -> Response {
    signed_in("audit.view", req, next).await
}

async fn env() -> Env {
    let db = TestDb::new(&[&mod_audit::MIGRATIONS]).await;
    let broken = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(RwLock::new(()));
    let source = |name, rows| -> Arc<dyn AuditSource> {
        Arc::new(Memory {
            name,
            rows,
            broken: broken.clone(),
            gate: gate.clone(),
        })
    };
    let names = Arc::new(Names::default());
    let audit = Audit::new(
        db.db().clone(),
        vec![
            // 1, 2 and 3 share one instant across both sources.
            source(
                "alpha",
                vec![
                    entry("alpha", 1, 5, 1, "alpha.create"),
                    entry("alpha", 3, 5, 2, "alpha.delete"),
                    entry("alpha", 5, 9, 1, "alpha.create"),
                ],
            ),
            source(
                "beta",
                vec![
                    entry("beta", 2, 5, 1, "beta.create"),
                    entry("beta", 4, 7, 2, "beta.create"),
                ],
            ),
        ],
    )
    .with_users(names.clone());
    let app = Api::<Audit>::new()
        .module(mod_audit::routes())
        .router()
        .layer(middleware::from_fn(staff))
        .with_state(audit);
    Env {
        _db: db,
        app,
        broken,
        gate,
        names,
    }
}

async fn text(app: &Router, path: &str) -> (StatusCode, String) {
    let req = axum::http::Request::get(format!("/api/v1/admin/audit{path}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

async fn ids(app: &Router, query: &str) -> (Vec<u128>, Option<String>) {
    let (status, body) = text(app, &format!("?{query}")).await;
    assert_eq!(status, StatusCode::OK, "{query}: {body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let ids = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().parse::<Uuid>().unwrap().as_u128())
        .collect();
    (ids, v["next_cursor"].as_str().map(str::to_owned))
}

#[tokio::test]
async fn sources_merge_newest_first_and_page_without_gaps() {
    let e = env().await;
    assert_eq!(ids(&e.app, "").await, (vec![5, 4, 3, 2, 1], None));
    for size in 1..=5 {
        let (mut seen, mut query) = (Vec::new(), format!("limit={size}"));
        loop {
            let (page, next) = ids(&e.app, &query).await;
            assert!(page.len() <= size);
            seen.extend(page);
            let Some(cursor) = next else { break };
            query = format!("limit={size}&cursor={cursor}");
        }
        assert_eq!(seen, [5, 4, 3, 2, 1], "page size {size}");
    }
}

#[tokio::test]
async fn filters_narrow_and_bad_ones_are_refused() {
    let e = env().await;
    for (query, want) in [
        ("source=beta", vec![4, 2]),
        ("source=beta,alpha", vec![5, 4, 3, 2, 1]),
        ("action=alpha.", vec![5, 3, 1]),
        ("from=2026-12-19T10:00:07Z", vec![5, 4]),
        ("to=2026-12-19T10:00:07Z", vec![3, 2, 1]),
        ("actor=00000000-0000-0000-0000-000000000002", vec![4, 3]),
    ] {
        assert_eq!(ids(&e.app, query).await.0, want, "{query}");
    }
    let object = format!("object=thing:{}", uid(1004));
    assert_eq!(ids(&e.app, &object).await.0, [4]);
    for query in [
        "source=gamma",
        "action=Drop%20table",
        "object=thing:7",
        "object=a-b",
        "limit=0",
        "limit=201",
        "cursor=zz",
        "actor=me",
        "from=2026-12-19T10:00:07Z&to=2026-12-19T10:00:07Z",
        // Times Postgres cannot hold.
        "from=%2B12345-01-01T00:00:00Z",
        "to=%2B12345-01-01T00:00:00Z",
        "from=-0044-03-15T00:00:00Z",
        // Microseconds of the year 200,000, in an otherwise well-formed cursor.
        "cursor=NjI0OTE1OTM2MDAwMDAwMDAwMC4wMDAwMDAwMC0wMDAwLTAwMDAtMDAwMC0wMDAwMDAwMDAwMDE",
    ] {
        for path in ["", "/export"] {
            if path == "/export" && (query.starts_with("limit") || query.starts_with("cursor")) {
                continue;
            }
            let (status, body) = text(&e.app, &format!("{path}?{query}")).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path} {query}");
            assert!(body.contains("validation_failed"), "{body}");
        }
    }
}

#[tokio::test]
async fn names_never_show_contact_data() {
    let e = env().await;
    let (_, body) = text(&e.app, "/actors").await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["results"].as_array().unwrap().len(), 2, "{body}");
    assert!(body.contains("=Sara") && body.contains("#00000002"));
    assert!(!body.contains('@'), "{body}");
    assert_eq!(v["truncated"], false);
    let (_, body) = text(&e.app, "/kinds").await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["sources"], serde_json::json!(["alpha", "beta"]));
    assert_eq!(v["object_kinds"], serde_json::json!(["thing"]));
}

#[tokio::test]
async fn the_export_matches_the_list_and_is_limited() {
    let e = env().await;
    let (status, csv) = text(&e.app, "/export").await;
    assert_eq!(status, StatusCode::OK);
    let lines: Vec<&str> = csv.trim_start_matches('\u{feff}').lines().collect();
    assert!(lines[0].starts_with("id,source,at,"), "{}", lines[0]);
    let order: Vec<u128> = lines[1..]
        .iter()
        .map(|l| l[..36].parse::<Uuid>().unwrap().as_u128())
        .collect();
    assert_eq!(order, [5, 4, 3, 2, 1]);
    assert!(!csv.contains(",=Sara"), "a formula must not start a cell");
    assert_eq!(e.names.0.load(Ordering::Relaxed), 2, "each name once");

    let open = |app: Router| async move {
        let req = axum::http::Request::get("/api/v1/admin/audit/export")
            .body(Body::empty())
            .unwrap();
        app.oneshot(req).await.unwrap()
    };
    // Downloads in progress hold the slots; finishing them frees the slots again.
    let closed = e.gate.write().await;
    let mut running = Vec::new();
    for _ in 0..mod_audit::EXPORTS_MAX {
        running.push(open(e.app.clone()).await);
    }
    let refused = open(e.app.clone()).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(refused.headers().contains_key("retry-after"));
    drop(closed);
    for r in running {
        r.into_body().collect().await.unwrap();
    }

    e.broken.store(true, Ordering::Relaxed);
    let resp = open(e.app.clone()).await;
    assert!(
        resp.status() != StatusCode::OK || resp.into_body().collect().await.is_err(),
        "a broken source must not look like a complete file"
    );
    let (status, body) = text(&e.app, "").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!body.contains("alpha"), "no internals: {body}");
}

/// `total` rows made up on demand, ten to an instant, newest first; ids count down to 1.
struct Endless {
    total: u128,
}

#[async_trait]
impl AuditSource for Endless {
    fn source(&self) -> &'static str {
        "endless"
    }

    async fn entries(
        &self,
        _: &mut PgConnection,
        f: &AuditFilter,
        after: Option<&AuditCursor>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, PortError> {
        // The most a SQL source returns in one call.
        let limit = u128::try_from(limit.min(ports::audit::MAX_ENTRIES)).unwrap();
        let newest = after.map_or(self.total, |c| c.id.as_u128() - 1);
        Ok((1..=newest)
            .rev()
            .map(|n| AuditEntry {
                at: at(0) + chrono::Duration::milliseconds(i64::try_from(n / 10).unwrap()),
                ..entry("endless", n, 0, 2, "endless.row")
            })
            .skip_while(|e| f.to.is_some_and(|t| e.at >= t))
            .take(usize::try_from(limit).unwrap())
            .collect())
    }
}

fn endless(db: &TestDb, total: u128) -> Audit {
    Audit::new(db.db().clone(), vec![Arc::new(Endless { total })])
}

fn app(audit: Audit) -> Router {
    Api::<Audit>::new()
        .module(mod_audit::routes())
        .router()
        .layer(middleware::from_fn(staff))
        .with_state(audit)
}

#[tokio::test]
async fn the_actor_list_says_when_it_was_cut() {
    let db = TestDb::new(&[&mod_audit::MIGRATIONS]).await;
    for (actors, cut) in [(500, false), (501, true)] {
        let rows = (1..=actors).map(|n| entry("many", n, 0, n, "many.row"));
        let source = Memory {
            name: "many",
            rows: rows.collect(),
            broken: Arc::default(),
            gate: Arc::default(),
        };
        let app = app(Audit::new(db.db().clone(), vec![Arc::new(source)]));
        let (_, body) = text(&app, "/actors").await;
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["results"].as_array().unwrap().len(), 500);
        assert_eq!(v["truncated"], cut);
    }
}

#[tokio::test]
async fn a_large_limit_never_hides_the_remaining_rows() {
    let db = TestDb::new(&[&mod_audit::MIGRATIONS]).await;
    let audit = endless(&db, 2_500);
    for limit in [998, 999, 1_000, 1_001, 5_000, usize::MAX] {
        let (mut seen, mut after) = (0, None);
        loop {
            let page = audit
                .merged(&AuditFilter::default(), &[], after.as_ref(), limit)
                .await
                .unwrap();
            assert!(page.entries.len() <= limit);
            seen += page.entries.len();
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        assert_eq!(seen, 2_500, "limit {limit}");
    }
}

/// Counts the reads of the source behind it.
struct Counted(Memory, Arc<AtomicUsize>);

#[async_trait]
impl AuditSource for Counted {
    fn source(&self) -> &'static str {
        self.0.source()
    }

    async fn entries(
        &self,
        conn: &mut PgConnection,
        f: &AuditFilter,
        after: Option<&AuditCursor>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, PortError> {
        self.1.fetch_add(1, Ordering::Relaxed);
        self.0.entries(conn, f, after, limit).await
    }
}

#[tokio::test]
async fn an_export_reads_each_row_of_a_source_once() {
    const NAMES: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
    const EACH: u128 = 1_000;
    let db = TestDb::new(&[&mod_audit::MIGRATIONS]).await;
    let reads = Arc::new(AtomicUsize::new(0));
    let sources = NAMES.iter().zip(1..).map(|(name, first)| {
        // The rows of the sources alternate, and seven share each instant.
        let rows = (0..EACH).map(|n| {
            let id = first + n * NAMES.len() as u128;
            AuditEntry {
                at: at(0) + chrono::Duration::milliseconds(i64::try_from(id / 7).unwrap()),
                ..entry(name, id, 0, 2, "row.add")
            }
        });
        let memory = Memory {
            name,
            rows: rows.collect(),
            broken: Arc::default(),
            gate: Arc::default(),
        };
        Arc::new(Counted(memory, reads.clone())) as Arc<dyn AuditSource>
    });
    let app = app(Audit::new(db.db().clone(), sources.collect()));
    let (status, csv) = text(&app, "/export").await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<u128> = csv
        .lines()
        .skip(1)
        .map(|l| l[..36].parse::<Uuid>().unwrap().as_u128())
        .collect();
    let all: Vec<u128> = (1..=EACH * NAMES.len() as u128).rev().collect();
    assert_eq!(ids, all);
    // Per source two full batches of 500 and the empty one that ends it.
    assert_eq!(reads.load(Ordering::Relaxed), 3 * NAMES.len());
}

#[tokio::test]
async fn an_export_says_when_it_was_cut() {
    let db = TestDb::new(&[&mod_audit::MIGRATIONS]).await;
    let max = mod_audit::EXPORT_MAX_ROWS;
    for (total, cut) in [(max, false), (max + 1, true)] {
        let app = app(endless(&db, total as u128));
        let (status, csv) = text(&app, "/export").await;
        assert_eq!(status, StatusCode::OK);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 1 + max + usize::from(cut));
        let last = lines[lines.len() - 1];
        assert_eq!(last.starts_with(",,,,,,,,Not complete"), cut, "{last}");
        assert_eq!(last.split(',').count(), 9, "{last}");
    }
}

#[tokio::test]
async fn a_stalled_download_gives_its_slot_back() {
    let db = TestDb::new(&[&mod_audit::MIGRATIONS]).await;
    let app = app(endless(&db, 20_000));
    let open = || async {
        let req = axum::http::Request::get("/api/v1/admin/audit/export")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap()
    };
    let mut stalled = Vec::new();
    for _ in 0..mod_audit::EXPORTS_MAX {
        stalled.push(open().await);
    }
    // Nobody reads: the buffers fill up and the producers wait.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(open().await.status(), StatusCode::TOO_MANY_REQUESTS);
    tokio::time::pause();
    tokio::time::advance(kit_http::csv::SEND_TIMEOUT + std::time::Duration::from_secs(1)).await;
    tokio::time::resume();
    let mut status = StatusCode::TOO_MANY_REQUESTS;
    for _ in 0..100 {
        status = open().await.status();
        if status == StatusCode::OK {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(status, StatusCode::OK);
    for r in stalled {
        assert!(r.into_body().collect().await.is_err(), "never a whole file");
    }
}

#[tokio::test]
async fn every_route_needs_a_session_and_audit_view() {
    let db = TestDb::new(&[&mod_audit::MIGRATIONS]).await;
    let open = Api::<Audit>::new()
        .module(mod_audit::routes())
        .router()
        .with_state(endless(&db, 1));
    let other = open.clone().layer(middleware::from_fn(|req, next| {
        signed_in("orders.view", req, next)
    }));
    let allowed = open.clone().layer(middleware::from_fn(staff));
    let paths: Vec<&str> = mod_audit::routes::<Audit>()
        .iter()
        .map(|r| r.path)
        .collect();
    assert_eq!(paths.len(), 5, "{paths:?}");
    for path in paths {
        let rest = path.strip_prefix("/api/v1/admin/audit").unwrap();
        for (app, want) in [
            (&open, StatusCode::UNAUTHORIZED),
            (&other, StatusCode::FORBIDDEN),
            (&allowed, StatusCode::OK),
        ] {
            assert_eq!(text(app, rest).await.0, want, "{path}");
        }
    }
}

#[tokio::test]
async fn the_advice_in_a_cut_export_leads_to_every_remaining_row() {
    let db = TestDb::new(&[&mod_audit::MIGRATIONS]).await;
    let total = mod_audit::EXPORT_MAX_ROWS + 5;
    // Rows 1 to 9 share an instant and the first file ends at row 6.
    let app = app(endless(&db, total as u128));
    let (_, first) = text(&app, "/export").await;
    let lines: Vec<&str> = first.lines().collect();
    let advice = lines[lines.len() - 1];
    assert!(advice.contains("`to` one microsecond after"), "{advice}");
    let oldest: DateTime<Utc> = lines[lines.len() - 2]
        .split(',')
        .nth(2)
        .unwrap()
        .parse()
        .unwrap();
    let to = (oldest + chrono::Duration::microseconds(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let (status, second) = text(&app, &format!("/export?to={to}")).await;
    assert_eq!(status, StatusCode::OK);
    let seen: std::collections::BTreeSet<Uuid> = lines[1..lines.len() - 1]
        .iter()
        .copied()
        .chain(second.lines().skip(1))
        .map(|l| l[..36].parse().unwrap())
        .collect();
    assert_eq!(seen.len(), total);
}

/// Records every event's fields as text, one event a line.
struct Log(Arc<std::sync::Mutex<String>>);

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
                let _ = write!(self.0, "{f}={v:?} ");
            }
        }
        let mut log = self.0.lock().unwrap();
        event.record(&mut Text(&mut log));
        log.push('\n');
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn every_export_leaves_a_trace_of_how_it_ended() {
    let e = env().await;
    let db = TestDb::new(&[&mod_audit::MIGRATIONS]).await;
    let large = app(endless(&db, 20_000));
    let log = Arc::new(std::sync::Mutex::new(String::new()));
    // With one subscriber alive, a line first reached by another test's thread is switched off for all.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _guard = tracing::subscriber::set_default(Log(log.clone()));
    let ended = async |outcome: &str| {
        let outcome = format!("outcome=\"{outcome}\"");
        for _ in 0..200 {
            let found = log
                .lock()
                .unwrap()
                .lines()
                .find(|l| l.contains(&outcome))
                .map(str::to_owned);
            if let Some(line) = found {
                return line;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("no trace of {outcome}: {}", log.lock().unwrap());
    };
    let start = |app: &Router| {
        let req = axum::http::Request::get("/api/v1/admin/audit/export")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req)
    };

    text(&e.app, "/export").await;
    let line = ended("complete").await;
    assert!(line.contains(" rows=5 "), "{line}");
    assert!(line.contains(&uid(1).to_string()), "{line}");

    // The client leaves after the first chunk.
    let mut body = start(&large).await.unwrap().into_body();
    body.frame().await.unwrap().unwrap();
    drop(body);
    let line = ended("client_gone").await;
    assert!(!line.contains(" rows=0 "), "{line}");

    e.broken.store(true, Ordering::Relaxed);
    let failed = start(&e.app).await.unwrap();
    assert!(failed.into_body().collect().await.is_err());
    let line = ended("failed").await;
    assert!(line.contains(" rows=0 "), "{line}");
    assert!(!log.lock().unwrap().contains("Sara"), "no names in the log");
}

#[test]
fn every_documented_example_fits_its_schema() {
    Api::<Audit>::new()
        .module(mod_audit::routes())
        .validate_examples(&kit_api::ApiInfo {
            title: "t",
            version: "1",
            description: "",
        })
        .expect("examples");
}
