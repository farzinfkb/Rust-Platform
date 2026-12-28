//! From an event to the receiver, and what happens when that one does not answer.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use common::{FLAGGED, LONG, PAID, SENT, World, refusal};
use kit_db::{new_id, sqlx};
use mod_webhooks_out::core::{MAX_ATTEMPTS, RETRIES, Scheme};
use mod_webhooks_out::{DELIVER_JOB, DeliveryStatus, OffReason, TEST_KIND};
use serde_json::{Value, json};

const URL: &str = "https://shop.example/hook";

/// Three deliveries wait while the first request is on its way. Then something happens, and the answer comes.
async fn three_with_one_on_its_way(w: &World, then: impl AsyncFnOnce()) {
    for _ in 0..3 {
        w.paid().await;
    }
    let held = w.net.gate.lock().await;
    let answer = async {
        while w.count("webhooks_out.deliveries").await < 3 || w.net.sent.lock().unwrap().is_empty()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        then().await;
        drop(held);
    };
    tokio::join!(w.work(), answer);
}

#[tokio::test]
async fn an_event_arrives() {
    let w = World::new().await;
    assert_eq!(w.happens(PAID, None).await, None, "nobody wants it");
    let made = w.try_make("https://one.example", &[PAID, SENT], Scheme::Standard);
    let one = made.await.unwrap().0.id;
    let two = w.make("https://two.example").await;
    let off = w.make("https://off.example").await;
    w.switch(off, false).await;
    assert_eq!(w.happens(FLAGGED, None).await, None, "not for receivers");

    let paid = w.paid().await;
    w.happens(SENT, None).await.unwrap();
    w.work().await;
    let sent = w.sent();
    let urls: Vec<_> = sent.iter().map(|request| &*request.url).collect();
    let count = |url| urls.iter().filter(|one| **one == url).count();
    assert_eq!(
        (count("https://one.example"), count("https://two.example")),
        (2, 1)
    );
    assert_eq!(sent.len(), 3);
    let first = sent
        .iter()
        .find(|r| r.url == "https://two.example")
        .unwrap();
    let mut body: Value = serde_json::from_str(&first.body).unwrap();
    assert!(body["timestamp"].take().as_str().unwrap().ends_with('Z'));
    let expected = json!({"id": paid, "type": PAID, "timestamp": null, "data": {"number": 17}});
    assert_eq!(body, expected);

    let log = w.log(two).await;
    assert_eq!(log.len(), 1);
    assert_eq!((log[0].event_id, &*log[0].kind), (paid, PAID));
    assert_eq!(log[0].status, DeliveryStatus::Delivered);
    assert_eq!((log[0].attempts, log[0].http_status), (1, Some(200)));
    assert_eq!(log[0].response.as_deref(), Some("ok"));
    assert!(log[0].finished_at.is_some() && log[0].next_at.is_none());
    assert_eq!(w.log(one).await.len(), 2);
    assert_eq!(w.log(off).await.len(), 0);

    // Pages, and one status.
    let mut conn = w.conn().await;
    let app = &w.app;
    let page = app.deliveries(&mut conn, w.scope, one, None, None, 1).await;
    let newest = page.unwrap().remove(0);
    let rest = app.deliveries(&mut conn, w.scope, one, None, Some(newest.id), 10);
    assert_eq!(rest.await.unwrap().len(), 1);
    for (status, count) in [(DeliveryStatus::Delivered, 2), (DeliveryStatus::Dead, 0)] {
        let page = app.deliveries(&mut conn, w.scope, one, Some(status), None, 10);
        assert_eq!(page.await.unwrap().len(), count);
    }
}

/// A job that runs twice, after a crash, makes one delivery.
#[tokio::test]
async fn an_event_is_sent_once() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.paid().await;
    w.work().await;
    w.exec("UPDATE kit_jobs.jobs SET status = 'queued', run_at = now()")
        .await;
    w.work().await;
    assert_eq!(w.log(endpoint).await.len(), 1);
    assert_eq!(w.sent().len(), 1);
}

#[tokio::test]
async fn a_failure_is_tried_again() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.answer(500, 1);
    let event = w.paid().await;
    w.work().await;
    let log = w.log(endpoint).await;
    assert_eq!(
        (log[0].status, log[0].attempts),
        (DeliveryStatus::Pending, 1)
    );
    assert_eq!(
        (log[0].http_status, log[0].error.as_deref()),
        (Some(500), Some("http_status"))
    );
    assert_eq!(log[0].response.as_deref(), Some("no"));
    assert!(w.endpoint(endpoint).await.failing_since.is_some());
    assert_eq!(w.app.sweep_due(w.pool()).await.unwrap(), 0, "not yet");

    w.net.answers.lock().unwrap().push_back(Err("timeout"));
    w.later().await;
    let log = w.log(endpoint).await;
    assert_eq!(
        (log[0].http_status, log[0].error.as_deref()),
        (None, Some("timeout"))
    );
    assert_eq!(log[0].response, None);
    w.later().await;
    let log = w.log(endpoint).await;
    assert_eq!(
        (log[0].status, log[0].attempts),
        (DeliveryStatus::Delivered, 3)
    );
    assert_eq!(log[0].error, None);
    assert_eq!(w.endpoint(endpoint).await.failing_since, None);
    let sent = w.sent();
    assert_eq!(sent.len(), 3);
    for request in &sent {
        assert_eq!(request.header("webhook-id"), Some(&*event.to_string()));
        assert_eq!(request.body, sent[0].body, "the same bytes");
    }
}

#[tokio::test]
async fn the_attempts_end() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.answer(503, 2 * MAX_ATTEMPTS + 1);
    w.paid().await;
    w.work().await;
    for wait in RETRIES {
        let waits: f64 = sqlx::query_scalar(
            "SELECT extract(epoch FROM next_at - now())::float8 FROM webhooks_out.deliveries",
        )
        .fetch_one(w.pool())
        .await
        .unwrap();
        let wait = wait.as_secs_f64();
        assert!(waits <= wait && waits > wait - 20.0, "{waits} of {wait}");
        w.later().await;
    }
    let log = w.log(endpoint).await;
    assert_eq!((log[0].status, log[0].attempts), (DeliveryStatus::Dead, 9));
    assert_eq!(
        w.endpoint(endpoint).await.off_reason,
        None,
        "not for days yet"
    );
    assert_eq!(w.sent().len(), MAX_ATTEMPTS);

    // Somebody asks for all of them again. By the end nothing has worked for days.
    w.retry(log[0].id).await.unwrap();
    w.work().await;
    for _ in 2..MAX_ATTEMPTS {
        w.later().await;
    }
    w.exec("UPDATE webhooks_out.endpoints SET failing_since = now() - interval '3 days'")
        .await;
    w.answer(503, 1);
    w.paid().await;
    w.later().await;
    let now = w.endpoint(endpoint).await;
    assert_eq!(now.off_reason, Some(OffReason::Failing));
    let log = w.log(endpoint).await;
    assert!(log.iter().all(|one| one.status == DeliveryStatus::Dead));
    assert_eq!(refusal(w.retry(log[0].id).await), "webhook_endpoint_off");
    let on = w.switch(endpoint, true).await;
    assert_eq!((on.off_reason, on.failing_since), (None, None));
}

#[tokio::test]
async fn one_that_is_gone_is_left_alone() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.answer(410, 1);
    three_with_one_on_its_way(&w, async || ()).await;
    assert_eq!(w.sent().len(), 1);
    let now = w.endpoint(endpoint).await;
    assert_eq!(now.off_reason, Some(OffReason::Gone));
    let log = w.log(endpoint).await;
    assert!(log.iter().all(|one| one.status == DeliveryStatus::Dead));
    let errors = log
        .iter()
        .filter(|one| one.error.as_deref() == Some("endpoint_off"));
    assert_eq!(errors.count(), 2);
    assert_eq!(w.happens(PAID, None).await, None);
}

/// Somebody who does not answer is asked three times, not for everything that waits.
#[tokio::test]
async fn patience_ends() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.answer(500, 3);
    for _ in 0..5 {
        w.paid().await;
    }
    w.exec(
        "INSERT INTO webhooks_out.deliveries (id, endpoint_id, message_id)
         SELECT gen_random_uuid(), e.id, m.id FROM webhooks_out.endpoints e, webhooks_out.messages m;
         DELETE FROM kit_jobs.jobs",
    )
    .await;
    assert_eq!(w.app.sweep_due(w.pool()).await.unwrap(), 1);
    assert_eq!(
        w.app.sweep_due(w.pool()).await.unwrap(),
        0,
        "one job is enough"
    );
    w.work().await;
    assert_eq!(w.sent().len(), 3);
    w.later().await;
    let log = w.log(endpoint).await;
    assert!(
        log.iter()
            .all(|one| one.status == DeliveryStatus::Delivered)
    );
}

/// The process died during the last attempt.
#[tokio::test]
async fn a_lost_attempt_ends() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.answer(500, 1);
    w.paid().await;
    w.work().await;
    w.exec("UPDATE webhooks_out.deliveries SET attempts = 9")
        .await;
    w.later().await;
    let log = w.log(endpoint).await;
    assert_eq!(log[0].status, DeliveryStatus::Dead);
    assert_eq!(log[0].error.as_deref(), Some("interrupted"));
    assert_eq!(w.sent().len(), 1);
}

/// Somebody switches the endpoint off while a request is on its way.
#[tokio::test]
async fn what_waits_for_one_that_is_off_is_given_up() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    three_with_one_on_its_way(&w, async || {
        w.switch(endpoint, false).await;
    })
    .await;
    let log = w.log(endpoint).await;
    let count = |status| log.iter().filter(|one| one.status == status).count();
    assert_eq!(count(DeliveryStatus::Delivered), 1);
    assert_eq!(count(DeliveryStatus::Dead), 2);
    w.switch(endpoint, true).await;
    w.later().await;
    assert_eq!(w.sent().len(), 1, "not later either");
}

#[tokio::test]
async fn a_delivery_is_made_again() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.answer(500, 1);
    w.paid().await;
    w.work().await;
    let failed = w.log(endpoint).await[0].id;
    w.retry(failed).await.unwrap();
    w.work().await;
    let log = w.log(endpoint).await;
    assert_eq!(
        (log[0].status, log[0].attempts),
        (DeliveryStatus::Delivered, 2)
    );
    assert_eq!(
        refusal(w.retry(failed).await),
        "webhook_delivery_not_retryable"
    );
    assert_eq!(
        refusal(w.retry(new_id()).await),
        "webhook_delivery_not_found"
    );
    w.exec("UPDATE webhooks_out.deliveries SET status = 'pending', attempts = 0")
        .await;
    assert_eq!(
        refusal(w.retry(failed).await),
        "webhook_delivery_not_retryable"
    );
}

#[tokio::test]
async fn a_test_tells_what_the_receiver_says() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.switch(endpoint, false).await;
    w.answer(404, 1);
    let test = async || w.app.test(w.pool(), w.scope, endpoint).await;
    let answer = test().await.unwrap();
    assert_eq!((answer.http_status, answer.arrived()), (Some(404), false));
    let sent = w.sent().remove(0);
    let body: Value = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(body["type"], TEST_KIND);
    assert_eq!(w.count("webhooks_out.messages").await, 0);
    for _ in 1..5 {
        assert!(test().await.unwrap().arrived());
    }
    assert_eq!(refusal(test().await), "webhook_tests_limit");

    w.exec(
        "UPDATE webhooks_out.endpoints SET secret = '\\x00'; DELETE FROM webhooks_out.rate_limits",
    )
    .await;
    assert_eq!(test().await.unwrap().error, Some("secret_unreadable"));
    assert_eq!(w.sent().len(), 4, "nothing without a signature");
}

#[tokio::test]
async fn old_ones_and_those_of_a_person_go() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    let subject = new_id();
    w.happens(PAID, Some(subject)).await;
    w.paid().await;
    w.work().await;
    w.answer(500, 1);
    w.paid().await;
    w.work().await;
    let mut conn = w.conn().await;
    assert_eq!(w.app.forget(&mut conn, w.scope, subject).await.unwrap(), 1);
    assert_eq!(w.app.forget(&mut conn, w.scope, subject).await.unwrap(), 0);
    assert_eq!(w.app.prune(w.pool(), 10).await.unwrap(), 0);
    w.exec("UPDATE webhooks_out.messages SET created_at = now() - interval '30 days'")
        .await;
    assert_eq!(w.app.prune(w.pool(), 10).await.unwrap(), 1);
    let log = w.log(endpoint).await;
    assert_eq!(log.len(), 1, "one still waits");
    assert_eq!(log[0].status, DeliveryStatus::Pending);
}

/// Events of one workspace at the same time do not wait for each other.
#[tokio::test]
async fn events_do_not_wait() {
    let w = World::new().await;
    w.make(URL).await;
    let mut first = w.pool().begin().await.unwrap();
    let held = w.events.record(&mut first, w.scope, PAID, None, json!({}));
    held.await.unwrap();
    tokio::time::timeout(LONG, w.paid()).await.unwrap();
    first.commit().await.unwrap();
    w.work().await;
    assert_eq!(w.sent().len(), 2);
}

/// What the sweep and the pages read does not grow with what is there.
#[tokio::test]
async fn the_queries_have_their_indexes() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.exec(&format!(
        "INSERT INTO webhooks_out.messages (id, scope_id, kind, subject_id, body, created_at)
         SELECT gen_random_uuid(), '{scope}', 'order.paid', gen_random_uuid(), '{{}}', now() - i * interval '1 second'
           FROM generate_series(1, 6000) i;
         INSERT INTO webhooks_out.deliveries (id, endpoint_id, message_id, status, next_at)
         SELECT gen_random_uuid(), '{endpoint}', id, CASE WHEN random() < 0.5 THEN 'pending' ELSE 'delivered' END,
                now() + interval '1 hour' FROM webhooks_out.messages;
         ANALYZE webhooks_out.messages, webhooks_out.deliveries",
        scope = w.scope.as_uuid()
    ))
    .await;
    let mut tx = w.pool().begin().await.unwrap();
    let before = AtomicUsize::new(0);
    macro_rules! most {
        ($what:literal, $most:literal) => {
            let now: i64 = sqlx::query_scalar(
                "SELECT sum(seq_tup_read + COALESCE(idx_tup_fetch, 0))::bigint FROM pg_stat_xact_user_tables
                  WHERE schemaname = 'webhooks_out'",
            )
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            let now = usize::try_from(now).unwrap();
            let rows = now - before.swap(now, SeqCst);
            assert!(rows <= $most, "{}: {rows} rows", $what);
        };
    }
    for status in [None, Some(DeliveryStatus::Pending)] {
        let page = w
            .app
            .deliveries(&mut tx, w.scope, endpoint, status, None, 10);
        assert_eq!(page.await.unwrap().len(), 10);
        most!("a page", 30);
    }
    let gone = w.app.forget(&mut tx, w.scope, new_id());
    assert_eq!(gone.await.unwrap(), 0);
    most!("a subject", 5);
    tx.rollback().await.unwrap();

    let plan: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT id FROM webhooks_out.deliveries
          WHERE endpoint_id = gen_random_uuid() AND status = 'pending' AND next_at <= now()
          ORDER BY next_at, id LIMIT 1",
    )
    .fetch_all(w.pool())
    .await
    .unwrap();
    assert!(plan.join("\n").contains("deliveries_due"), "{plan:?}");
    assert_eq!(w.app.sweep_due(w.pool()).await.unwrap(), 0);
    assert_eq!(DELIVER_JOB, "webhooks_out.deliver");
}
