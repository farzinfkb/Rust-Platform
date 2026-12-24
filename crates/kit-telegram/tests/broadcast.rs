//! Broadcasts against a real database and a mocked Bot API.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Mock, err, message, ok, spawn, spawn_delayed};
use kit_db::{Uuid, sqlx, testing::TestDb};
use kit_jobs::{Backoff, CancellationToken, JobError, Worker};
use kit_telegram::{BroadcastSpec, Broadcasts, CallGate, CallPass, RateLimiter, broadcast};

async fn db() -> TestDb {
    let t = TestDb::new(&[&kit_telegram::MIGRATIONS]).await;
    kit_jobs::migrate(t.db().pool()).await.unwrap();
    t
}

async fn count(t: &TestDb, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(t.db().pool())
        .await
        .unwrap()
}

fn spec(text: &str) -> BroadcastSpec {
    BroadcastSpec::new(text)
}

#[tokio::test]
async fn pruning_removes_old_finished_broadcasts_in_batches_and_keeps_the_rest() {
    let t = db().await;
    let b = Broadcasts::new(t.db().clone());
    let old = b
        .create(&spec("old"), &[1, 2, 3, 4, 5, 6, 7])
        .await
        .unwrap();
    let recent = b.create(&spec("recent"), &[1, 2]).await.unwrap();
    let running = b.create(&spec("running"), &[1]).await.unwrap();
    let orphan = b.begin(&spec("orphan")).await.unwrap();
    let stopped = b.create(&spec("stopped"), &[1, 2]).await.unwrap();
    stop(&t, stopped).await;
    sqlx::query("UPDATE tg.broadcasts SET finished_at = now() - interval '200 days' WHERE id = $1")
        .bind(stopped)
        .execute(t.db().pool())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE tg.broadcasts SET status = 'done', finished_at = now() - interval '200 days'
          WHERE id = $1",
    )
    .bind(old)
    .execute(t.db().pool())
    .await
    .unwrap();
    sqlx::query("UPDATE tg.broadcasts SET status = 'done', finished_at = now() WHERE id = $1")
        .bind(recent)
        .execute(t.db().pool())
        .await
        .unwrap();
    // A `running` one is never pruned however old; a `queued` one without recipients is.
    sqlx::query("UPDATE tg.broadcasts SET status = 'running', created_at = now() - interval '300 days' WHERE id = $1")
        .bind(running)
        .execute(t.db().pool())
        .await
        .unwrap();
    sqlx::query("UPDATE tg.broadcasts SET created_at = now() - interval '300 days' WHERE id = $1")
        .bind(orphan)
        .execute(t.db().pool())
        .await
        .unwrap();

    // Batches of three: nine recipients (done and stopped) take four statements; then three
    // broadcast rows.
    assert_eq!(b.prune_with(180, 3).await.unwrap(), 9 + 3);
    assert_eq!(count(&t, "SELECT count(*) FROM tg.broadcasts").await, 2);
    assert_eq!(
        count(&t, "SELECT count(*) FROM tg.broadcast_recipients").await,
        3
    );
    assert!(b.status(recent).await.unwrap().is_some());
    assert!(b.status(running).await.unwrap().is_some());
    assert_eq!(b.prune_with(180, 3).await.unwrap(), 0);
    t.cleanup().await;
}

#[tokio::test]
async fn a_broadcast_built_in_chunks_is_queued_once_when_started() {
    let t = db().await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.begin(&spec("chunks")).await.unwrap();
    b.add_recipients(id, &[1, 2, 3]).await.unwrap();
    b.add_recipients(id, &[3, 4]).await.unwrap();
    assert_eq!(b.status(id).await.unwrap().unwrap().total, 4);
    assert_eq!(
        count(
            &t,
            "SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'tg.broadcast'"
        )
        .await,
        0,
        "nothing is queued before start"
    );
    b.start(id).await.unwrap();
    b.start(id).await.unwrap();
    assert_eq!(
        count(
            &t,
            "SELECT count(*) FROM kit_jobs.jobs WHERE kind = 'tg.broadcast'"
        )
        .await,
        1
    );
    t.cleanup().await;
}

#[tokio::test]
async fn broadcast_records_per_recipient_results() {
    let t = db().await;
    let mock = spawn(|r| match r.json()["chat_id"].as_i64().unwrap() {
        2 => err(403, "Forbidden: bot was blocked by the user", None),
        3 => err(400, "Bad Request: chat not found", None),
        c => ok(message(c, 100 + c)),
    })
    .await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("hello all"), &[3, 1, 2, 1]).await.unwrap();
    assert_eq!(b.status(id).await.unwrap().unwrap().total, 3);

    broadcast::run_broadcast(
        t.db(),
        &mock.client(),
        &RateLimiter::new(1000),
        id,
        &CancellationToken::new(),
    )
    .await
    .unwrap();

    let s = b.status(id).await.unwrap().unwrap();
    assert_eq!(
        (s.status.as_str(), s.sent, s.blocked, s.failed, s.pending),
        ("done", 1, 1, 1, 0)
    );
    assert!(s.finished_at.is_some());
    let rec = b.recipients(id).await.unwrap();
    assert_eq!(rec[0].status, "sent");
    assert_eq!(rec[0].message_id, Some(101));
    assert_eq!(
        (rec[1].status.as_str(), rec[1].error_code.as_deref()),
        ("blocked", Some("403"))
    );
    assert_eq!(
        (rec[2].status.as_str(), rec[2].error_code.as_deref()),
        ("failed", Some("400"))
    );
    assert_eq!(mock.requests()[0].json()["text"], "hello all");
    t.cleanup().await;
}

#[tokio::test]
async fn broadcast_pauses_on_transient_errors_and_resumes_without_resending() {
    let t = db().await;
    let broken = Arc::new(Mutex::new(true));
    let flag = broken.clone();
    let mock = spawn(move |r| {
        let chat = r.json()["chat_id"].as_i64().unwrap();
        if chat == 3 && *flag.lock().unwrap() {
            err(502, "Bad Gateway", None)
        } else {
            ok(message(chat, 1))
        }
    })
    .await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("x"), &[1, 2, 3, 4]).await.unwrap();
    let limiter = RateLimiter::new(1000);

    let e = broadcast::run_broadcast(
        t.db(),
        &mock.client(),
        &limiter,
        id,
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, JobError::Retry(_)));
    let s = b.status(id).await.unwrap().unwrap();
    // Chat 3 does not hold back chat 4.
    assert_eq!((s.status.as_str(), s.sent, s.pending), ("running", 3, 1));

    *broken.lock().unwrap() = false;
    broadcast::run_broadcast(
        t.db(),
        &mock.client(),
        &limiter,
        id,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let s = b.status(id).await.unwrap().unwrap();
    assert_eq!((s.status.as_str(), s.sent, s.pending), ("done", 4, 0));
    // Chats 1, 2 and 4 were sent exactly once; 3 was tried four times, then succeeded.
    let sent_to = |c: i64| {
        mock.requests()
            .iter()
            .filter(|r| r.json()["chat_id"] == c)
            .count()
    };
    assert_eq!(
        (sent_to(1), sent_to(2), sent_to(3), sent_to(4)),
        (1, 1, 5, 1)
    );
    t.cleanup().await;
}

#[tokio::test]
async fn broadcast_waits_out_a_long_retry_after_instead_of_failing_the_job() {
    let t = db().await;
    let limited = Arc::new(Mutex::new(true));
    let flag = limited.clone();
    let mock = spawn(move |r| {
        let chat = r.json()["chat_id"].as_i64().unwrap();
        if chat == 2 && std::mem::take(&mut *flag.lock().unwrap()) {
            err(429, "Too Many Requests: retry after 1", Some(1))
        } else {
            ok(message(chat, 1))
        }
    })
    .await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("x"), &[1, 2, 3]).await.unwrap();
    // The client itself does not wait (its limit is below `retry_after`): the run must.
    let client = mock.client().with_max_retry_wait(Duration::ZERO);
    let started = Instant::now();
    broadcast::run_broadcast(
        t.db(),
        &client,
        &RateLimiter::new(1000),
        id,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(1));
    let s = b.status(id).await.unwrap().unwrap();
    assert_eq!((s.status.as_str(), s.sent, s.pending), ("done", 3, 0));

    // Shutdown ends the wait at once.
    *limited.lock().unwrap() = true;
    let id = b.create(&spec("y"), &[2]).await.unwrap();
    let stop = CancellationToken::new();
    let cancel = stop.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });
    let started = Instant::now();
    let e = broadcast::run_broadcast(t.db(), &client, &RateLimiter::new(1000), id, &stop)
        .await
        .unwrap_err();
    assert!(matches!(e, JobError::Retry(_)));
    assert!(started.elapsed() < Duration::from_secs(1));
    t.cleanup().await;
}

#[tokio::test]
async fn broadcast_stops_on_shutdown_and_rejects_bad_token() {
    let t = db().await;
    let b = Broadcasts::new(t.db().clone());
    let mock = spawn(|r| ok(message(r.json()["chat_id"].as_i64().unwrap(), 1))).await;
    let id = b.create(&spec("x"), &[1]).await.unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        broadcast::run_broadcast(
            t.db(),
            &mock.client(),
            &RateLimiter::new(1000),
            id,
            &cancelled
        )
        .await
        .is_err()
    );
    assert!(mock.requests().is_empty());

    let bad = spawn(|_| err(401, "Unauthorized", None)).await;
    let e = broadcast::run_broadcast(
        t.db(),
        &bad.client(),
        &RateLimiter::new(1000),
        id,
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, JobError::Fatal(_)));
    t.cleanup().await;
}

#[tokio::test]
async fn broadcast_job_runs_on_a_worker() {
    let t = db().await;
    let mock = spawn(|r| ok(message(r.json()["chat_id"].as_i64().unwrap(), 1))).await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("via worker"), &[10, 20, 30]).await.unwrap();

    let worker = broadcast::register(
        Worker::new(t.db().pool().clone())
            .queues([broadcast::BULK_QUEUE])
            .poll_interval(Duration::from_millis(20))
            .backoff(Backoff {
                base: Duration::from_millis(10),
                max: Duration::from_millis(40),
            }),
        t.db().clone(),
        mock.client(),
        Arc::new(RateLimiter::new(1000)),
    );
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(worker.run(cancel.clone()));
    let mut done = false;
    for _ in 0..200 {
        if b.status(id).await.unwrap().unwrap().status == "done" {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    cancel.cancel();
    handle.await.unwrap();
    assert!(done, "broadcast did not finish");
    assert_eq!(b.status(id).await.unwrap().unwrap().sent, 3);
    t.cleanup().await;
}

#[tokio::test]
async fn rate_limiter_paces_sends() {
    let l = RateLimiter::new(50); // 20 ms apart
    let start = std::time::Instant::now();
    for _ in 0..6 {
        l.acquire().await;
    }
    assert!(
        start.elapsed() >= Duration::from_millis(95),
        "{:?}",
        start.elapsed()
    );
}

// ------------------------------------------------------------------ failures and concurrency

/// One run with a fresh limiter fast enough not to matter.
async fn run(t: &TestDb, mock: &Mock, id: Uuid) -> Result<(), JobError> {
    broadcast::run_broadcast(
        t.db(),
        &mock.client(),
        &RateLimiter::new(1000),
        id,
        &CancellationToken::new(),
    )
    .await
}

fn chat_of(r: &common::Req) -> i64 {
    r.json()["chat_id"].as_i64().unwrap()
}

fn calls_to(mock: &Mock, chat: i64) -> usize {
    mock.requests()
        .iter()
        .filter(|r| chat_of(r) == chat)
        .count()
}

/// Answers 502 to the first `times` calls for `chat`.
fn failing_first(chat: i64, times: usize) -> impl Fn(&common::Req) -> common::Reply {
    let seen = AtomicUsize::new(0);
    move |r| {
        let c = chat_of(r);
        if c == chat && seen.fetch_add(1, Ordering::SeqCst) < times {
            err(502, "Bad Gateway", None)
        } else {
            ok(message(c, 1))
        }
    }
}

#[tokio::test]
async fn a_temporary_error_is_repeated_within_the_run() {
    let t = db().await;
    let mock = spawn(failing_first(2, 2)).await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("x"), &[1, 2, 3]).await.unwrap();
    run(&t, &mock, id).await.unwrap();
    let s = b.status(id).await.unwrap().unwrap();
    assert_eq!((s.status.as_str(), s.sent, s.pending), ("done", 3, 0));
    assert_eq!((calls_to(&mock, 1), calls_to(&mock, 2)), (1, 3));
    t.cleanup().await;
}

/// A worker for the queue of broadcasts that repeats a failed job after an hour.
fn patient_worker(t: &TestDb, mock: &Mock) -> Worker {
    let hour = Duration::from_secs(3600);
    broadcast::register(
        Worker::new(t.db().pool().clone())
            .queues([broadcast::BULK_QUEUE])
            .poll_interval(Duration::from_millis(20))
            .backoff(Backoff {
                base: hour,
                max: hour,
            }),
        t.db().clone(),
        mock.client(),
        Arc::new(RateLimiter::new(1000)),
    )
}

/// A run that got somewhere hands over to a new job: neither the used attempts nor the backoff
/// (an hour here) delay the rest.
#[tokio::test]
async fn a_run_that_made_progress_continues_in_a_new_job() {
    let t = db().await;
    // Fails through the whole first run (four calls), then works.
    let mock = spawn(failing_first(3, 4)).await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("x"), &[1, 2, 3, 4]).await.unwrap();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(patient_worker(&t, &mock).run(cancel.clone()));
    let mut done = false;
    for _ in 0..600 {
        if count(
            &t,
            "SELECT count(*) FROM kit_jobs.jobs WHERE status = 'done'",
        )
        .await
            == 2
        {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    cancel.cancel();
    handle.await.unwrap();
    assert!(done, "the follow-up job did not finish the broadcast");
    let s = b.status(id).await.unwrap().unwrap();
    assert_eq!((s.status.as_str(), s.sent, s.pending), ("done", 4, 0));
    assert_eq!(
        count(&t, "SELECT count(*) FROM kit_jobs.jobs WHERE attempts = 1").await,
        2
    );
    for chat in [1, 2, 4] {
        assert_eq!(calls_to(&mock, chat), 1);
    }
    t.cleanup().await;
}

#[tokio::test]
async fn the_job_that_takes_over_keeps_to_a_retry_after() {
    let t = db().await;
    let mock = spawn(|r| match chat_of(r) {
        1 => ok(message(1, 1)),
        _ => err(429, "Too Many Requests: retry after 300", Some(300)),
    })
    .await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("x"), &[1, 2]).await.unwrap();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(patient_worker(&t, &mock).run(cancel.clone()));
    while b.status(id).await.unwrap().unwrap().sent == 0 || calls_to(&mock, 2) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The answer of the second call has to reach the run.
    tokio::time::sleep(Duration::from_millis(300)).await;
    cancel.cancel();
    handle.await.unwrap();
    let waiting = "SELECT count(*) FROM kit_jobs.jobs
                    WHERE status = 'queued' AND attempts = 0 AND run_at > now() + interval '4 minutes'";
    assert_eq!(count(&t, waiting).await, 1);
    t.cleanup().await;
}

#[tokio::test]
async fn an_outage_stops_the_run_without_trying_every_recipient() {
    let t = db().await;
    let mock = spawn(|_| err(502, "Bad Gateway", None)).await;
    let b = Broadcasts::new(t.db().clone());
    let chats: Vec<i64> = (1..=40).collect();
    let id = b.create(&spec("x"), &chats).await.unwrap();
    let e = run(&t, &mock, id).await.unwrap_err();
    assert!(matches!(e, JobError::Retry(_)));
    let s = b.status(id).await.unwrap().unwrap();
    assert_eq!((s.pending, s.failed), (40, 0));
    // Only the senders that started, four calls each.
    assert!(mock.requests().len() <= broadcast::SEND_CONCURRENCY * 4);
    // Their claims are released, so a later run sends them.
    assert_eq!(
        count(
            &t,
            "SELECT count(*) FROM tg.broadcast_recipients WHERE attempted_at IS NOT NULL"
        )
        .await,
        0
    );
    t.cleanup().await;
}

struct Shut;

impl CallGate for Shut {
    fn admit(&self) -> Option<Box<dyn CallPass>> {
        None
    }
}

#[tokio::test]
async fn an_open_circuit_ends_the_run_at_once() {
    let t = db().await;
    let mock = spawn(|r| ok(message(chat_of(r), 1))).await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("x"), &[1, 2, 3]).await.unwrap();
    let e = broadcast::run_broadcast(
        t.db(),
        &mock.client().with_gate(Arc::new(Shut)),
        &RateLimiter::new(1000),
        id,
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    // The host gives the attempt back by this code.
    assert!(matches!(e, JobError::Retry(m) if m.ends_with("circuit_open")));
    assert!(mock.requests().is_empty());
    assert_eq!(b.status(id).await.unwrap().unwrap().pending, 3);
    t.cleanup().await;
}

#[tokio::test]
async fn shutdown_ends_a_pause_between_repeats_at_once() {
    let t = db().await;
    let mock = spawn(|_| err(502, "Bad Gateway", None)).await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("x"), &[1]).await.unwrap();
    let stop = CancellationToken::new();
    let cancel = stop.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        cancel.cancel();
    });
    let started = Instant::now();
    let e = broadcast::run_broadcast(t.db(), &mock.client(), &RateLimiter::new(1000), id, &stop)
        .await
        .unwrap_err();
    assert!(matches!(e, JobError::Retry(_)));
    // All the pauses together are three seconds.
    assert!(started.elapsed() < Duration::from_secs(2));
    t.cleanup().await;
}

#[tokio::test]
async fn sends_overlap_up_to_the_limit_and_nobody_gets_two() {
    let t = db().await;
    let mock = spawn_delayed(Duration::from_millis(200), |r| ok(message(chat_of(r), 1))).await;
    let b = Broadcasts::new(t.db().clone());
    let chats: Vec<i64> = (1..=40).collect();
    let id = b.create(&spec("x"), &chats).await.unwrap();
    run(&t, &mock, id).await.unwrap();
    assert!(mock.most_at_once() <= broadcast::SEND_CONCURRENCY);
    // Not measured by time: a loaded machine is slow without sending one at a time.
    assert!(mock.most_at_once() > 1);
    assert_eq!(mock.requests().len(), 40);
    assert_eq!(b.status(id).await.unwrap().unwrap().sent, 40);
    t.cleanup().await;
}

#[tokio::test]
async fn a_429_holds_every_sender() {
    let t = db().await;
    let calls: Arc<Mutex<Vec<Instant>>> = Arc::default();
    let seen = calls.clone();
    let mock = spawn(move |r| {
        let mut seen = seen.lock().unwrap();
        seen.push(Instant::now());
        if seen.len() == 1 {
            err(429, "Too Many Requests: retry after 1", Some(1))
        } else {
            ok(message(chat_of(r), 1))
        }
    })
    .await;
    let b = Broadcasts::new(t.db().clone());
    let chats: Vec<i64> = (1..=30).collect();
    let id = b.create(&spec("x"), &chats).await.unwrap();
    broadcast::run_broadcast(
        t.db(),
        &mock.client().with_max_retry_wait(Duration::ZERO),
        &RateLimiter::new(20),
        id,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(b.status(id).await.unwrap().unwrap().sent, 30);
    let calls = calls.lock().unwrap().clone();
    // At 20 a second, the rest would have filled that second. Calls that left before the 429
    // came back are allowed for.
    let early = calls[1..]
        .iter()
        .filter(|at| at.duration_since(calls[0]) < Duration::from_millis(900))
        .count();
    assert!(early <= 2, "{early} calls during the retry_after");
    t.cleanup().await;
}

/// A run that dies mid-send (here: dropped) leaves claims; those recipients are not sent again.
#[tokio::test]
async fn a_send_cut_off_by_a_dead_run_is_not_repeated() {
    let t = db().await;
    let mock = spawn_delayed(Duration::from_millis(500), |r| ok(message(chat_of(r), 1))).await;
    let b = Broadcasts::new(t.db().clone());
    let chats: Vec<i64> = (1..=20).collect();
    let id = b.create(&spec("x"), &chats).await.unwrap();
    tokio::select! {
        done = run(&t, &mock, id) => panic!("finished before it was dropped: {done:?}"),
        () = async {
            while mock.requests().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    // Calls already on the wire still arrive.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let cut = count(
        &t,
        "SELECT count(*) FROM tg.broadcast_recipients
          WHERE status = 'pending' AND attempted_at IS NOT NULL",
    )
    .await;
    let limit = i64::try_from(broadcast::SEND_CONCURRENCY).unwrap();
    assert!((1..=limit).contains(&cut), "{cut}");

    run(&t, &mock, id).await.unwrap();
    for chat in chats {
        assert!(calls_to(&mock, chat) <= 1, "chat {chat}");
    }
    let s = b.status(id).await.unwrap().unwrap();
    assert_eq!(
        (s.status.as_str(), s.sent, s.failed),
        ("done", 20 - cut, cut)
    );
    let interrupted = b
        .recipients(id)
        .await
        .unwrap()
        .iter()
        .filter(|r| r.error_code.as_deref() == Some("interrupted"))
        .count();
    assert_eq!(i64::try_from(interrupted).unwrap(), cut);
    t.cleanup().await;
}

// ------------------------------------------------------------------ stopping

async fn stop(t: &TestDb, id: Uuid) {
    let mut conn = t.db().pool().acquire().await.unwrap();
    Broadcasts::new(t.db().clone())
        .stop(&mut conn, id)
        .await
        .unwrap();
}

async fn until_calls(mock: &Mock, n: usize) {
    while mock.requests().len() < n {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_stop_ends_a_send_after_the_calls_on_the_way() {
    let t = db().await;
    let mock = spawn_delayed(Duration::from_millis(100), |r| ok(message(chat_of(r), 1))).await;
    let b = Broadcasts::new(t.db().clone());
    let chats: Vec<i64> = (1..=120).collect();
    let id = b.create(&spec("x"), &chats).await.unwrap();
    let (done, at_stop) = tokio::join!(run(&t, &mock, id), async {
        until_calls(&mock, 10).await;
        stop(&t, id).await;
        mock.requests().len()
    });
    done.unwrap();
    let calls = mock.requests().len();
    assert!(
        calls <= at_stop + broadcast::SEND_CONCURRENCY,
        "{calls} calls, {at_stop} at the stop"
    );

    // What was on the way is recorded; everyone else is still pending and unclaimed.
    let s = b.status(id).await.unwrap().unwrap();
    let sent = i64::try_from(calls).unwrap();
    assert_eq!(
        (s.status.as_str(), s.sent, s.pending, s.failed),
        ("stopped", sent, 120 - sent, 0)
    );
    assert!(s.finished_at.is_some());
    let claimed = "SELECT count(*) FROM tg.broadcast_recipients
                    WHERE status = 'pending' AND attempted_at IS NOT NULL";
    assert_eq!(count(&t, claimed).await, 0);

    // A retried job ends without a call, and a second stop changes nothing.
    stop(&t, id).await;
    run(&t, &mock, id).await.unwrap();
    assert_eq!(mock.requests().len(), calls);
    let again = b.status(id).await.unwrap().unwrap();
    assert_eq!(again, s);
    t.cleanup().await;
}

/// A sender waiting out a `retry_after` must leave at the stop, not repeat its call afterwards.
#[tokio::test]
async fn a_stop_ends_senders_that_are_waiting() {
    let t = db().await;
    let mock = spawn(|_| err(429, "Too Many Requests: retry after 10", Some(10))).await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("x"), &[1, 2, 3]).await.unwrap();
    let client = mock.client().with_max_retry_wait(Duration::ZERO);
    let (limiter, shutdown) = (RateLimiter::new(1000), CancellationToken::new());
    let (done, ()) = tokio::join!(
        broadcast::run_broadcast(t.db(), &client, &limiter, id, &shutdown),
        async {
            until_calls(&mock, 1).await;
            stop(&t, id).await;
        }
    );
    done.unwrap();
    for chat in [1, 2, 3] {
        assert!(calls_to(&mock, chat) <= 1, "chat {chat} was tried again");
    }
    let s = b.status(id).await.unwrap().unwrap();
    assert_eq!((s.status.as_str(), s.pending), ("stopped", 3));
    t.cleanup().await;
}

#[tokio::test]
async fn a_job_after_a_stop_sends_nothing_and_a_done_broadcast_stays_done() {
    let t = db().await;
    let mock = spawn(|r| ok(message(chat_of(r), 1))).await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.begin(&spec("x")).await.unwrap();
    b.add_recipients(id, &[1, 2]).await.unwrap();
    stop(&t, id).await;
    b.start(id).await.unwrap();
    run(&t, &mock, id).await.unwrap();
    assert!(mock.requests().is_empty());
    let s = b.status(id).await.unwrap().unwrap();
    assert_eq!((s.status.as_str(), s.pending), ("stopped", 2));

    let id = b.create(&spec("y"), &[3]).await.unwrap();
    run(&t, &mock, id).await.unwrap();
    let done = b.status(id).await.unwrap().unwrap();
    stop(&t, id).await;
    assert_eq!(b.status(id).await.unwrap().unwrap(), done);
    assert_eq!(done.status, "done");
    t.cleanup().await;
}

// ------------------------------------------------------------------ the client as hosts build it

/// The client waits a short `retry_after` out by itself in other calls; in a broadcast that would leave the
/// other senders going, and send after a stop.
#[tokio::test]
async fn a_short_429_does_not_outlast_a_stop() {
    let t = db().await;
    let mock = spawn(|_| err(429, "Too Many Requests: retry after 1", Some(1))).await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("x"), &[1, 2, 3]).await.unwrap();
    let (done, ()) = tokio::join!(run(&t, &mock, id), async {
        until_calls(&mock, 1).await;
        stop(&t, id).await;
    });
    done.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    for chat in [1, 2, 3] {
        assert!(calls_to(&mock, chat) <= 1, "chat {chat} was tried again");
    }
    t.cleanup().await;
}

#[tokio::test]
async fn a_message_that_cannot_be_read_back_is_sent() {
    let t = db().await;
    let mock = spawn(|_| ok(serde_json::json!({"message_id": 5, "chat": "changed"}))).await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("x"), &[1, 2]).await.unwrap();
    run(&t, &mock, id).await.unwrap();
    assert_eq!(b.recipients(id).await.unwrap()[0].message_id, Some(5));
    assert_eq!(mock.requests().len(), 2);
    t.cleanup().await;
}

/// It may have arrived, so nobody gets it again; the others wait for an answer that can be read.
#[tokio::test]
async fn an_unreadable_yes_is_not_repeated_and_stops_the_run() {
    let t = db().await;
    let mock = spawn(|_| (200, b"<html>".to_vec())).await;
    let b = Broadcasts::new(t.db().clone());
    let chats: Vec<i64> = (1..=40).collect();
    let id = b.create(&spec("x"), &chats).await.unwrap();
    for _ in 0..2 {
        assert!(matches!(run(&t, &mock, id).await, Err(JobError::Retry(_))));
    }
    for chat in chats {
        assert!(calls_to(&mock, chat) <= 1, "chat {chat}");
    }
    let s = b.status(id).await.unwrap().unwrap();
    let most = i64::try_from(broadcast::SEND_CONCURRENCY * 2).unwrap();
    assert!((2..=most).contains(&s.failed), "{}", s.failed);
    assert_eq!((s.status.as_str(), s.pending), ("running", 40 - s.failed));
    t.cleanup().await;
}

/// Otherwise a new job would follow at once, and a few more people miss the message with each.
#[tokio::test]
async fn an_unreadable_yes_does_not_count_as_getting_somewhere() {
    let t = db().await;
    let mock = spawn(|_| (200, b"<html>".to_vec())).await;
    let b = Broadcasts::new(t.db().clone());
    b.create(&spec("x"), &(1..=40).collect::<Vec<_>>())
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(patient_worker(&t, &mock).run(cancel.clone()));
    let ended = "SELECT count(*) FROM kit_jobs.jobs WHERE status <> 'running' AND attempts > 0";
    while count(&t, ended).await == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    cancel.cancel();
    handle.await.unwrap();
    let repeated = "SELECT count(*) FROM kit_jobs.jobs WHERE status = 'failed' AND attempts = 1";
    assert_eq!(count(&t, repeated).await, 1);
    assert_eq!(count(&t, "SELECT count(*) FROM kit_jobs.jobs").await, 1);
    t.cleanup().await;
}

#[tokio::test]
async fn starting_again_revives_a_job_that_gave_up() {
    let t = db().await;
    let b = Broadcasts::new(t.db().clone());
    let id = b.create(&spec("x"), &[1]).await.unwrap();
    sqlx::query("UPDATE kit_jobs.jobs SET status = 'dead', attempts = 1")
        .execute(t.db().pool())
        .await
        .unwrap();
    b.start(id).await.unwrap();
    let waiting = "SELECT count(*) FROM kit_jobs.jobs WHERE status = 'queued' AND max_attempts > 1";
    assert_eq!(count(&t, waiting).await, 1);
    assert_eq!(count(&t, "SELECT count(*) FROM kit_jobs.jobs").await, 1);
    t.cleanup().await;
}
