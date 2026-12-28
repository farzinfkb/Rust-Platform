//! From an event to the receiver, and what happens when that one does not answer.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use common::{FLAGGED, LONG, PAID, SENT, World, refusal};
use kit_db::{new_id, sqlx};
use kit_jobs::Worker;
use mod_webhooks_out::core::{MAX_ATTEMPTS, RETRIES, Scheme};
use mod_webhooks_out::{
    DELIVER_JOB, Delivery, DeliveryStatus, EndpointPatch, OffReason, QUEUE, TEST_KIND,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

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
    // A pause for the endpoint: neither what is due nor what happens now is sent.
    assert!(w.endpoint(endpoint).await.paused_until.is_some());
    w.paid().await;
    w.work().await;
    assert_eq!(w.app.sweep_due(w.pool()).await.unwrap(), 0);
    assert_eq!(w.sent().len(), 0);

    // Then one request, and the next pause.
    let over = "UPDATE webhooks_out.endpoints SET paused_until = now()";
    w.answer(500, 1);
    w.exec(over).await;
    assert_eq!(w.app.sweep_due(w.pool()).await.unwrap(), 1);
    w.work().await;
    assert_eq!(w.sent().len(), 1);
    let pause: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM paused_until - now())::float8 FROM webhooks_out.endpoints",
    )
    .fetch_one(w.pool())
    .await
    .unwrap();
    assert!(pause > 40.0 && pause <= 60.0, "{pause}");

    // Somebody who asks for one again does not wait for the end of the pause.
    let failed = w.log(endpoint).await;
    let failed = failed.iter().find(|one| one.error.is_some()).unwrap();
    w.retry(failed.id).await.unwrap();
    w.work().await;
    assert!(w.endpoint(endpoint).await.paused_until.is_none());
    w.later().await;
    let log = w.log(endpoint).await;
    assert!(
        log.iter()
            .all(|one| one.status == DeliveryStatus::Delivered)
    );
}

/// A receiver that works but does not want some of the messages gets the others at once.
#[tokio::test]
async fn one_that_is_turned_down_holds_up_no_other() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.answer(422, 4);
    for _ in 0..6 {
        w.paid().await;
    }
    w.work().await;
    assert_eq!(w.sent().len(), 6);
    assert!(w.endpoint(endpoint).await.paused_until.is_none());
    let log = w.log(endpoint).await;
    let arrived = |one: &&Delivery| one.status == DeliveryStatus::Delivered;
    assert_eq!(log.iter().filter(arrived).count(), 2);
    // Nothing else arrives for days: then it is no longer about the message.
    w.exec(
        "UPDATE webhooks_out.endpoints SET failing_since = now() - interval '3 days';
         UPDATE webhooks_out.deliveries SET attempts = 8 WHERE status = 'pending'",
    )
    .await;
    w.answer(422, 1);
    w.later().await;
    let off = w.endpoint(endpoint).await.off_reason;
    assert_eq!(off, Some(OffReason::Failing));
}

/// One that takes long to answer waits behind others until it is quick again.
#[tokio::test]
async fn a_slow_one_goes_behind() {
    let w = World::new().await;
    w.make(URL).await;
    w.exec("UPDATE webhooks_out.endpoints SET slow = true")
        .await;
    w.answer(500, 1);
    w.paid().await;
    w.work().await;
    let due = "UPDATE webhooks_out.deliveries SET next_at = now()";
    w.exec(due).await;
    w.exec("UPDATE webhooks_out.endpoints SET failures = 0")
        .await;
    assert_eq!(w.app.sweep_due(w.pool()).await.unwrap(), 1);
    let behind = "kit_jobs.jobs WHERE status = 'queued' AND priority = 200";
    assert_eq!(w.count(behind).await, 1);
    w.work().await;
    assert_eq!(w.count("webhooks_out.endpoints WHERE slow").await, 0);
}

/// The process ends in the middle: another one goes on with what waits.
#[tokio::test]
async fn a_run_that_is_stopped_goes_on() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    for _ in 0..3 {
        w.paid().await;
    }
    let held = w.net.gate.lock().await;
    let stop = CancellationToken::new();
    let worker = Worker::new(w.pool().clone())
        .queues([QUEUE])
        .poll_interval(Duration::from_millis(5));
    let running = tokio::spawn(w.app.register(worker).run(stop.clone()));
    let fanned_out = "webhooks_out.messages WHERE fanned_out_at IS NOT NULL";
    tokio::time::timeout(LONG, async {
        while w.count(fanned_out).await < 3 || w.net.sent.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    drop(held);
    running.await.unwrap();
    assert_eq!(w.sent().len(), 1);
    w.work().await;
    assert_eq!(w.sent().len(), 2);
    let log = w.log(endpoint).await;
    assert!(
        log.iter()
            .all(|one| one.status == DeliveryStatus::Delivered)
    );
}

/// So much waits that no delivery comes to its last attempt: the failures alone say enough.
#[tokio::test]
async fn a_busy_one_that_fails_is_switched_off() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.answer(500, 1);
    w.paid().await;
    w.work().await;
    let fails = async |days: u32, failures: u32| {
        w.exec(&format!(
            "UPDATE webhooks_out.endpoints
                SET failures = {failures}, failing_since = now() - interval '{days} days'"
        ))
        .await;
        w.answer(500, 1);
        w.later().await;
        w.endpoint(endpoint).await.off_reason
    };
    assert_eq!(fails(3, 98).await, None);
    assert_eq!(fails(2, 99).await, None);
    assert_eq!(fails(3, 99).await, Some(OffReason::Failing));
    assert_eq!(w.log(endpoint).await[0].status, DeliveryStatus::Dead);
    // It starts anew when somebody switches it on.
    let on = w.switch(endpoint, true).await;
    assert_eq!((on.failing_since, on.paused_until), (None, None));
    w.answer(500, 1);
    w.paid().await;
    w.work().await;
    assert_eq!(w.endpoint(endpoint).await.off_reason, None);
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

/// Off and on again before any job ran: what waited is given up all the same.
#[tokio::test]
async fn a_quick_switch_gives_up_too() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.answer(500, 1);
    w.paid().await;
    w.work().await;
    w.sent();
    w.switch(endpoint, false).await;
    w.switch(endpoint, true).await;
    let new = w.paid().await;
    w.later().await;
    let sent = w.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].header("webhook-id"), Some(&*new.to_string()));
    let log = w.log(endpoint).await;
    assert_eq!(log[1].error.as_deref(), Some("endpoint_off"));
    // Somebody can still ask for it.
    w.retry(log[1].id).await.unwrap();
    w.work().await;
    assert_eq!(w.sent().len(), 1);
}

/// Switched off and on before the job of an event looked for its endpoints: it is from before, too.
#[tokio::test]
async fn an_event_from_before_is_not_told() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.paid().await;
    w.switch(endpoint, false).await;
    w.switch(endpoint, true).await;
    w.make("https://two.example").await;
    w.work().await;
    assert_eq!(w.sent().len(), 0);
    w.paid().await;
    w.work().await;
    assert_eq!(w.sent().len(), 2);
}

/// Somebody deletes events while the endpoint gives up what waits: neither waits for the other.
#[tokio::test]
async fn a_deletion_meets_a_switch() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    let subject = new_id();
    w.answer(422, 2);
    w.happens(PAID, Some(subject)).await;
    w.paid().await;
    w.work().await;
    let mut deletion = w.pool().begin().await.unwrap();
    let gone = w.app.forget(&mut deletion, w.scope, subject).await;
    assert_eq!(gone.unwrap(), 1);
    w.switch(endpoint, false).await;
    w.work().await;
    let waiting = "webhooks_out.deliveries WHERE status = 'pending'";
    assert_eq!(w.count(waiting).await, 1);
    // It fails after all, and the next sweep finds what was left.
    deletion.rollback().await.unwrap();
    w.later().await;
    assert_eq!(w.count(waiting).await, 0);
    assert_eq!(w.sent().len(), 2);
}

/// More than one statement takes.
#[tokio::test]
async fn much_is_given_up_and_deleted() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.exec(&format!(
        "INSERT INTO webhooks_out.messages (id, scope_id, kind, body, fanned_out_at)
         SELECT gen_random_uuid(), '{scope}', 'order.paid', '{{}}', now() FROM generate_series(1, 2500);
         INSERT INTO webhooks_out.deliveries (id, endpoint_id, message_id)
         SELECT gen_random_uuid(), '{endpoint}', id FROM webhooks_out.messages",
        scope = w.scope.as_uuid()
    ))
    .await;
    w.switch(endpoint, false).await;
    w.work().await;
    let given_up = "webhooks_out.deliveries WHERE error = 'endpoint_off'";
    assert_eq!(w.count(given_up).await, 2500);
    let mut conn = w.conn().await;
    w.app.delete(&mut conn, w.scope, endpoint).await.unwrap();
    w.work().await;
    assert_eq!(w.count("webhooks_out.deliveries").await, 0);
    assert_eq!(w.sent().len(), 0);
}

/// What the old address answers says nothing about the new one.
#[tokio::test]
async fn an_answer_counts_for_its_address() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.answer(410, 1);
    let url = w.app.check_url("https://new.example").await.unwrap();
    let patch = EndpointPatch {
        url: Some(url),
        ..EndpointPatch::default()
    };
    three_with_one_on_its_way(&w, async || {
        let mut conn = w.conn().await;
        let changed = w.app.update(&mut conn, w.scope, endpoint, &patch).await;
        changed.unwrap();
    })
    .await;
    let now = w.endpoint(endpoint).await;
    assert_eq!((now.off_reason, now.failing_since), (None, None));
    w.later().await;
    let sent = w.sent();
    let new = sent.iter().filter(|one| one.url == "https://new.example");
    assert_eq!((sent.len(), new.count()), (4, 3));

    // Failures of the old one are forgotten.
    w.exec("UPDATE webhooks_out.endpoints SET failing_since = now(), failures = 7, paused_until = now() + interval '1 h'")
        .await;
    let mut conn = w.conn().await;
    let same = w.app.update(&mut conn, w.scope, endpoint, &patch).await;
    assert!(same.unwrap().failing_since.is_some(), "the same address");
    let url = w.app.check_url(URL).await.unwrap();
    let patch = EndpointPatch {
        url: Some(url),
        ..EndpointPatch::default()
    };
    let other = w.app.update(&mut conn, w.scope, endpoint, &patch).await;
    let other = other.unwrap();
    assert_eq!((other.failing_since, other.paused_until), (None, None));
}

/// The job of an event came to nothing.
#[tokio::test]
async fn an_event_without_its_job_is_found() {
    let w = World::new().await;
    w.make(URL).await;
    w.paid().await;
    w.exec("DELETE FROM kit_jobs.jobs").await;
    assert_eq!(w.app.sweep_due(w.pool()).await.unwrap(), 0, "it may come");
    w.exec(
        "UPDATE webhooks_out.messages SET created_at = now() - interval '5 minutes';
         UPDATE webhooks_out.endpoints SET on_since = now() - interval '1 hour'",
    )
    .await;
    assert_eq!(w.app.sweep_due(w.pool()).await.unwrap(), 1);
    w.work().await;
    assert_eq!(w.sent().len(), 1);
    assert_eq!(w.app.sweep_due(w.pool()).await.unwrap(), 0);
}

/// Somebody asks for it while the request is on its way, and while the last one is.
#[tokio::test]
async fn a_repeat_meets_an_attempt() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.answer(500, 1);
    w.paid().await;
    w.work().await;
    let id = w.log(endpoint).await[0].id;
    w.exec("UPDATE webhooks_out.deliveries SET attempts = 8")
        .await;
    w.sent();
    w.answer(500, 1);
    let held = w.net.gate.lock().await;
    let meanwhile = async {
        while w.net.sent.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        w.retry(id).await.unwrap();
        drop(held);
    };
    tokio::join!(w.later(), meanwhile);
    let log = w.log(endpoint).await;
    assert_eq!(
        (log[0].status, log[0].attempts),
        (DeliveryStatus::Delivered, 1)
    );
    assert_eq!(w.sent().len(), 2);
}

/// Deleted at once for people, and by a job for the rest.
#[tokio::test]
async fn the_log_goes_after_its_endpoint() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    let stays = w.make("https://two.example").await;
    w.answer(500, 1);
    w.paid().await;
    w.work().await;
    let mut conn = w.conn().await;
    w.app.delete(&mut conn, w.scope, endpoint).await.unwrap();
    assert_eq!(w.count("webhooks_out.deliveries").await, 2);
    w.work().await;
    assert_eq!(w.count("webhooks_out.deliveries").await, 1);
    assert_eq!(w.log(stays).await.len(), 1);
    // Also where the job was lost.
    w.answer(500, 1);
    w.paid().await;
    w.work().await;
    w.app.delete(&mut conn, w.scope, stays).await.unwrap();
    w.exec("DELETE FROM kit_jobs.jobs").await;
    w.later().await;
    assert_eq!(w.count("webhooks_out.deliveries").await, 0);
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
    w.exec(
        "UPDATE webhooks_out.deliveries SET status = 'pending', attempts = 0;
         UPDATE webhooks_out.endpoints SET paused_until = now() + interval '1 minute'",
    )
    .await;
    let mut conn = w.conn().await;
    let refused = w.app.retry(&mut conn, w.scope, failed).await;
    assert_eq!(refusal(refused), "webhook_delivery_not_retryable");
    let paused = w.endpoint(endpoint).await.paused_until;
    assert!(paused.is_some(), "a refusal changes nothing");
    w.exec(
        "UPDATE webhooks_out.deliveries SET status = 'dead';
         UPDATE webhooks_out.rate_limits SET count = 60",
    )
    .await;
    assert_eq!(refusal(w.retry(failed).await), "webhook_requests_limit");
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
    let shown = format!("{answer:?}");
    assert!(shown.contains("404") && !shown.contains("no\""), "{shown}");
    for _ in 1..10 {
        assert!(test().await.unwrap().arrived());
    }
    assert_eq!(refusal(test().await), "webhook_requests_limit");
    // One that is made anew has no new count.
    let other = w.make(URL).await;
    let again = w.app.test(w.pool(), w.scope, other).await;
    assert_eq!(refusal(again), "webhook_requests_limit");

    w.exec(
        "UPDATE webhooks_out.endpoints SET secret = '\\x00'; DELETE FROM webhooks_out.rate_limits",
    )
    .await;
    assert_eq!(test().await.unwrap().error, Some("secret_unreadable"));
    assert_eq!(w.sent().len(), 9, "nothing without a signature");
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
    assert_eq!(w.app.prune(w.pool(), 1).await.unwrap(), 1);
    assert_eq!(w.app.prune(w.pool(), 10).await.unwrap(), 1);
    assert!(w.log(endpoint).await.is_empty());
    // One of them still waited.
    w.sent();
    w.later().await;
    assert_eq!(w.sent().len(), 0);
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
        "INSERT INTO webhooks_out.messages (id, scope_id, kind, subject_id, body, created_at, fanned_out_at)
         SELECT gen_random_uuid(), '{scope}', 'order.paid', gen_random_uuid(), '{{}}', now() - i * interval '1 second', now()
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
          WHERE endpoint_id = '00000000-0000-0000-0000-000000000000' AND generation = 0 AND status = 'pending'
            AND next_at <= now()
          ORDER BY next_at, id LIMIT 1",
    )
    .fetch_all(w.pool())
    .await
    .unwrap();
    assert!(plan.join("\n").contains("deliveries_due"), "{plan:?}");
    assert_eq!(w.app.sweep_due(w.pool()).await.unwrap(), 0);
    assert_eq!(DELIVER_JOB, "webhooks_out.deliver");
}
