//! From the request to the handler, over a real database.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use kit_crypto::webhook::sign_body;
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_http::ApiError;
use kit_jobs::Worker;
use kit_tenant::ScopeId;
use kit_webhook_in::core::{Secrets, Verify};
use kit_webhook_in::{
    Accepted, Handled, Handler, Inbox, Intake, IntakeError, Limits, MAX_ATTEMPTS, MIGRATIONS,
    Malformed, NewEvent, QUEUE, RawEvent, Source, Subject, Then,
};
use ports::PortError;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use tokio_util::sync::CancellationToken;

const LONG: Duration = Duration::from_secs(30);
const HERE: &str = "203.0.113.7";
const BOT: &str = "bot-1";

/// The application: who there is, and how many times it was asked.
#[derive(Default)]
struct App {
    subjects: Mutex<HashMap<String, Subject>>,
    asked: AtomicUsize,
    broken: Mutex<bool>,
    /// How long it takes to answer.
    slow: Mutex<Duration>,
}

impl App {
    fn put(&self, name: &str, scope: ScopeId, secret: &str, then: Then) {
        let verify = Verify::BodyHmac {
            header: "x-signature",
            prefix: "",
            secrets: Secrets::new([secret]),
        };
        let subject = Subject::new(scope, verify, then);
        self.subjects
            .lock()
            .unwrap()
            .insert(name.to_owned(), subject);
    }

    fn asked(&self) -> usize {
        self.asked.swap(0, Ordering::SeqCst)
    }
}

#[async_trait]
impl Source for App {
    async fn subject(&self, name: &str) -> Result<Option<Subject>, PortError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let slow = *self.slow.lock().unwrap();
        tokio::time::sleep(slow).await;
        if *self.broken.lock().unwrap() {
            return Err(PortError("no answer".into()));
        }
        Ok(self.subjects.lock().unwrap().get(name).cloned())
    }

    /// A list of `[id, kind, anything]`.
    fn read(&self, _: &HeaderMap, body: &[u8]) -> Result<Vec<NewEvent>, Malformed> {
        let events: Vec<(String, String, Value)> =
            serde_json::from_slice(body).map_err(|_| Malformed)?;
        let events = events.into_iter();
        Ok(events
            .map(|(external_id, kind, payload)| NewEvent::new(external_id, kind, payload))
            .collect())
    }
}

/// Answers in turn, and with `Done` when nothing is left. Each time it writes a row.
#[derive(Default)]
struct Hand {
    answers: Mutex<VecDeque<Result<Handled, PortError>>>,
    seen: Mutex<Vec<RawEvent>>,
}

#[async_trait]
impl Handler for Hand {
    async fn handle(
        &self,
        conn: &mut PgConnection,
        event: &RawEvent,
    ) -> Result<Handled, PortError> {
        self.seen.lock().unwrap().push(event.clone());
        if event.kind == "broken.sql" {
            sqlx::query("SELECT 1 / 0").execute(&mut *conn).await.ok();
            return Ok(Handled::Done);
        }
        sqlx::query("INSERT INTO public.wrote VALUES ($1)")
            .bind(&event.external_id)
            .execute(conn)
            .await?;
        let answer = self.answers.lock().unwrap().pop_front();
        answer.unwrap_or(Ok(Handled::Done))
    }
}

struct World {
    test: TestDb,
    app: Arc<App>,
    hand: Arc<Hand>,
    intake: Intake,
    inbox: Inbox,
    scope: ScopeId,
}

impl World {
    async fn new(limits: Limits) -> Self {
        let test = TestDb::new(&[&MIGRATIONS]).await;
        let pool = test.db().pool();
        kit_jobs::migrate(pool).await.unwrap();
        let (app, hand) = (Arc::new(App::default()), Arc::new(Hand::default()));
        let scope = ScopeId::from_uuid(new_id());
        app.put(BOT, scope, "key", Then::Store);
        let world = World {
            intake: Intake::new(pool.clone(), "shop", app.clone(), limits),
            inbox: Inbox::new().handler("shop", hand.clone()),
            test,
            app,
            hand,
            scope,
        };
        world.exec("CREATE TABLE public.wrote (id text)").await;
        world
    }

    fn pool(&self) -> &PgPool {
        self.test.db().pool()
    }

    async fn exec(&self, sql: &str) {
        let done = sqlx::raw_sql(AssertSqlSafe(sql.to_owned()));
        done.execute(self.pool()).await.unwrap();
    }

    async fn count(&self, from: &str) -> i64 {
        let sql = format!("SELECT count(*) FROM {from}");
        let count = sqlx::query_scalar(AssertSqlSafe(sql));
        count.fetch_one(self.pool()).await.unwrap()
    }

    async fn from(
        &self,
        client: &str,
        name: &str,
        secret: &str,
        body: &str,
    ) -> Result<Accepted, IntakeError> {
        let mut headers = HeaderMap::new();
        let signature = sign_body(secret.as_bytes(), body.as_bytes());
        headers.insert("x-signature", signature.parse().unwrap());
        self.intake
            .accept(name, client, &headers, body.as_bytes())
            .await
    }

    /// A request, by the status that the service hears, or how many events were new and known.
    async fn send(&self, name: &str, secret: &str, body: &str) -> Result<(usize, usize), u16> {
        let sent = self.from(HERE, name, secret, body).await;
        sent.map(|a| (a.stored, a.known))
            .map_err(|e| ApiError::from(e).into_response().status().as_u16())
    }

    async fn event(&self, id: &str, kind: &str) {
        let body = json!([[id, kind, {"n": 1}]]).to_string();
        assert_eq!(self.send(BOT, "key", &body).await, Ok((1, 0)));
    }

    fn answer(&self, answer: &Result<Handled, &str>, times: usize) {
        let answer = || answer.map_err(|text| PortError(text.to_owned()));
        let mut answers = self.hand.answers.lock().unwrap();
        answers.extend((0..times).map(|_| answer()));
    }

    /// Runs every job that is due now.
    async fn work(&self) {
        let worker = Worker::new(self.pool().clone())
            .queues([QUEUE])
            .poll_interval(Duration::from_millis(5));
        let stop = CancellationToken::new();
        let running = tokio::spawn(self.inbox.register(worker).run(stop.clone()));
        let due = "kit_jobs.jobs WHERE status = 'running' OR (status IN ('queued', 'failed') AND run_at <= now())";
        tokio::time::timeout(LONG, async {
            while self.count(due).await > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        stop.cancel();
        running.await.unwrap();
        assert_eq!(self.count("kit_jobs.jobs WHERE status = 'dead'").await, 0);
    }

    /// The time of the next attempt comes.
    async fn later(&self) {
        self.exec("UPDATE kit_jobs.jobs SET run_at = now() WHERE status IN ('queued', 'failed')")
            .await;
        self.work().await;
    }

    /// Runs its jobs as its last attempt.
    async fn last_attempt(&self) {
        let last = format!("UPDATE webhook_in.events SET attempts = {MAX_ATTEMPTS} - 1");
        self.exec(&last).await;
        self.later().await;
    }

    async fn failed(&self) -> Vec<(String, String)> {
        let mut conn = self.pool().acquire().await.unwrap();
        let failed = self.inbox.failed(&mut conn, self.scope, None, 100).await;
        let failed = failed.unwrap().into_iter();
        failed.map(|one| (one.external_id, one.error)).collect()
    }

    /// Seconds until the next attempt of the only event that waits.
    async fn wait(&self) -> f64 {
        let sql = "SELECT extract(epoch FROM next_at - now())::float8 FROM webhook_in.events WHERE state = 'waiting'";
        sqlx::query_scalar(sql)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn an_event_is_stored_once_and_handled_once() {
    let w = World::new(Limits::default()).await;
    let body = json!([["1", "paid", {"text": "a\u{0}b"}], ["2", "sent", 5], ["1", "paid", 0]]);
    let body = body.to_string();
    assert_eq!(w.send(BOT, "key", &body).await, Ok((2, 1)));
    assert_eq!(w.send(BOT, "key", &body).await, Ok((0, 3)));
    w.work().await;
    let mut seen = w.hand.seen.lock().unwrap().clone();
    seen.sort_by(|a, b| a.external_id.cmp(&b.external_id));
    assert_eq!(seen.len(), 2);
    let first = &seen[0];
    assert_eq!((first.scope, &*first.subject), (w.scope, BOT));
    assert_eq!((&*first.kind, &*first.external_id), ("paid", "1"));
    assert_eq!(first.payload, json!({"text": "a\u{0}b"}));
    assert!(!format!("{first:?}").contains("text"));

    assert_eq!(w.send(BOT, "key", &body).await, Ok((0, 3)));
    w.work().await;
    assert_eq!(w.count("public.wrote").await, 2);
    let done = "webhook_in.events WHERE state = 'done' AND payload IS NULL";
    assert_eq!(w.count(done).await, 2);

    // The same id for somebody else is another event.
    w.app.put("bot-2", w.scope, "key", Then::Store);
    assert_eq!(w.send("bot-2", "key", &body).await, Ok((2, 1)));
    assert_eq!(w.send(BOT, "key", "[]").await, Ok((0, 0)));
    w.test.cleanup().await;
}

#[tokio::test]
async fn an_event_that_comes_several_times_at_once_is_one() {
    let w = World::new(Limits::default()).await;
    let (body, turned) = (
        json!([["1", "a", 0], ["2", "a", 0]]).to_string(),
        json!([["2", "a", 0], ["1", "a", 0]]).to_string(),
    );
    let (stored, again) = tokio::join!(
        futures_util::future::join_all((0..5).map(|_| w.send(BOT, "key", &body))),
        futures_util::future::join_all((0..5).map(|_| w.send(BOT, "key", &turned))),
    );
    let all = stored.into_iter().chain(again).map(Result::unwrap);
    let (stored, known) = all.fold((0, 0), |sum, one| (sum.0 + one.0, sum.1 + one.1));
    assert_eq!((stored, known), (2, 18));

    // A second job for one of them, as after a lost lease, and two workers.
    let id: Uuid = sqlx::query_scalar("SELECT id FROM webhook_in.events LIMIT 1")
        .fetch_one(w.pool())
        .await
        .unwrap();
    let twin = kit_jobs::Job::new(kit_webhook_in::PROCESS_JOB, id.to_string().into()).queue(QUEUE);
    kit_jobs::enqueue(w.pool(), twin).await.unwrap();
    tokio::join!(w.work(), w.work());
    assert_eq!(w.count("public.wrote").await, 2);
    w.test.cleanup().await;
}

#[tokio::test]
async fn what_a_service_hears() {
    let w = World::new(Limits::default().genuine(9)).await;
    assert_eq!(w.send(BOT, "other", "[]").await, Err(401));
    assert_eq!(w.send(BOT, "key", "{}").await, Err(400));
    for (id, kind) in [
        ("", "a"),
        ("1", ""),
        ("1", "a\u{0}"),
        (&*"x".repeat(201), "a"),
    ] {
        let body = json!([[id, kind, 0]]).to_string();
        assert_eq!(w.send(BOT, "key", &body).await, Err(400));
    }
    let many = json!(vec![("1", "a", 0); 1_001]).to_string();
    assert_eq!(w.send(BOT, "key", &many).await, Err(400));
    for name in ["bot-9", "", "a\u{0}", &"x".repeat(201)] {
        assert_eq!(w.send(name, "key", "[]").await, Err(404));
    }

    let body = json!([["1", "paid", 0]]).to_string();
    w.app.put("gone", w.scope, "key", Then::Drop);
    assert_eq!(w.send("gone", "key", &body).await, Ok((0, 0)));
    assert_eq!(w.send("gone", "other", &body).await, Err(401));
    let pause = Then::Refuse(StatusCode::SERVICE_UNAVAILABLE, "paused");
    w.app.put("rests", w.scope, "key", pause);
    assert_eq!(w.send("rests", "key", &body).await, Err(503));
    assert_eq!(w.count("webhook_in.events").await, 0);

    // Six genuine requests so far.
    for _ in 0..3 {
        assert_eq!(w.send(BOT, "key", "[]").await, Ok((0, 0)));
    }
    let refused = w.from(HERE, BOT, "key", "[]").await.unwrap_err();
    let IntakeError::TooMany { retry_after } = refused else {
        panic!("{refused:?}");
    };
    assert!((1..=60).contains(&retry_after));

    *w.app.broken.lock().unwrap() = true;
    assert_eq!(w.send("bot-3", "key", "[]").await, Err(500));
    *w.app.broken.lock().unwrap() = false;
    w.app.put("bot-3", w.scope, "key", Then::Store);
    w.exec("DROP TABLE webhook_in.events").await;
    assert_eq!(w.send("bot-3", "key", &body).await, Err(500));
    w.test.cleanup().await;
}

/// Whoever forges has the application asked once in a second at most, and shuts nobody out.
#[tokio::test]
async fn a_forger_costs_nothing_and_blocks_nobody() {
    let w = World::new(Limits::default()).await;
    assert_eq!(w.send(BOT, "key", "[]").await, Ok((0, 0)));
    assert_eq!(w.app.asked(), 1);
    let start = Instant::now();
    for _ in 0..60 {
        assert_eq!(w.send(BOT, "guess", "[]").await, Err(401));
    }
    assert_eq!(w.send(BOT, "guess", "[]").await, Err(429));
    let seconds = usize::try_from(start.elapsed().as_secs()).unwrap();
    assert!(w.app.asked() <= 1 + seconds, "not for each");
    // The service itself, from the same network.
    assert_eq!(w.send(BOT, "key", "[]").await, Ok((0, 0)));
    let elsewhere = w.from("198.51.100.1", BOT, "guess", "[]").await;
    assert!(matches!(elsewhere, Err(IntakeError::InvalidSignature)));
    w.test.cleanup().await;
}

/// Names that nobody has are asked for once each, and only so many.
#[tokio::test]
async fn invented_names_end_soon() {
    let w = World::new(Limits::default()).await;
    assert_eq!(w.send(BOT, "key", "[]").await, Ok((0, 0)));
    for _ in 0..100 {
        assert_eq!(w.send("deleted", "key", "[]").await, Err(404));
    }
    assert_eq!(w.app.asked(), 2);
    for n in 1..60 {
        assert_eq!(w.send(&format!("x{n}"), "key", "[]").await, Err(404));
    }
    assert_eq!(w.app.asked(), 59);
    assert_eq!(w.send("x99", "key", "[]").await, Err(429));
    assert_eq!(w.send("deleted", "key", "[]").await, Err(404));
    assert_eq!(w.app.asked(), 0);
    assert_eq!(w.send(BOT, "key", "[]").await, Ok((0, 0)));
    let elsewhere = w.from("198.51.100.1", "x99", "key", "[]").await;
    assert!(matches!(elsewhere, Err(IntakeError::NotFound)));
    w.test.cleanup().await;
}

/// Those who ask at the same time are no way around the limits.
#[tokio::test]
async fn names_that_are_asked_for_at_once() {
    let w = World::new(Limits::default()).await;
    *w.app.slow.lock().unwrap() = Duration::from_millis(5);
    let same = (0..50).map(|_| w.send(BOT, "key", "[]"));
    let same = futures_util::future::join_all(same).await;
    assert!(same.into_iter().all(|one| one == Ok((0, 0))));
    assert_eq!(w.app.asked(), 1);

    let names: Vec<String> = (0..200).map(|n| format!("x{n}")).collect();
    let sent = names.iter().map(|name| w.send(name, "key", "[]"));
    let sent = futures_util::future::join_all(sent).await;
    let of = |status| sent.iter().filter(|one| **one == Err(status)).count();
    assert_eq!((of(404), of(429)), (60, 140));
    assert_eq!(w.app.asked(), 60);
    w.test.cleanup().await;
}

/// Who hangs up before the answer has not asked for free.
#[tokio::test]
async fn names_that_nobody_waits_for() {
    let w = World::new(Limits::default()).await;
    *w.app.slow.lock().unwrap() = Duration::from_millis(300);
    let hang_up = async |name: &str| {
        let sent = tokio::time::timeout(Duration::from_millis(5), w.send(name, "key", "[]"));
        assert!(sent.await.is_err());
    };
    for _ in 0..10 {
        hang_up(BOT).await;
    }
    assert_eq!(w.send(BOT, "key", "[]").await, Ok((0, 0)));
    assert_eq!(w.app.asked(), 1);

    let names: Vec<String> = (0..20).map(|n| format!("x{n}")).collect();
    futures_util::future::join_all(names.iter().map(|name| hang_up(name))).await;
    assert_eq!(w.app.asked(), 4, "as many as have a place");
    *w.app.slow.lock().unwrap() = Duration::ZERO;
    for n in 0..60 {
        assert_eq!(w.send(&format!("x{n}"), "key", "[]").await, Err(404));
    }
    assert_eq!(w.app.asked(), 56, "the four are known");
    assert_eq!(w.send("x60", "key", "[]").await, Err(429));
    w.test.cleanup().await;
}

/// All accounts of a service come from the same few addresses.
#[tokio::test]
async fn names_that_somebody_has_cost_nothing() {
    let w = World::new(Limits::default()).await;
    let names: Vec<String> = (0..100).map(|n| format!("bot-{n}")).collect();
    for name in &names {
        w.app.put(name, w.scope, "key", Then::Store);
    }
    let sent = names.iter().map(|name| w.send(name, "key", "[]"));
    let sent = futures_util::future::join_all(sent).await;
    assert!(sent.into_iter().all(|one| one == Ok((0, 0))));
    w.test.cleanup().await;
}

#[tokio::test]
async fn an_application_that_does_not_answer() {
    let w = World::new(Limits::default()).await;
    *w.app.slow.lock().unwrap() = Duration::from_secs(3_600);
    tokio::time::pause();
    let waiting = ["x1", "x2", "x3", "x4", "x5", BOT, BOT].map(|name| w.send(name, "key", "[]"));
    let waiting = futures_util::future::join_all(waiting).await;
    assert!(waiting.into_iter().all(|one| one == Err(500)));
    *w.app.slow.lock().unwrap() = Duration::ZERO;
    assert_eq!(w.send(BOT, "key", "[]").await, Ok((0, 0)));
    tokio::time::resume();
    w.test.cleanup().await;
}

#[tokio::test]
async fn a_new_secret_counts_soon() {
    let w = World::new(Limits::default()).await;
    assert_eq!(w.send(BOT, "key", "[]").await, Ok((0, 0)));
    w.app.put(BOT, w.scope, "new", Then::Store);
    assert_eq!(w.send(BOT, "key", "[]").await, Ok((0, 0)), "for a moment");
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert_eq!(w.send(BOT, "new", "[]").await, Ok((0, 0)));
    assert_eq!(w.send(BOT, "key", "[]").await, Err(401));
    w.test.cleanup().await;
}

#[tokio::test]
async fn a_failure_is_tried_again_and_then_kept() {
    let w = World::new(Limits::default()).await;
    w.answer(&Err("no luck"), 8);
    w.event("1", "paid").await;
    let start: f64 = sqlx::query_scalar("SELECT extract(epoch FROM now())::float8")
        .fetch_one(w.pool())
        .await
        .unwrap();
    w.work().await;
    let sql = "SELECT extract(epoch FROM next_at)::float8 FROM webhook_in.events";
    let next: f64 = sqlx::query_scalar(sql).fetch_one(w.pool()).await.unwrap();
    assert!(next - start > 1.4, "{}", next - start);
    assert!(w.wait().await <= 3.0);
    assert_eq!(w.count("public.wrote").await, 0, "undone");
    for _ in 2..MAX_ATTEMPTS {
        w.later().await;
    }
    let last = w.wait().await;
    assert!(last > 96.0 && last <= 192.0, "{last}");
    assert!(w.failed().await.is_empty());
    w.later().await;
    assert_eq!(w.failed().await, [("1".to_owned(), "no luck".to_owned())]);
    assert_eq!(w.count("kit_jobs.jobs WHERE status <> 'done'").await, 0);
    assert_eq!(w.hand.seen.lock().unwrap().len(), 8);

    // Another workspace has no say in it.
    let mut conn = w.pool().acquire().await.unwrap();
    let id: Uuid = sqlx::query_scalar("SELECT id FROM webhook_in.events")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    let other = ScopeId::from_uuid(new_id());
    assert!(!w.inbox.retry(&mut conn, other, id).await.unwrap());
    assert!(!w.inbox.dismiss(&mut conn, other, id).await.unwrap());
    let others = w.inbox.failed(&mut conn, other, None, 10).await;
    assert!(others.unwrap().is_empty());
    let page = w.inbox.failed(&mut conn, w.scope, Some(id), 10).await;
    assert!(page.unwrap().is_empty(), "before the first one");

    w.answer(&Err("still not"), 8);
    assert!(w.inbox.retry(&mut conn, w.scope, id).await.unwrap());
    assert!(!w.inbox.retry(&mut conn, w.scope, id).await.unwrap());
    w.work().await;
    for _ in 1..MAX_ATTEMPTS {
        w.later().await;
    }
    assert_eq!(w.failed().await[0].1, "still not");
    // The service sends it again: tried again too.
    let body = json!([["1", "paid", 0]]).to_string();
    assert_eq!(w.send(BOT, "key", &body).await, Ok((0, 1)));
    w.work().await;
    assert!(w.failed().await.is_empty());
    assert_eq!(w.count("public.wrote").await, 1);
    drop(conn);
    w.test.cleanup().await;
}

/// Somebody tries it again when it has failed, but the job that had it fail has not ended.
#[tokio::test]
async fn an_event_is_tried_again_at_once() {
    let w = World::new(Limits::default()).await;
    w.exec(
        "CREATE FUNCTION public.wait() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
             IF EXISTS (SELECT FROM webhook_in.events WHERE state = 'failed') THEN
                 PERFORM pg_advisory_xact_lock(7);
             END IF;
             RETURN NULL;
         END $$;
         CREATE TRIGGER wait BEFORE UPDATE ON kit_jobs.jobs FOR EACH STATEMENT EXECUTE FUNCTION public.wait()",
    )
    .await;
    w.answer(&Err("no luck"), 1);
    w.event("1", "paid").await;
    // Held before the attempt starts, or the job can be over first.
    let mut conn = w.pool().acquire().await.unwrap();
    let mut held = w.pool().begin().await.unwrap();
    let hold = sqlx::query("SELECT pg_advisory_xact_lock(7)");
    hold.execute(&mut *held).await.unwrap();
    let sql = "SELECT id FROM webhook_in.events";
    let id: Uuid = sqlx::query_scalar(sql).fetch_one(&mut *conn).await.unwrap();
    let retry = async {
        // The event has failed and its job is about to end. Before that the job would not be held.
        w.test.wait_for_locks(1).await;
        assert!(w.inbox.retry(&mut conn, w.scope, id).await.unwrap());
        let running = w.count("kit_jobs.jobs WHERE status = 'running'").await;
        held.commit().await.unwrap();
        running
    };
    let retry = tokio::time::timeout(LONG, retry);
    let ((), running) = tokio::join!(w.last_attempt(), retry);
    assert_eq!(running.unwrap(), 1);
    assert_eq!(w.count("public.wrote").await, 1);
    drop(conn);
    w.test.cleanup().await;
}

/// A handler that did not notice that its transaction is lost.
#[tokio::test]
async fn done_means_that_it_was_written() {
    let w = World::new(Limits::default()).await;
    w.event("1", "broken.sql").await;
    w.work().await;
    for _ in 1..MAX_ATTEMPTS {
        w.later().await;
    }
    assert_eq!(w.failed().await.len(), 1);
    let mut conn = w.pool().acquire().await.unwrap();
    let id = w.inbox.failed(&mut conn, w.scope, None, 1).await.unwrap()[0].id;
    assert!(w.inbox.dismiss(&mut conn, w.scope, id).await.unwrap());
    assert!(!w.inbox.dismiss(&mut conn, w.scope, id).await.unwrap());
    let done = "webhook_in.events WHERE state = 'done' AND payload IS NULL";
    assert_eq!(w.count(done).await, 1);

    // Nobody handles this service.
    let inbox = Inbox::new();
    let w = World { inbox, ..w };
    w.event("2", "paid").await;
    w.work().await;
    for _ in 1..MAX_ATTEMPTS {
        w.later().await;
    }
    assert_eq!(w.failed().await[0].1, "no_handler");
    drop(conn);
    w.test.cleanup().await;
}

#[tokio::test]
async fn waiting_costs_no_attempt() {
    let w = World::new(Limits::default()).await;
    let pause = Duration::from_secs(300);
    w.answer(&Ok(Handled::Later(pause)), 12);
    w.event("1", "paid").await;
    w.work().await;
    let left = w.wait().await;
    assert!(left > 150.0 && left <= 300.0, "{left}");
    for _ in 1..12 {
        w.later().await;
    }
    assert_eq!(w.count("public.wrote").await, 0);

    w.answer(&Ok(Handled::NotReady), 10);
    for _ in 0..10 {
        w.later().await;
    }
    let left = w.wait().await;
    assert!(left > 0.0 && left <= 60.0, "{left}");
    w.exec("UPDATE webhook_in.events SET unready_since = now() - interval '10 minutes'")
        .await;
    w.answer(&Ok(Handled::NotReady), 1);
    w.later().await;
    assert_eq!(w.failed().await, [("1".to_owned(), "not_ready".to_owned())]);
    w.test.cleanup().await;
}

/// The time counts from when the handler last began to say so.
#[tokio::test]
async fn not_ready_begins_anew_after_another_answer() {
    let w = World::new(Limits::default()).await;
    w.answer(&Ok(Handled::NotReady), 1);
    w.event("1", "paid").await;
    w.work().await;
    let long = "UPDATE webhook_in.events SET unready_since = now() - interval '10 minutes'";
    let since = "webhook_in.events WHERE unready_since IS NOT NULL";
    for other in [Ok(Handled::Later(Duration::MAX)), Err("no luck")] {
        w.exec(long).await;
        w.answer(&other, 1);
        w.later().await;
        assert_eq!(w.count(since).await, 0);
        w.answer(&Ok(Handled::NotReady), 1);
        w.later().await;
        assert_eq!(w.count(since).await, 1);
    }
    assert!(w.failed().await.is_empty());

    w.answer(&Ok(Handled::Later(Duration::MAX)), 1);
    w.later().await;
    let left = w.wait().await;
    assert!(left > 80_000.0 && left <= 86_400.0, "{left}");
    w.answer(&Ok(Handled::Later(Duration::ZERO)), 1);
    w.later().await;
    assert!(w.wait().await <= 1.0);
    w.test.cleanup().await;
}

/// Its job is gone, or its process died each time.
#[tokio::test]
async fn an_event_without_a_job_is_found() {
    let w = World::new(Limits::default()).await;
    w.event("1", "paid").await;
    w.exec("DELETE FROM kit_jobs.jobs").await;
    assert_eq!(
        w.inbox.sweep_due(w.pool(), 10).await.unwrap(),
        0,
        "too soon"
    );
    let past = "UPDATE webhook_in.events SET next_at = now() - interval '1 minute'";
    w.exec(past).await;
    assert_eq!(w.inbox.sweep_due(w.pool(), 10).await.unwrap(), 1);
    assert_eq!(w.inbox.sweep_due(w.pool(), 10).await.unwrap(), 0);
    w.exec("UPDATE webhook_in.events SET attempts = 8").await;
    w.work().await;
    let failed = [("1".to_owned(), "interrupted".to_owned())];
    assert_eq!(w.failed().await, failed);
    assert!(w.hand.seen.lock().unwrap().is_empty());
    w.test.cleanup().await;
}

/// Events whose jobs are only late do not hide the ones without a job.
#[tokio::test]
async fn the_sweep_gets_past_a_backlog() {
    let w = World::new(Limits::default()).await;
    for id in ["1", "2", "3"] {
        w.event(id, "paid").await;
    }
    w.exec(
        "DELETE FROM kit_jobs.jobs WHERE payload #>> '{}' =
             (SELECT id::text FROM webhook_in.events WHERE external_id = '3');
         UPDATE webhook_in.events SET next_at = now() - make_interval(mins => 10 - external_id::int)",
    )
    .await;
    let waiting = "kit_jobs.jobs WHERE status = 'queued'";
    assert_eq!(w.inbox.sweep_due(w.pool(), 2).await.unwrap(), 2);
    assert_eq!(w.count(waiting).await, 2);
    assert_eq!(w.inbox.sweep_due(w.pool(), 2).await.unwrap(), 1);
    assert_eq!(w.count(waiting).await, 3);
    assert_eq!(w.inbox.sweep_due(w.pool(), 2).await.unwrap(), 0);
    w.work().await;
    assert_eq!(w.count("public.wrote").await, 3);
    w.test.cleanup().await;
}

#[tokio::test]
async fn events_are_forgotten() {
    let w = World::new(Limits::default()).await;
    w.app.put("bot-2", w.scope, "key", Then::Store);
    let body = json!([["1", "a", 0], ["2", "a", 0], ["3", "a", 0]]).to_string();
    for name in [BOT, "bot-2"] {
        assert_eq!(w.send(name, "key", &body).await, Ok((3, 0)));
    }
    let old = "UPDATE webhook_in.events SET created_at = now() - interval '30 days'";
    w.exec(&format!("{old} WHERE external_id = '1'")).await;
    assert_eq!(w.inbox.prune(w.pool(), 1).await.unwrap(), 1);
    assert_eq!(w.inbox.prune(w.pool(), 10).await.unwrap(), 1);
    assert_eq!(w.inbox.prune(w.pool(), 10).await.unwrap(), 0);
    let mut conn = w.pool().acquire().await.unwrap();
    let inbox = &w.inbox;
    let gone = inbox.delete_subject(&mut conn, w.scope, "shop", BOT, 10);
    assert_eq!(gone.await.unwrap(), 2);
    let gone = inbox.delete_scope(&mut conn, w.scope, 1).await;
    assert_eq!(gone.unwrap(), 1);
    let other = ScopeId::from_uuid(new_id());
    let gone = inbox.delete_scope(&mut conn, other, 10).await;
    assert_eq!(gone.unwrap(), 0);
    assert_eq!(w.count("webhook_in.events").await, 1);
    // The jobs that are left find nothing.
    w.work().await;
    assert_eq!(w.count("public.wrote").await, 1);
    drop(conn);
    w.test.cleanup().await;
}

/// With many rows of others, each statement finds its own by an index.
#[tokio::test]
async fn nothing_reads_the_whole_table() {
    let w = World::new(Limits::default()).await;
    w.exec(
        "INSERT INTO webhook_in.events (id, scope_id, provider, subject, external_id, kind, payload, state, created_at)
         SELECT gen_random_uuid(), md5((n % 500)::text)::uuid, 'shop', 'bot', n::text, 'a', '0',
                CASE WHEN n % 100 = 0 THEN 'failed' WHEN n % 101 = 0 THEN 'waiting' ELSE 'done' END,
                now() - n * interval '1 minute'
           FROM generate_series(1, 20000) n;
         ANALYZE webhook_in.events",
    )
    .await;
    let scope = "'00000000-0000-0000-0000-000000000001'";
    for sql in [
        "SELECT id FROM webhook_in.events WHERE state = 'waiting' AND next_at <= now() - interval '1 minute'
          ORDER BY next_at LIMIT 100"
            .to_owned(),
        "SELECT id FROM webhook_in.events WHERE created_at <= now() - make_interval(days => 30)
          ORDER BY created_at LIMIT 100"
            .to_owned(),
        format!(
            "SELECT id FROM webhook_in.events WHERE scope_id = {scope} AND state = 'failed' ORDER BY id DESC LIMIT 100"
        ),
        format!(
            "SELECT id FROM webhook_in.events WHERE scope_id = {scope}
              ORDER BY provider, subject, external_id LIMIT 100"
        ),
        format!(
            "SELECT id FROM webhook_in.events WHERE scope_id = {scope} AND provider = 'shop' AND subject = 'bot'
              ORDER BY external_id LIMIT 100"
        ),
        format!(
            "SELECT id FROM webhook_in.events WHERE scope_id = {scope} AND provider = 'shop' AND subject = 'bot'
                AND external_id = ANY (ARRAY['1', '2']) AND state = 'failed' ORDER BY external_id LIMIT 2"
        ),
    ] {
        let plan: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!("EXPLAIN {sql}")))
            .fetch_all(w.pool())
            .await
            .unwrap();
        let plan = plan.join("\n");
        assert!(!plan.contains("Seq Scan"), "{sql}\n{plan}");
    }
    w.test.cleanup().await;
}
