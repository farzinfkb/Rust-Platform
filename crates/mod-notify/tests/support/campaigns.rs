//! A test shop with campaigns: customers, a recording mail sink and the module's routes.

#![allow(dead_code, reason = "each test binary uses its part")]

#[path = "catalog.rs"]
pub(crate) mod shop;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
use kit_jobs::CancellationToken;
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

pub(crate) const LABELS: SignerLabels = SignerLabels {
    key: b"test.notify.unsubscribe.key.v1",
    mac: b"test.notify.unsubscribe.mac.v1",
};

pub(crate) const STAFF: u128 = 100;
pub(crate) const BASE: &str = "https://app.test";

pub(crate) fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// Users 1..=8 are active with an address (odd = English, even = Persian); 9 has no address and
/// 10 is blocked; the staff member 100 has an address.
pub(crate) struct Dir;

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

/// A user directory whose database is gone.
pub(crate) struct BrokenDir;

#[async_trait::async_trait]
impl UserDirectoryPort for BrokenDir {
    async fn summaries(
        &self,
        _c: &mut PgConnection,
        _ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        Err(PortError("down".into()))
    }

    async fn locale(&self, _c: &mut PgConnection, _u: Uuid) -> Result<Option<String>, PortError> {
        Err(PortError("down".into()))
    }

    async fn staff_with_permission(
        &self,
        _c: &mut PgConnection,
        _permission: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Err(PortError("down".into()))
    }
}

/// Users 1, 2 and 8 paid recently.
#[derive(Default)]
pub(crate) struct Paid {
    pub(crate) since: Mutex<Option<DateTime<Utc>>>,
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
pub(crate) struct Sink {
    pub(crate) pool: sqlx::PgPool,
    pub(crate) sent: Mutex<Vec<(String, CustomerMail, String)>>,
    pub(crate) cancel_after: Mutex<Option<usize>>,
    /// Every send fails as if the provider were unreachable.
    pub(crate) down: std::sync::atomic::AtomicBool,
    /// Every send fails with this error.
    pub(crate) error: Mutex<Option<NotifyError>>,
    /// Sends to these addresses fail with the error.
    pub(crate) errors: Mutex<Vec<(String, NotifyError)>>,
    /// How long every send takes.
    pub(crate) delay: Mutex<Duration>,
    /// When each send began.
    pub(crate) began: Mutex<Vec<std::time::Instant>>,
    /// Cancelled by the first send.
    pub(crate) shutdown: CancellationToken,
    pub(crate) active: AtomicUsize,
    /// Most sends that ran at the same time.
    pub(crate) peak: AtomicUsize,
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
        self.began.lock().unwrap().push(std::time::Instant::now());
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let delay = *self.delay.lock().unwrap();
        tokio::time::sleep(delay).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        self.shutdown.cancel();
        if self.down.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(NotifyError::Unreachable);
        }
        if let Some(e) = self.error.lock().unwrap().clone() {
            return Err(e);
        }
        let one = self
            .errors
            .lock()
            .unwrap()
            .iter()
            .find(|(a, _)| a == to)
            .cloned();
        if let Some((_, e)) = one {
            return Err(e);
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

pub(crate) struct Env {
    pub(crate) t: TestDb,
    pub(crate) sink: Arc<Sink>,
    pub(crate) paid: Arc<Paid>,
    /// Small batches, no pacing, no wait before another try.
    pub(crate) run: RunConfig,
}

impl Env {
    pub(crate) async fn new() -> Env {
        kit_http::i18n::register(mod_notify::MESSAGES);
        let t = TestDb::new(&[&mod_notify::MIGRATIONS]).await;
        kit_jobs::migrate(t.db().pool()).await.expect("kit_jobs");
        let sink = Arc::new(Sink {
            pool: t.db().pool().clone(),
            sent: Mutex::default(),
            cancel_after: Mutex::default(),
            down: Default::default(),
            error: Mutex::default(),
            errors: Mutex::default(),
            delay: Mutex::default(),
            began: Mutex::default(),
            shutdown: CancellationToken::new(),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        });
        Env {
            t,
            sink,
            paid: Arc::new(Paid::default()),
            run: RunConfig {
                batch_size: 2,
                per_second: 0,
                retry_delay: Duration::ZERO,
                ..RunConfig::default()
            },
        }
    }

    pub(crate) fn notify(&self) -> Notify {
        self.notify_on(self.t.db().clone())
    }

    pub(crate) fn notify_on(&self, db: kit_db::Db) -> Notify {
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
                .with_run_config(self.run),
            )
    }

    pub(crate) fn app(&self, perms: &[&str]) -> Router {
        self.app_on(self.notify(), perms)
    }

    pub(crate) fn app_on(&self, notify: Notify, perms: &[&str]) -> Router {
        self.app_as(notify, Some(Self::staff(perms)))
    }

    fn staff(perms: &[&str]) -> Principal {
        Principal {
            user_id: Some(uid(STAFF).to_string()),
            permissions: perms
                .iter()
                .map(|p| (*p).to_owned())
                .collect::<BTreeSet<_>>(),
            ..Default::default()
        }
    }

    /// `None`: nobody is signed in.
    pub(crate) fn app_as(&self, notify: Notify, principal: Option<Principal>) -> Router {
        Api::<Notify>::new()
            .module(mod_notify::routes())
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
            .layer(middleware::from_fn(kit_http::i18n::localize))
            .with_state(notify)
    }

    /// Staff with both permissions.
    pub(crate) fn full(&self) -> Router {
        self.app(&["campaigns.manage", "campaigns.send"])
    }

    /// Opted in: 1..=6, 9 and 10; opted out explicitly: 7; no row: 8.
    pub(crate) async fn seed_consent(&self) {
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

    pub(crate) async fn set_consent(&self, user: u128, on: bool) {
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

    pub(crate) async fn consent(&self, user: u128) -> Option<bool> {
        sqlx::query_scalar(
            "SELECT enabled FROM notify.notification_preferences
              WHERE user_id = $1 AND category = 'marketing' AND channel = 'email'",
        )
        .bind(uid(user))
        .fetch_optional(self.t.db().pool())
        .await
        .unwrap()
    }

    pub(crate) fn sent_to(&self) -> BTreeSet<String> {
        self.sink
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(to, _, _)| to.clone())
            .collect()
    }

    pub(crate) fn sent_count(&self) -> usize {
        self.sink.sent.lock().unwrap().len()
    }

    pub(crate) async fn run(&self) -> mod_notify::TickReport {
        self.notify().run_campaigns().await.expect("run")
    }
}

pub(crate) struct Resp {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) text: String,
}

impl Resp {
    pub(crate) fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }

    pub(crate) fn etag(&self) -> String {
        self.headers
            .get("etag")
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default()
    }
}

pub(crate) async fn call(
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
    };
    answer(app, req.unwrap()).await
}

/// What a browser sends for an HTML form.
pub(crate) async fn call_form(app: &Router, uri: &str, body: &'static str) -> Resp {
    let req = axum::http::Request::post(uri)
        .header("accept-language", "en")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body));
    answer(app, req.unwrap()).await
}

async fn answer(app: &Router, req: Request) -> Resp {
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

pub(crate) fn draft(audience: Value) -> Value {
    json!({
        "subject": "Winter offers",
        "body": "# Offers\n\nUp to **20%** off. [See](https://example.com/offers)",
        "format": "markdown",
        "locale": "en",
        "audience": audience,
    })
}

pub(crate) async fn create(app: &Router, audience: Value) -> (Uuid, String) {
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

pub(crate) async fn send(
    app: &Router,
    id: Uuid,
    etag: &str,
    key: &str,
    body: Option<Value>,
) -> Resp {
    call(
        app,
        "POST",
        &format!("/api/v1/admin/campaigns/{id}/send"),
        &[("if-match", etag), ("idempotency-key", key)],
        body,
    )
    .await
}

pub(crate) async fn get(app: &Router, id: Uuid) -> Value {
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

impl Env {
    pub(crate) async fn statuses(&self) -> Vec<(String, i64)> {
        sqlx::query_as(
            "SELECT status, count(*) FROM notify.campaign_recipients GROUP BY status ORDER BY status",
        )
        .fetch_all(self.t.db().pool())
        .await
        .unwrap()
    }

    /// A campaign to the six consenting customers, accepted for sending.
    pub(crate) async fn sending(&self) -> (Router, Uuid) {
        self.seed_consent().await;
        let app = self.full();
        let (id, etag) = create(&app, json!({})).await;
        let r = send(&app, id, &etag, "k", None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        (app, id)
    }
}
