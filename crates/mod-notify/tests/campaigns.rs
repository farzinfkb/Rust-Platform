#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Managed marketing e-mail campaigns (NOT-13, decisions §100): consent filtering, the count
//! preview, the test mail, send and cancel, the one-click unsubscribe and permissions.

#[path = "support/catalog.rs"]
mod shop;

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::Response,
};
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::{Uuid, testing::TestDb};
use mod_notify::{
    CampaignDeps, CustomerMail, MailSink, Notify, NotifyError, Providers, RunConfig, SignerLabels,
    UnsubscribeSigner,
};
use ports::{
    PgConnection, PortError,
    orders::PaidCustomersPort,
    users::{StaffMember, UserDirectoryPort, UserSummary},
};
use serde_json::{Value, json};
use tower::ServiceExt;

const LABELS: SignerLabels = SignerLabels {
    key: b"test.notify.unsubscribe.key.v1",
    mac: b"test.notify.unsubscribe.mac.v1",
};

const STAFF: u128 = 100;
const BASE: &str = "https://app.test";

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// Users 1..=8 are active with an address (odd = English, even = Persian); 9 has no address and
/// 10 is blocked; the staff member 100 has an address.
struct Dir;

#[async_trait::async_trait]
impl UserDirectoryPort for Dir {
    async fn summaries(
        &self,
        _c: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        Ok(ids
            .iter()
            .map(|id| {
                let n = id.as_u128();
                UserSummary {
                    id: *id,
                    created_at: Utc::now(),
                    status: if n == 10 { "blocked" } else { "active" }.into(),
                    verified_phone: None,
                    display_name: None,
                    verified_email: (n != 9).then(|| format!("u{n}@example.test")),
                }
            })
            .collect())
    }

    async fn locale(&self, _c: &mut PgConnection, u: Uuid) -> Result<Option<String>, PortError> {
        Ok(Some(if u.as_u128() % 2 == 1 { "en" } else { "fa" }.into()))
    }

    async fn staff_with_permission(
        &self,
        _c: &mut PgConnection,
        _p: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(vec![])
    }
}

/// Users 1, 2 and 8 paid recently.
#[derive(Default)]
struct Paid {
    since: Mutex<Option<DateTime<Utc>>>,
}

#[async_trait::async_trait]
impl PaidCustomersPort for Paid {
    async fn with_paid_invoice_since(
        &self,
        _c: &mut PgConnection,
        users: &[Uuid],
        since: DateTime<Utc>,
    ) -> Result<Vec<Uuid>, PortError> {
        *self.since.lock().unwrap() = Some(since);
        Ok(users
            .iter()
            .copied()
            .filter(|u| [1, 2, 8].contains(&u.as_u128()))
            .collect())
    }
}

/// Records every marketing mail; can cancel a campaign after the n-th one (to test cancel in the
/// middle of a batch).
struct Sink {
    pool: sqlx::PgPool,
    sent: Mutex<Vec<(String, CustomerMail, String)>>,
    cancel_after: Mutex<Option<usize>>,
    /// Every send fails as if the provider were unreachable.
    down: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl MailSink for Sink {
    async fn send_mail(&self, _to: &str, _mail: &CustomerMail) -> Result<(), NotifyError> {
        panic!("a campaign must go through send_marketing");
    }

    async fn send_marketing(
        &self,
        to: &str,
        mail: &CustomerMail,
        url: &str,
    ) -> Result<(), NotifyError> {
        if self.down.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(NotifyError::Unreachable);
        }
        let n = {
            let mut sent = self.sent.lock().unwrap();
            sent.push((to.into(), mail.clone(), url.into()));
            sent.len()
        };
        let cancel = *self.cancel_after.lock().unwrap();
        if cancel == Some(n) {
            sqlx::query("UPDATE notify.campaigns SET status = 'canceled', canceled_at = now()")
                .execute(&self.pool)
                .await
                .unwrap();
        }
        Ok(())
    }
}

struct Env {
    t: TestDb,
    sink: Arc<Sink>,
    paid: Arc<Paid>,
}

impl Env {
    async fn new() -> Env {
        kit_http::i18n::register(mod_notify::MESSAGES);
        let t = TestDb::new(&[&mod_notify::MIGRATIONS]).await;
        kit_jobs::migrate(t.db().pool()).await.expect("kit_jobs");
        let sink = Arc::new(Sink {
            pool: t.db().pool().clone(),
            sent: Mutex::default(),
            cancel_after: Mutex::default(),
            down: Default::default(),
        });
        Env {
            t,
            sink,
            paid: Arc::new(Paid::default()),
        }
    }

    fn notify(&self) -> Notify {
        self.notify_on(self.t.db().clone())
    }

    fn notify_on(&self, db: kit_db::Db) -> Notify {
        Notify::new(db, &shop::CATALOG)
            .with_user_directory(Arc::new(Dir))
            .with_providers(Providers {
                email: true,
                sms: false,
                telegram: false,
            })
            .with_campaigns(
                CampaignDeps::new(
                    UnsubscribeSigner::derive(b"test key 0123456789abcdef", LABELS),
                    BASE,
                )
                .with_sink(self.sink.clone())
                .with_paid_customers(self.paid.clone())
                .with_run_config(RunConfig {
                    batch_size: 2,
                    per_second: 0,
                    ..RunConfig::default()
                }),
            )
    }

    fn app(&self, perms: &[&str]) -> Router {
        let principal = Principal {
            user_id: Some(uid(STAFF).to_string()),
            permissions: perms
                .iter()
                .map(|p| (*p).to_owned())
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
            .with_state(self.notify())
    }

    /// Staff with both permissions.
    fn full(&self) -> Router {
        self.app(&["campaigns.manage", "campaigns.send"])
    }

    /// Opted in: 1..=6, 9 and 10; opted out explicitly: 7; no row: 8.
    async fn seed_consent(&self) {
        for (u, on) in [
            (1, true),
            (2, true),
            (3, true),
            (4, true),
            (5, true),
            (6, true),
            (7, false),
            (9, true),
            (10, true),
        ] {
            self.set_consent(u, on).await;
        }
    }

    async fn set_consent(&self, user: u128, on: bool) {
        sqlx::query(
            "INSERT INTO notify.notification_preferences (user_id, category, channel, enabled)
             VALUES ($1, 'marketing', 'email', $2)
             ON CONFLICT (user_id, category, channel) DO UPDATE SET enabled = $2",
        )
        .bind(uid(user))
        .bind(on)
        .execute(self.t.db().pool())
        .await
        .unwrap();
    }

    async fn consent(&self, user: u128) -> Option<bool> {
        sqlx::query_scalar(
            "SELECT enabled FROM notify.notification_preferences
              WHERE user_id = $1 AND category = 'marketing' AND channel = 'email'",
        )
        .bind(uid(user))
        .fetch_optional(self.t.db().pool())
        .await
        .unwrap()
    }

    fn sent_to(&self) -> BTreeSet<String> {
        self.sink
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(to, _, _)| to.clone())
            .collect()
    }

    fn sent_count(&self) -> usize {
        self.sink.sent.lock().unwrap().len()
    }

    async fn run(&self) -> mod_notify::TickReport {
        self.notify().run_campaigns().await.expect("run")
    }
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }

    fn etag(&self) -> String {
        self.headers
            .get("etag")
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default()
    }
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> Resp {
    let mut b = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("accept-language", "en");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    Resp {
        status,
        headers,
        text: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

fn draft(audience: Value) -> Value {
    json!({
        "subject": "Winter offers",
        "body": "# Offers\n\nUp to **20%** off. [See](https://example.com/offers)",
        "format": "markdown",
        "locale": "en",
        "audience": audience,
    })
}

async fn create(app: &Router, audience: Value) -> (Uuid, String) {
    let r = call(
        app,
        "POST",
        "/api/v1/admin/campaigns",
        &[],
        Some(draft(audience)),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    (r.json()["id"].as_str().unwrap().parse().unwrap(), r.etag())
}

async fn send(app: &Router, id: Uuid, etag: &str, key: &str, body: Option<Value>) -> Resp {
    call(
        app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/send"),
        &[("if-match", etag), ("idempotency-key", key)],
        body,
    )
    .await
}

async fn get(app: &Router, id: Uuid) -> Value {
    let r = call(
        app,
        "GET",
        &format!("/api/v1/admin/campaigns/{id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    r.json()
}

#[tokio::test]
async fn audience_count_uses_consent_and_filters() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let count = |audience: Value| {
        let app = app.clone();
        async move {
            let r = call(
                &app,
                "POST",
                "/api/v1/admin/campaigns/audience-count",
                &[],
                Some(audience),
            )
            .await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.text);
            let v = r.json();
            // Counts only: nothing that looks like a person or an address.
            assert_eq!(v.as_object().unwrap().len(), 2, "{v}");
            assert!(!r.text.contains('@'), "{}", r.text);
            (
                v["consented"].as_i64().unwrap(),
                v["recipients"].as_i64().unwrap(),
            )
        }
    };
    // 8 opted in; of them 9 (no address) and 10 (blocked) are not reachable; 7 opted out and 8 never
    // chose, so neither counts.
    assert_eq!(count(json!({})).await, (8, 6));
    assert_eq!(count(json!({"locale": "en"})).await, (8, 3));
    assert_eq!(count(json!({"locale": "fa"})).await, (8, 3));
    // Paid recently: users 1 and 2 (8 paid too but never opted in).
    assert_eq!(count(json!({"paid_within_days": 30})).await, (8, 2));
    let since = env.paid.since.lock().unwrap().unwrap();
    let age = Utc::now() - since;
    assert!(
        (29..=30).contains(&age.num_days()),
        "since is about 30 days ago: {age}"
    );
    assert_eq!(
        count(json!({"locale": "en", "paid_within_days": 30})).await,
        (8, 1)
    );
    // The saved filter gives the same answer.
    let (id, _) = create(&app, json!({"locale": "fa"})).await;
    let r = call(
        &app,
        "GET",
        &format!("/api/v1/admin/campaigns/{id}/audience-count"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.json(), json!({"consented": 8, "recipients": 3}));
    // Bad filters are field errors.
    for bad in [
        json!({"locale": "de"}),
        json!({"paid_within_days": 0}),
        json!({"paid_within_days": 731}),
    ] {
        let r = call(
            &app,
            "POST",
            "/api/v1/admin/campaigns/audience-count",
            &[],
            Some(bad),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    }
}

#[tokio::test]
async fn marketing_consent_is_off_by_default_and_opt_in() {
    let env = Env::new().await;
    // Nobody opted in: nobody is reachable, and nothing is ever sent.
    let app = env.full();
    let r = call(
        &app,
        "POST",
        "/api/v1/admin/campaigns/audience-count",
        &[],
        Some(json!({})),
    )
    .await;
    assert_eq!(r.json(), json!({"consented": 0, "recipients": 0}));
    assert!(
        !mod_notify::is_enabled(
            env.t.db().pool(),
            &shop::CATALOG,
            uid(1),
            mod_notify::CAT_MARKETING,
            mod_notify::DeliveryChannel::Email
        )
        .await
        .unwrap()
    );
    let (id, etag) = create(&app, json!({})).await;
    let r = send(&app, id, &etag, "k-none", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    env.run().await;
    assert_eq!(env.sent_count(), 0);
    let c = get(&app, id).await;
    assert_eq!(c["status"], "sent");
    assert_eq!(c["stats"]["total"], 0);
}

#[tokio::test]
async fn send_reaches_only_consenting_customers_with_unsubscribe_links() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;

    // The send needs an idempotency key and the reviewed version.
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/send"),
        &[("if-match", &etag)],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/send"),
        &[("idempotency-key", "k1")],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_REQUIRED, "{}", r.text);
    let r = send(&app, id, "\"99\"", "k1", None).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{}", r.text);
    assert_eq!(env.sent_count(), 0);

    let r = send(&app, id, &etag, "k1", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()["status"], "scheduled");
    // The same key again changes nothing; another key on a sent draft is a conflict.
    let again = send(&app, id, &etag, "k1", None).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.text);
    assert_eq!(again.json()["version"], r.json()["version"]);
    let other = send(&app, id, &r.etag(), "k2", None).await;
    assert_eq!(other.status, StatusCode::CONFLICT, "{}", other.text);
    assert_eq!(
        other.json()["error"]["code"],
        "campaign_not_draft",
        "{}",
        other.text
    );

    let report = env.run().await;
    assert_eq!((report.started, report.sent, report.finished), (1, 6, 1));
    let expect: BTreeSet<String> = (1..=6).map(|n| format!("u{n}@example.test")).collect();
    assert_eq!(
        env.sent_to(),
        expect,
        "only opted-in, active, addressed customers"
    );

    // Every message carries its own signed link, and the text and HTML show it.
    let sent = env.sink.sent.lock().unwrap().clone();
    let urls: HashSet<_> = sent.iter().map(|(_, _, u)| u.clone()).collect();
    assert_eq!(urls.len(), 6);
    for (_, mail, url) in &sent {
        assert!(
            url.starts_with(&format!("{BASE}/api/v1/public/unsubscribe/u1.")),
            "{url}"
        );
        assert!(mail.text.contains(url) && mail.html.contains(url));
        assert!(mail.html.contains("<strong>20%</strong>"), "{}", mail.html);
    }
    let c = get(&app, id).await;
    assert_eq!(c["status"], "sent");
    assert_eq!(
        c["stats"],
        json!({"total": 6, "pending": 0, "sent": 6, "failed": 0, "skipped": 0, "unsubscribed": 0})
    );
    // A finished run does not send again.
    env.run().await;
    assert_eq!(env.sent_count(), 6);
}

#[tokio::test]
async fn consent_withdrawn_after_the_audience_froze_is_respected() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    let r = send(&app, id, &etag, "k", None).await;
    assert_eq!(r.status, StatusCode::OK);
    // Start only (freeze the audience), then user 3 withdraws before the batches go out.
    sqlx::query("UPDATE notify.campaigns SET status = 'sending', started_at = now()")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    for u in 1..=6u128 {
        sqlx::query(
            "INSERT INTO notify.campaign_recipients (campaign_id, user_id) VALUES ($1, $2)",
        )
        .bind(id)
        .bind(uid(u))
        .execute(env.t.db().pool())
        .await
        .unwrap();
    }
    env.set_consent(3, false).await;
    let report = env.run().await;
    assert_eq!((report.sent, report.skipped), (5, 1));
    assert!(!env.sent_to().contains("u3@example.test"));
    let c = get(&app, id).await;
    assert_eq!(c["stats"]["skipped"], 1);
}

#[tokio::test]
async fn schedule_waits_for_its_time() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({"locale": "en"})).await;
    let when = (Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
    let r = send(&app, id, &etag, "k", Some(json!({"scheduled_at": when}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()["status"], "scheduled");
    assert_eq!(env.run().await.started, 0);
    assert_eq!(env.sent_count(), 0);
    sqlx::query("UPDATE notify.campaigns SET scheduled_at = now() - interval '1 second'")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    assert_eq!(env.run().await.sent, 3);
    // A time in the past or too far ahead is refused.
    let (id2, etag2) = create(&app, json!({})).await;
    for t in [
        (Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
        (Utc::now() + chrono::Duration::days(91)).to_rfc3339(),
    ] {
        let r = send(&app, id2, &etag2, "k9", Some(json!({"scheduled_at": t}))).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    }
}

#[tokio::test]
async fn send_now_is_due_on_the_database_clock() {
    // "Now" (or within a second of it) is stamped with the database clock, so a run right after
    // the send starts it even when the app server's clock is ahead of the database's.
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    let ahead = (Utc::now() + chrono::Duration::milliseconds(900)).to_rfc3339();
    let r = send(&app, id, &etag, "k", Some(json!({"scheduled_at": ahead}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(env.run().await.started, 1);
}

#[tokio::test]
async fn cancel_before_start_sends_nothing() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    let when = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    send(&app, id, &etag, "k", Some(json!({"scheduled_at": when}))).await;
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/cancel"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()["status"], "canceled");
    // Cancelling again answers the same.
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/cancel"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    sqlx::query("UPDATE notify.campaigns SET scheduled_at = now() - interval '1 minute'")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    let report = env.run().await;
    assert_eq!((report.started, report.sent), (0, 0));
    assert_eq!(env.sent_count(), 0);
}

#[tokio::test]
async fn cancel_while_sending_stops_the_unsent_batches() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    send(&app, id, &etag, "k", None).await;
    // The campaign is cancelled right after the first message of the first batch (batch size 2).
    *env.sink.cancel_after.lock().unwrap() = Some(1);
    let report = env.run().await;
    assert_eq!(report.sent, 1, "{report:?}");
    assert_eq!(env.sent_count(), 1);
    // Later runs send nothing either.
    env.run().await;
    assert_eq!(env.sent_count(), 1);
    let c = get(&app, id).await;
    assert_eq!(c["status"], "canceled");
    assert_eq!(c["stats"]["sent"], 1);
    assert_eq!(c["stats"]["pending"], 5);
    // A finished campaign cannot be cancelled.
    sqlx::query("UPDATE notify.campaigns SET status = 'sent'")
        .execute(env.t.db().pool())
        .await
        .unwrap();
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/cancel"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
}

#[tokio::test]
async fn unsubscribe_is_signed_idempotent_and_flips_consent() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    send(&app, id, &etag, "k", None).await;
    env.run().await;
    let url = env
        .sink
        .sent
        .lock()
        .unwrap()
        .iter()
        .find(|(to, _, _)| to == "u2@example.test")
        .unwrap()
        .2
        .clone();
    let path = url.strip_prefix(BASE).unwrap().to_owned();
    // The public app needs no permission at all.
    let public = env.app(&[]);

    // A tampered token (and a token with another user's id) is refused and changes nothing.
    let mut tampered = path.clone().into_bytes();
    let last = tampered.len() - 2;
    tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
    let r = call(
        &public,
        "POST",
        std::str::from_utf8(&tampered).unwrap(),
        &[("content-type", "application/x-www-form-urlencoded")],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_eq!(
        r.json()["error"]["code"],
        "invalid_unsubscribe_link",
        "{}",
        r.text
    );
    let r = call(
        &public,
        "POST",
        "/api/v1/public/unsubscribe/u1.x.y",
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(env.consent(2).await, Some(true));

    // The GET page (what a mail scanner opens) changes nothing.
    let r = call(&public, "GET", &path, &[], None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.text.contains("<form"), "{}", r.text);
    assert_eq!(env.consent(2).await, Some(true));
    let r = call(&public, "GET", "/api/v1/public/unsubscribe/nope", &[], None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // The one-click POST of a mail client.
    let r = call(
        &public,
        "POST",
        &path,
        &[("content-type", "application/x-www-form-urlencoded")],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json(), json!({"unsubscribed": true}));
    assert_eq!(env.consent(2).await, Some(false));
    // Only that customer; the others still have consent.
    assert_eq!(env.consent(1).await, Some(true));
    // Repeating is the same answer.
    let r = call(&public, "POST", &path, &[], None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json(), json!({"unsubscribed": true}));
    assert_eq!(env.consent(2).await, Some(false));
    let c = get(&app, id).await;
    assert_eq!(c["stats"]["unsubscribed"], 1);

    // The page's own button works too and answers a page.
    let r = call(&public, "POST", &path, &[], Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::OK);

    // The count no longer includes the customer.
    let r = call(
        &app,
        "POST",
        "/api/v1/admin/campaigns/audience-count",
        &[],
        Some(json!({})),
    )
    .await;
    assert_eq!(r.json(), json!({"consented": 7, "recipients": 5}));
}

#[tokio::test]
async fn test_mail_goes_to_the_caller_only_and_is_marked() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, _) = create(&app, json!({})).await;
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/test"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json(), json!({"sent": true}));
    let sent = env.sink.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "u100@example.test");
    assert!(sent[0].1.subject.starts_with("[TEST] "));
    assert!(sent[0].2.contains("/api/v1/public/unsubscribe/u1."));
    // A test never changes the campaign.
    assert_eq!(get(&app, id).await["status"], "draft");
    // The hourly limit.
    for _ in 0..9 {
        let r = call(
            &app,
            "POST",
            &format!("/api/v1/admin/campaigns/{id}/test"),
            &[],
            None,
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    }
    let r = call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/test"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
}

#[tokio::test]
async fn draft_edit_uses_if_match_and_only_drafts_are_editable() {
    let env = Env::new().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    let uri = format!("/api/v1/admin/campaigns/{id}");
    let mut edited = draft(json!({"locale": "ar"}));
    edited["subject"] = json!("New subject");
    let r = call(&app, "PUT", &uri, &[], Some(edited.clone())).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_REQUIRED, "{}", r.text);
    let r = call(
        &app,
        "PUT",
        &uri,
        &[("if-match", "\"7\"")],
        Some(edited.clone()),
    )
    .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{}", r.text);
    let r = call(
        &app,
        "PUT",
        &uri,
        &[("if-match", &etag)],
        Some(edited.clone()),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()["subject"], "New subject");
    assert_eq!(r.json()["audience"]["locale"], "ar");
    assert_ne!(r.etag(), etag);
    // Invalid content is a field error.
    let mut bad = edited.clone();
    bad["subject"] = json!("   ");
    bad["format"] = json!("markdown");
    let r = call(&app, "PUT", &uri, &[("if-match", &r.etag())], Some(bad)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    // Once sent it is no longer editable.
    let cur = call(&app, "GET", &uri, &[], None).await;
    send(&app, id, &cur.etag(), "k", None).await;
    let cur = call(&app, "GET", &uri, &[], None).await;
    let r = call(
        &app,
        "PUT",
        &uri,
        &[("if-match", &cur.etag())],
        Some(edited),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    // List shows it with counts and filters by status.
    let r = call(
        &app,
        "GET",
        "/api/v1/admin/campaigns?status=scheduled",
        &[],
        None,
    )
    .await;
    assert_eq!(r.json()["count"], 1, "{}", r.text);
    let r = call(
        &app,
        "GET",
        "/api/v1/admin/campaigns?status=draft",
        &[],
        None,
    )
    .await;
    assert_eq!(r.json()["count"], 0, "{}", r.text);
}

#[tokio::test]
async fn permissions_split_manage_from_send() {
    let env = Env::new().await;
    env.seed_consent().await;
    let manage = env.app(&["campaigns.manage"]);
    let sender = env.app(&["campaigns.send"]);
    let nobody = env.app(&[]);
    let id = Uuid::from_u128(1);
    let create_body = Some(draft(json!({})));
    for app in [&nobody, &sender] {
        let r = call(
            app,
            "POST",
            "/api/v1/admin/campaigns",
            &[],
            create_body.clone(),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
        let r = call(app, "GET", "/api/v1/admin/campaigns", &[], None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        let r = call(
            app,
            "POST",
            "/api/v1/admin/campaigns/audience-count",
            &[],
            Some(json!({})),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        let r = call(
            app,
            "POST",
            &format!("/api/v1/admin/campaigns/{id}/test"),
            &[],
            None,
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    let (cid, etag) = create(&manage, json!({})).await;
    // Managing is not sending.
    for app in [&nobody, &manage] {
        let r = send(app, cid, &etag, "k", None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
        let r = call(
            app,
            "POST",
            &format!("/api/v1/admin/campaigns/{cid}/cancel"),
            &[],
            None,
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    }
    assert_eq!(env.sent_count(), 0);
    assert_eq!(get(&manage, cid).await["status"], "draft");
    // The sender can send and cancel.
    let r = send(&sender, cid, &etag, "k", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = call(
        &sender,
        "POST",
        &format!("/api/v1/admin/campaigns/{cid}/cancel"),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    // The permissions exist and are not given to any role by this crate.
    assert!(mod_notify::PERMISSIONS.contains(&"campaigns.manage"));
    assert!(mod_notify::PERMISSIONS.contains(&"campaigns.send"));
}

#[tokio::test]
async fn audit_records_actions_without_addresses_or_texts() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({"locale": "en"})).await;
    call(
        &app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/test"),
        &[],
        None,
    )
    .await;
    send(&app, id, &etag, "k", None).await;
    env.run().await;
    let rows: Vec<(String, Option<Uuid>, Value)> = sqlx::query_as(
        "SELECT action, actor_id, meta FROM notify.campaign_audit WHERE campaign_id = $1
          ORDER BY at, id",
    )
    .bind(id)
    .fetch_all(env.t.db().pool())
    .await
    .unwrap();
    let actions: Vec<_> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(actions, ["create", "test_sent", "send", "start", "finish"]);
    // Staff actions carry the actor; the job's carry none.
    assert_eq!(rows[0].1, Some(uid(STAFF)));
    assert_eq!(rows[3].1, None);
    for (_, _, meta) in &rows {
        let text = meta.to_string();
        assert!(!text.contains('@') && !text.contains("Winter"), "{text}");
    }
}

#[tokio::test]
async fn an_unreachable_provider_uses_up_the_attempts_and_the_campaign_ends() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    let r = send(&app, id, &etag, "k", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    env.sink
        .down
        .store(true, std::sync::atomic::Ordering::Relaxed);
    // One attempt per run stalls it: recipients x max_attempts runs are enough, with room.
    for _ in 0..60 {
        env.run().await;
        if get(&app, id).await["status"] == "sent" {
            break;
        }
    }
    let c = get(&app, id).await;
    assert_eq!(c["status"], "sent", "{c}");
    let failed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notify.campaign_recipients WHERE status = 'failed'",
    )
    .fetch_one(env.t.db().pool())
    .await
    .unwrap();
    assert!(failed > 0);
    assert_eq!(env.sent_count(), 0);
}

#[tokio::test]
async fn starting_a_campaign_needs_no_second_connection() {
    let env = Env::new().await;
    env.seed_consent().await;
    let app = env.full();
    let (id, etag) = create(&app, json!({})).await;
    assert_eq!(
        send(&app, id, &etag, "k", None).await.status,
        StatusCode::OK
    );
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(3))
        .connect_with(env.t.connect_options())
        .await
        .unwrap();
    let report = env
        .notify_on(kit_db::Db::from_pool(pool))
        .run_campaigns()
        .await
        .expect("one connection is enough");
    assert_eq!(report.started, 1);
}
