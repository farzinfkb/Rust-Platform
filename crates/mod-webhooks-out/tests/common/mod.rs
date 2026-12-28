//! A workspace whose events go to receivers that answer what the test wants.
#![allow(dead_code, reason = "each file of tests uses a part")]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kit_crypto::Key;
use kit_db::sqlx::pool::PoolConnection;
use kit_db::sqlx::{self, AssertSqlSafe, PgPool, Postgres};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_jobs::Worker;
use kit_tenant::ScopeId;
use mod_events::Events;
use mod_events::core::EventType;
use mod_webhooks_out::core::Scheme;
use mod_webhooks_out::{
    Answer, Delivery, Endpoint, EndpointPatch, MIGRATIONS, NewEndpoint, QUEUE, Transport,
    WebhookError, WebhooksOut,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

pub(crate) const PAID: &str = "order.paid";
pub(crate) const SENT: &str = "order.sent";
pub(crate) const FLAGGED: &str = "order.flagged";
pub(crate) const PERSON: Uuid = Uuid::from_u128(1);
pub(crate) const LONG: Duration = Duration::from_secs(30);

/// A request as it left.
#[derive(Debug, Clone)]
pub(crate) struct Sent {
    pub(crate) url: String,
    pub(crate) headers: Vec<(&'static str, String)>,
    pub(crate) body: String,
}

impl Sent {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        let mut headers = self.headers.iter();
        headers
            .find(|(one, _)| *one == name)
            .map(|(_, value)| &**value)
    }
}

/// Answers in turn, and with 200 when nothing is left.
#[derive(Default)]
pub(crate) struct Net {
    pub(crate) sent: Mutex<Vec<Sent>>,
    pub(crate) answers: Mutex<VecDeque<Result<Answer, &'static str>>>,
    /// Holds every request while somebody has it.
    pub(crate) gate: tokio::sync::Mutex<()>,
}

#[async_trait]
impl Transport for Net {
    async fn check(&self, url: &str) -> Result<String, &'static str> {
        if url.contains("inner") {
            return Err("private_address");
        }
        Ok(url.to_owned())
    }

    async fn post(
        &self,
        url: &str,
        headers: &[(&'static str, String)],
        body: String,
    ) -> Result<Answer, &'static str> {
        self.sent.lock().unwrap().push(Sent {
            url: url.to_owned(),
            headers: headers.to_vec(),
            body,
        });
        let _open = self.gate.lock().await;
        let answer = self.answers.lock().unwrap().pop_front();
        answer.unwrap_or_else(|| {
            Ok(Answer {
                status: 200,
                body: b"ok".to_vec(),
            })
        })
    }
}

pub(crate) struct World {
    pub(crate) test: TestDb,
    pub(crate) net: Arc<Net>,
    pub(crate) app: WebhooksOut,
    pub(crate) events: Events,
    pub(crate) scope: ScopeId,
}

pub(crate) fn key(byte: u8) -> Key {
    Key::from_bytes([byte; 32])
}

impl World {
    pub(crate) async fn new() -> Self {
        let test = TestDb::new(&[&MIGRATIONS, &mod_events::MIGRATIONS]).await;
        kit_jobs::migrate(test.db().pool()).await.unwrap();
        let net = Arc::new(Net::default());
        let app = WebhooksOut::new(Arc::new(key(1)), net.clone(), &[PAID, SENT]);
        let events = Events::new(&[
            EventType::public(PAID),
            EventType::public(SENT),
            EventType::internal(FLAGGED),
        ])
        .consumer(Arc::new(app.clone()));
        Self {
            test,
            net,
            app,
            events,
            scope: ScopeId::from_uuid(new_id()),
        }
    }

    pub(crate) fn pool(&self) -> &PgPool {
        self.test.db().pool()
    }

    pub(crate) async fn conn(&self) -> PoolConnection<Postgres> {
        self.pool().acquire().await.unwrap()
    }

    pub(crate) async fn exec(&self, sql: &str) {
        let done = sqlx::raw_sql(AssertSqlSafe(sql.to_owned()));
        done.execute(self.pool()).await.unwrap();
    }

    pub(crate) async fn count(&self, from: &str) -> i64 {
        let sql = format!("SELECT count(*) FROM {from}");
        let count = sqlx::query_scalar(AssertSqlSafe(sql));
        count.fetch_one(self.pool()).await.unwrap()
    }

    pub(crate) async fn try_make(
        &self,
        url: &str,
        kinds: &[&str],
        scheme: Scheme,
    ) -> Result<(Endpoint, String), WebhookError> {
        let new = NewEndpoint {
            url: self.app.check_url(url).await?,
            description: "The shop".to_owned(),
            kinds: kinds.iter().map(|&kind| kind.to_owned()).collect(),
            scheme,
        };
        let mut tx = self.pool().begin().await.unwrap();
        let made = self.app.create(&mut tx, self.scope, &new, Some(PERSON));
        let (endpoint, secret) = made.await?;
        tx.commit().await.unwrap();
        Ok((endpoint, secret.to_string()))
    }

    pub(crate) async fn make(&self, url: &str) -> Uuid {
        let made = self.try_make(url, &[PAID], Scheme::Standard).await;
        made.unwrap().0.id
    }

    pub(crate) async fn endpoint(&self, id: Uuid) -> Endpoint {
        let mut conn = self.conn().await;
        self.app.get(&mut conn, self.scope, id).await.unwrap()
    }

    pub(crate) async fn switch(&self, id: Uuid, on: bool) -> Endpoint {
        let patch = EndpointPatch {
            on: Some(on),
            ..EndpointPatch::default()
        };
        let mut conn = self.conn().await;
        let changed = self.app.update(&mut conn, self.scope, id, &patch).await;
        changed.unwrap()
    }

    /// Something happens. Returns the id of the event, if somebody wants it.
    pub(crate) async fn happens(&self, kind: &str, subject: Option<Uuid>) -> Option<Uuid> {
        let mut tx = self.pool().begin().await.unwrap();
        let data = json!({"number": 17});
        let event = self
            .events
            .record(&mut tx, self.scope, kind, subject, data)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        event
    }

    pub(crate) async fn paid(&self) -> Uuid {
        self.happens(PAID, None).await.unwrap()
    }

    /// Works until no job is left.
    pub(crate) async fn work(&self) {
        let worker = Worker::new(self.pool().clone())
            .queues([QUEUE])
            .poll_interval(Duration::from_millis(5));
        let stop = CancellationToken::new();
        let running = tokio::spawn(self.app.register(worker).run(stop.clone()));
        let left = "kit_jobs.jobs WHERE status IN ('queued', 'running', 'failed')";
        tokio::time::timeout(LONG, async {
            while self.count(left).await > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        stop.cancel();
        running.await.unwrap();
        let dead = self.count("kit_jobs.jobs WHERE status = 'dead'").await;
        assert_eq!(dead, 0);
    }

    /// The time of the next attempt comes, and a sweep.
    pub(crate) async fn later(&self) {
        self.exec(
            "UPDATE webhooks_out.deliveries SET next_at = now() WHERE status = 'pending';
             UPDATE webhooks_out.endpoints SET paused_until = NULL",
        )
        .await;
        self.app.sweep_due(self.pool()).await.unwrap();
        self.work().await;
    }

    pub(crate) async fn log(&self, endpoint: Uuid) -> Vec<Delivery> {
        let mut conn = self.conn().await;
        let page = self
            .app
            .deliveries(&mut conn, self.scope, endpoint, None, None, 100);
        page.await.unwrap()
    }

    pub(crate) fn answer(&self, status: u16, times: usize) {
        let answer = Answer {
            status,
            body: b"no".to_vec(),
        };
        let mut answers = self.net.answers.lock().unwrap();
        answers.extend(std::iter::repeat_n(Ok(answer), times));
    }

    pub(crate) fn sent(&self) -> Vec<Sent> {
        std::mem::take(&mut *self.net.sent.lock().unwrap())
    }

    pub(crate) async fn retry(&self, delivery: Uuid) -> Result<(), WebhookError> {
        let mut tx = self.pool().begin().await.unwrap();
        self.app.retry(&mut tx, self.scope, delivery).await?;
        tx.commit().await.unwrap();
        Ok(())
    }
}

pub(crate) fn refusal<T>(result: Result<T, WebhookError>) -> &'static str {
    match result {
        Ok(_) => "it went through",
        Err(error) => error.code().1,
    }
}
