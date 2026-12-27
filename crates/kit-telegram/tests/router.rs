//! Webhook intake, stored flows and the router against a real database.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use kit_db::testing::TestDb;
use kit_egress::Secret;
use kit_telegram::{
    Dispatched, Event, FlowStore, Intake, Router, SendMessage, Unhandled, Update, Webhook,
    WebhookError, handler,
};
use serde_json::{Value, json};

async fn db() -> TestDb {
    let t = TestDb::new(&[&kit_telegram::MIGRATIONS]).await;
    kit_jobs::migrate(t.db().pool()).await.unwrap();
    t
}

async fn count(t: &TestDb, sql: &'static str) -> i64 {
    kit_db::sqlx::query_scalar(sql)
        .fetch_one(t.db().pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn webhook_checks_secret_parses_and_dedupes() {
    let t = db().await;
    let wh = Webhook::new(t.db().clone(), Secret::new("hook-secret"));
    let body = json!({"update_id": 10, "message": {"message_id": 1, "chat": {"id": 5, "type": "private"}, "text": "hi"}})
        .to_string();

    assert!(matches!(
        wh.intake(None, body.as_bytes()).await,
        Err(WebhookError::BadSecret)
    ));
    assert!(matches!(
        wh.intake(Some("wrong"), body.as_bytes()).await,
        Err(WebhookError::BadSecret)
    ));
    assert!(matches!(
        wh.intake(Some("hook-secret"), b"not json").await,
        Err(WebhookError::BadBody)
    ));
    assert_eq!(count(&t, "SELECT count(*) FROM tg.updates_seen").await, 0);

    let first = wh
        .intake(Some("hook-secret"), body.as_bytes())
        .await
        .unwrap();
    assert!(matches!(first, Intake::New(u) if u.update_id == 10));
    let again = wh
        .intake(Some("hook-secret"), body.as_bytes())
        .await
        .unwrap();
    assert!(matches!(again, Intake::Duplicate(10)));
    let other = json!({"update_id": 11}).to_string();
    assert!(matches!(
        wh.intake(Some("hook-secret"), other.as_bytes())
            .await
            .unwrap(),
        Intake::New(_)
    ));
    t.cleanup().await;
}

#[tokio::test]
async fn updates_seen_older_than_a_week_are_pruned() {
    let t = db().await;
    kit_db::sqlx::query(
        "INSERT INTO tg.updates_seen (update_id, seen_at) VALUES (1, now() - interval '8 days'), (2, now() - interval '6 days')",
    )
    .execute(t.db().pool())
    .await
    .unwrap();
    assert_eq!(
        kit_telegram::webhook::prune_updates_seen(t.db())
            .await
            .unwrap(),
        1
    );
    assert_eq!(count(&t, "SELECT count(*) FROM tg.updates_seen").await, 1);
    t.cleanup().await;
}

fn plain_update(id: i64) -> String {
    json!({"update_id": id}).to_string()
}

#[tokio::test]
async fn an_accepted_update_is_answered_ok_whatever_its_handler_does() {
    let t = db().await;
    let wh = Webhook::new(t.db().clone(), Secret::new("s"));
    let runs = Arc::new(AtomicUsize::new(0));
    let seen = runs.clone();
    let handle = async |id: i64, end: fn() -> Result<(), kit_telegram::HandlerError>| {
        let seen = seen.clone();
        wh.handle(
            Some("s"),
            plain_update(id).as_bytes(),
            move |_| async move {
                seen.fetch_add(1, Ordering::SeqCst);
                end()
            },
        )
        .await
    };
    handle(1, || Ok(())).await.unwrap();
    handle(2, || Err("failed".into())).await.unwrap();
    handle(3, || panic!("a handler that panics")).await.unwrap();
    // One that panics before it returns its future.
    let early = |_: Update| -> std::future::Ready<Result<(), kit_telegram::HandlerError>> {
        panic!("a closure that panics")
    };
    wh.handle(Some("s"), plain_update(4).as_bytes(), early)
        .await
        .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 3);
    // None of them runs a second time.
    for id in 1..=4 {
        handle(id, || Ok(())).await.unwrap();
    }
    assert_eq!(runs.load(Ordering::SeqCst), 3);

    let refused = wh
        .handle(None, b"{}", |_| async { Ok(()) })
        .await
        .unwrap_err();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let refused = wh
        .handle(Some("s"), b"x", |_| async { Ok(()) })
        .await
        .unwrap_err();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(WebhookError::Db.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(WebhookError::Busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    t.cleanup().await;
}

/// The server drops the future of a request whose connection closes.
#[tokio::test]
async fn an_update_is_handled_to_the_end_when_its_delivery_is_dropped() {
    let t = db().await;
    let wh = Webhook::new(t.db().clone(), Secret::new("s"));
    let (started, has_started) = tokio::sync::oneshot::channel();
    let (go_on, may_go_on) = tokio::sync::oneshot::channel::<()>();
    let (done, is_done) = tokio::sync::oneshot::channel();
    let body = plain_update(1);
    let delivery = wh.handle(Some("s"), body.as_bytes(), |_| async move {
        started.send(()).unwrap();
        may_go_on.await.unwrap();
        done.send(()).unwrap();
        Ok(())
    });
    tokio::select! {
        _ = delivery => panic!("answered before the handler ended"),
        started = has_started => started.unwrap(),
    }
    go_on.send(()).unwrap();
    is_done.await.unwrap();
    t.cleanup().await;
}

/// The id may be stored although the request was dropped meanwhile: the update must then be handled.
#[tokio::test]
async fn a_delivery_dropped_while_its_id_is_stored_is_still_handled() {
    let t = db().await;
    let wh = Webhook::new(t.db().clone(), Secret::new("s"));
    let mut tx = t.db().pool().begin().await.unwrap();
    kit_db::sqlx::query("LOCK TABLE tg.updates_seen IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    let (done, is_done) = tokio::sync::oneshot::channel();
    let body = plain_update(1);
    let delivery = wh.handle(Some("s"), body.as_bytes(), |_| async move {
        done.send(()).unwrap();
        Ok(())
    });
    let dropped = tokio::time::timeout(Duration::from_millis(200), delivery).await;
    assert!(dropped.is_err(), "answered before the id was stored");
    tx.commit().await.unwrap();
    is_done.await.unwrap();
    t.cleanup().await;
}

#[tokio::test]
async fn a_delivery_over_the_limit_is_refused_and_comes_again() {
    let t = db().await;
    let wh = Webhook::new(t.db().clone(), Secret::new("s")).max_running(1);
    let (started, has_started) = tokio::sync::oneshot::channel();
    let (go_on, may_go_on) = tokio::sync::oneshot::channel::<()>();
    let (first, second) = (plain_update(1), plain_update(2));
    let slow = wh.handle(Some("s"), first.as_bytes(), |_| async move {
        started.send(()).unwrap();
        may_go_on.await?;
        Ok(())
    });
    let deliver = || wh.handle(Some("s"), second.as_bytes(), |_| async { Ok(()) });
    let (slow, ()) = tokio::join!(slow, async {
        has_started.await.unwrap();
        assert!(matches!(deliver().await, Err(WebhookError::Busy)));
        go_on.send(()).unwrap();
    });
    slow.unwrap();
    // Its id was not stored, so the repeated delivery is new.
    let seen = "SELECT count(*) FROM tg.updates_seen";
    assert_eq!(count(&t, seen).await, 1);
    deliver().await.unwrap();
    assert_eq!(count(&t, seen).await, 2);
    t.cleanup().await;
}

#[tokio::test]
async fn the_end_of_the_process_can_wait_for_updates_whose_delivery_is_gone() {
    let t = db().await;
    let wh = Webhook::new(t.db().clone(), Secret::new("s"));
    let (started, has_started) = tokio::sync::oneshot::channel();
    let (go_on, may_go_on) = tokio::sync::oneshot::channel::<()>();
    let handled = Arc::new(Mutex::new(false));
    let done = handled.clone();
    let body = plain_update(1);
    let delivery = wh.handle(Some("s"), body.as_bytes(), |_| async move {
        started.send(()).unwrap();
        may_go_on.await?;
        *done.lock().unwrap() = true;
        Ok(())
    });
    tokio::select! {
        _ = delivery => panic!("answered before the handler ended"),
        started = has_started => started.unwrap(),
    }
    let clone = wh.clone();
    let waited = tokio::time::timeout(Duration::from_millis(100), clone.finish()).await;
    assert!(waited.is_err(), "did not wait for the handler");
    go_on.send(()).unwrap();
    clone.finish().await;
    assert!(*handled.lock().unwrap());
    let late = wh.handle(Some("s"), body.as_bytes(), |_| async { Ok(()) });
    assert!(matches!(late.await, Err(WebhookError::Busy)));
    t.cleanup().await;
}

/// What a person typed is in the message of the error when the step of a flow has another form.
#[test]
fn an_error_of_stored_flow_data_is_logged_without_the_data() {
    let e = serde_json::from_value::<i64>(json!("PRIVATE")).unwrap_err();
    let e: kit_telegram::HandlerError = e.into();
    assert!(!kit_db::describe(e.as_ref()).contains("PRIVATE"));
}

// ------------------------------------------------------------------ flow state

#[tokio::test]
async fn flow_state_round_trip_replace_clear_and_expiry() {
    let t = db().await;
    let flows = FlowStore::new(t.db().clone());
    assert!(flows.get(1).await.unwrap().is_none());

    flows
        .set(
            1,
            "topup",
            "amount",
            &json!({"n": 1}),
            Duration::from_secs(600),
        )
        .await
        .unwrap();
    let s = flows.get(1).await.unwrap().unwrap();
    assert_eq!((s.flow.as_str(), s.step.as_str()), ("topup", "amount"));
    assert_eq!(s.data, json!({"n": 1}));

    flows
        .set(
            1,
            "topup",
            "receipt",
            &json!({"n": 2}),
            Duration::from_secs(600),
        )
        .await
        .unwrap();
    let s = flows.get(1).await.unwrap().unwrap();
    assert_eq!(
        (s.step.as_str(), s.data["n"].as_i64()),
        ("receipt", Some(2))
    );
    assert_eq!(count(&t, "SELECT count(*) FROM tg.flow_state").await, 1);

    // A new store on the same database (a restart) sees it.
    let after_restart = FlowStore::new(t.db().clone());
    assert!(after_restart.get(1).await.unwrap().is_some());

    assert!(flows.clear(1).await.unwrap());
    assert!(!flows.clear(1).await.unwrap());

    flows
        .set(2, "f", "s", &json!({}), Duration::from_millis(1))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(flows.get(2).await.unwrap().is_none());
    assert_eq!(flows.prune_expired().await.unwrap(), 1);
    t.cleanup().await;
}

#[tokio::test]
async fn a_flow_advances_only_from_the_step_it_is_at() {
    let t = db().await;
    let flows = FlowStore::new(t.db().clone());
    let ttl = Duration::from_secs(600);
    let from = ("topup", "amount");
    assert!(
        !flows
            .advance(1, from, "receipt", &json!({}), ttl)
            .await
            .unwrap()
    );

    flows
        .set(1, "topup", "amount", &json!({"n": 1}), ttl)
        .await
        .unwrap();
    let next = json!({"n": 2});
    let (a, b) = tokio::join!(
        flows.advance(1, from, "receipt", &next, ttl),
        flows.advance(1, from, "receipt", &next, ttl)
    );
    assert_eq!(
        u8::from(a.unwrap()) + u8::from(b.unwrap()),
        1,
        "one of two wins"
    );
    let s = flows.get(1).await.unwrap().unwrap();
    assert_eq!((s.step.as_str(), s.data), ("receipt", next));
    // Another flow at a step of the same name is not touched.
    let other = ("order", "receipt");
    assert!(!flows.advance(1, other, "x", &json!({}), ttl).await.unwrap());

    flows
        .set(1, "topup", "amount", &json!({}), Duration::from_millis(1))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !flows
            .advance(1, from, "receipt", &json!({}), ttl)
            .await
            .unwrap(),
        "expired"
    );
    t.cleanup().await;
}

// ------------------------------------------------------------------ router

fn update(v: Value) -> Update {
    serde_json::from_value(v).unwrap()
}

fn msg(id: i64, chat: i64, extra: Value) -> Update {
    let mut m = json!({"message_id": id, "date": 1, "chat": {"id": chat, "type": "private"},
        "from": {"id": chat, "first_name": "A"}});
    let Value::Object(extra) = extra else {
        panic!("`extra` must be a JSON object");
    };
    for (k, v) in extra {
        m[k] = v;
    }
    update(json!({"update_id": id, "message": m}))
}

fn recorder(log: &Arc<Mutex<Vec<String>>>, tag: &'static str) -> kit_telegram::Handler {
    let log = log.clone();
    handler(move |i| {
        let log = log.clone();
        async move {
            let d = match &i.event {
                Event::Command { name, args, .. } => format!("cmd:{name}:{args}"),
                Event::Callback { data, .. } => {
                    format!("cb:{}:{}", data.prefix, data.args.join(","))
                }
                Event::Text(m) => format!("text:{}", m.text.clone().unwrap_or_default()),
                Event::Photo(m) => format!(
                    "photo:{}",
                    m.largest_photo()
                        .map(|p| p.file_id.clone())
                        .unwrap_or_default()
                ),
                Event::Document(_) => "doc".into(),
                Event::Voice(_) => "voice".into(),
                Event::MemberUpdated(_) => "member".into(),
                _ => "a new kind".into(),
            };
            let flow = i
                .flow
                .as_ref()
                .map(|f| format!("{}/{}", f.flow, f.step))
                .unwrap_or_default();
            log.lock().unwrap().push(format!("{tag}|{d}|{flow}"));
            Ok(())
        }
    })
}

#[tokio::test]
async fn commands_addressed_to_another_bot_are_left_alone() {
    let t = db().await;
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let r = Router::new(FlowStore::new(t.db().clone()))
        .bot_username("@ExampleBot")
        .command("start", recorder(&log, "start"))
        .on_text(recorder(&log, "text"));
    r.flows()
        .set(9, "topup", "receipt", &json!({}), Duration::from_secs(600))
        .await
        .unwrap();

    for (id, text) in [(1, "/start@OtherBot"), (2, "/start@other_bot x")] {
        assert_eq!(
            r.dispatch(msg(id, 9, json!({"text": text}))).await.unwrap(),
            Dispatched::Unhandled
        );
    }
    // Another bot's command does not cancel the chat's flow either.
    assert!(r.flows().get(9).await.unwrap().is_some());
    for (id, text) in [
        (3, "/start"),
        (4, "/start@examplebot"),
        (5, "/start@ExampleBot a"),
    ] {
        assert_eq!(
            r.dispatch(msg(id, 9, json!({"text": text}))).await.unwrap(),
            Dispatched::Command
        );
    }
    assert_eq!(log.lock().unwrap().len(), 3);
    t.cleanup().await;
}

#[tokio::test]
async fn a_new_secret_holds_in_every_clone() {
    let t = db().await;
    let wh = Webhook::new(t.db().clone(), Secret::new("old"));
    let clone = wh.clone();
    wh.set_secret(Secret::new("new"));
    assert!(clone.verify(Some("new")) && !clone.verify(Some("old")));

    let seen = Arc::new(Mutex::new(Vec::new()));
    let (first, second) = (seen.clone(), seen.clone());
    let refused = clone
        .handle(Some("old"), br#"{"update_id": 1}"#, move |u| async move {
            first.lock().unwrap().push(u.update_id);
            Ok(())
        })
        .await;
    assert!(matches!(refused, Err(WebhookError::BadSecret)));
    clone
        .handle_verified(br#"{"update_id": 2}"#, move |u| async move {
            second.lock().unwrap().push(u.update_id);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), [2]);
    t.cleanup().await;
}

#[tokio::test]
async fn edits_and_connected_accounts_reach_no_handler() {
    let t = db().await;
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let r = Router::new(FlowStore::new(t.db().clone()))
        .command("start", recorder(&log, "start"))
        .on_text(recorder(&log, "text"));
    let message = json!({"message_id": 1, "date": 1, "text": "/start",
        "chat": {"id": 9, "type": "private"}, "from": {"id": 9, "first_name": "A"}});
    for (id, kind) in [
        "edited_message",
        "business_message",
        "edited_business_message",
    ]
    .into_iter()
    .enumerate()
    {
        let u = update(json!({"update_id": id, kind: message}));
        assert_eq!(
            r.dispatch(u).await.unwrap(),
            Dispatched::Unhandled,
            "{kind}"
        );
    }
    assert!(log.lock().unwrap().is_empty());
    t.cleanup().await;
}

#[tokio::test]
async fn router_dispatches_and_flows_survive_a_restart() {
    let t = db().await;
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let build = |db: &kit_db::Db| {
        Router::new(FlowStore::new(db.clone()))
            .command("start", recorder(&log, "start"))
            .callback("buy", recorder(&log, "buy"))
            .flow("topup", recorder(&log, "flow"))
            .on_text(recorder(&log, "text"))
            .on_photo(recorder(&log, "photo"))
            .on_document(recorder(&log, "document"))
            .on_voice(recorder(&log, "voice"))
            .on_member_updated(recorder(&log, "member"))
    };
    let r = build(t.db());

    assert_eq!(
        r.dispatch(msg(1, 9, json!({"text": "/start@ExampleBot ref7"})))
            .await
            .unwrap(),
        Dispatched::Command
    );
    assert_eq!(
        r.dispatch(msg(2, 9, json!({"text": "hello"})))
            .await
            .unwrap(),
        Dispatched::Text
    );
    let cb = update(json!({"update_id": 3, "callback_query": {
        "id": "q", "from": {"id": 9, "first_name": "A"}, "data": "buy:plan:3",
        "message": {"message_id": 1, "chat": {"id": 9, "type": "private"}}}}));
    assert_eq!(r.dispatch(cb).await.unwrap(), Dispatched::Callback);
    let photo = json!({"photo": [
        {"file_id": "s", "file_unique_id": "a", "width": 10, "height": 10},
        {"file_id": "l", "file_unique_id": "b", "width": 100, "height": 100}]});
    assert_eq!(
        r.dispatch(msg(4, 9, photo.clone())).await.unwrap(),
        Dispatched::Photo
    );
    assert_eq!(
        r.dispatch(msg(
            5,
            9,
            json!({"document": {"file_id": "d", "file_unique_id": "d"}})
        ))
        .await
        .unwrap(),
        Dispatched::Document
    );
    assert_eq!(
        r.dispatch(msg(
            6,
            9,
            json!({"voice": {"file_id": "v", "file_unique_id": "v", "duration": 1}})
        ))
        .await
        .unwrap(),
        Dispatched::Voice
    );
    // Unknown command, unknown callback, bad callback data, sticker-like message.
    assert_eq!(
        r.dispatch(msg(7, 9, json!({"text": "/nope"})))
            .await
            .unwrap(),
        Dispatched::Unhandled
    );
    let bad_cb = update(json!({"update_id": 8, "callback_query": {
        "id": "q", "from": {"id": 9, "first_name": "A"}, "data": "zzz:1"}}));
    assert_eq!(r.dispatch(bad_cb).await.unwrap(), Dispatched::Unhandled);
    assert_eq!(
        r.dispatch(msg(9, 9, json!({}))).await.unwrap(),
        Dispatched::Unhandled
    );

    // Start a flow, "restart" (new router on the same DB), the flow handler gets the message.
    r.flows()
        .set(9, "topup", "receipt", &json!({}), Duration::from_secs(600))
        .await
        .unwrap();
    let r2 = build(t.db());
    assert_eq!(
        r2.dispatch(msg(10, 9, json!({"text": "5000"})))
            .await
            .unwrap(),
        Dispatched::Flow
    );
    assert_eq!(
        r2.dispatch(msg(11, 9, photo)).await.unwrap(),
        Dispatched::Flow
    );
    // Callbacks still route by prefix, and see the flow.
    let cb = update(json!({"update_id": 12, "callback_query": {
        "id": "q", "from": {"id": 9, "first_name": "A"}, "data": "buy:x"}}));
    assert_eq!(r2.dispatch(cb).await.unwrap(), Dispatched::Callback);
    // A command cancels the flow.
    assert_eq!(
        r2.dispatch(msg(13, 9, json!({"text": "/start"})))
            .await
            .unwrap(),
        Dispatched::Command
    );
    assert!(r2.flows().get(9).await.unwrap().is_none());
    assert_eq!(
        r2.dispatch(msg(14, 9, json!({"text": "again"})))
            .await
            .unwrap(),
        Dispatched::Text
    );

    let member = update(json!({"update_id": 15, "my_chat_member": {
        "chat": {"id": 9, "type": "private"}, "from": {"id": 9, "first_name": "A"}, "date": 1,
        "old_chat_member": {"status": "member", "user": {"id": 1, "is_bot": true}},
        "new_chat_member": {"status": "kicked", "user": {"id": 1, "is_bot": true}}}}));
    assert_eq!(
        r2.dispatch(member).await.unwrap(),
        Dispatched::MemberUpdated
    );

    let log = log.lock().unwrap().clone();
    assert_eq!(log[0], "start|cmd:start:ref7|");
    assert_eq!(log[1], "text|text:hello|");
    assert_eq!(log[2], "buy|cb:buy:plan,3|");
    assert_eq!(log[3], "photo|photo:l|");
    assert!(
        log.contains(&"flow|text:5000|topup/receipt".to_owned()),
        "{log:?}"
    );
    assert!(log.contains(&"flow|photo:l|topup/receipt".to_owned()));
    assert!(log.contains(&"buy|cb:buy:x|topup/receipt".to_owned()));
    assert!(log.contains(&"text|text:again|".to_owned()));
    t.cleanup().await;
}

/// Counts the handlers at work; each stays until it is let go.
#[derive(Clone)]
struct Held {
    entered: Arc<AtomicUsize>,
    gate: Arc<tokio::sync::Semaphore>,
}

impl Held {
    fn new() -> Self {
        Self {
            entered: Arc::default(),
            gate: Arc::new(tokio::sync::Semaphore::new(0)),
        }
    }

    fn handler(&self) -> kit_telegram::Handler {
        let held = self.clone();
        handler(move |_| {
            let held = held.clone();
            async move {
                held.entered.fetch_add(1, Ordering::SeqCst);
                held.gate.acquire().await?.forget();
                Ok(())
            }
        })
    }

    /// How many are inside once no more come.
    async fn settled(&self, at_least: usize) -> usize {
        while self.entered.load(Ordering::SeqCst) < at_least {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        self.entered.load(Ordering::SeqCst)
    }
}

/// A press of `from` in the group `chat`.
fn press(id: i64, from: i64, chat: i64) -> Update {
    update(json!({"update_id": id, "callback_query": {
        "id": "q", "from": {"id": from, "first_name": "A"}, "data": "ok",
        "message": {"message_id": 1, "chat": {"id": chat, "type": "group"}}}}))
}

fn spawn_all(r: &Router, updates: impl IntoIterator<Item = Update>) -> tokio::task::JoinSet<()> {
    let mut running = tokio::task::JoinSet::new();
    for u in updates {
        let r = r.clone();
        running.spawn(async move {
            r.dispatch(u).await.unwrap();
        });
    }
    running
}

#[tokio::test]
async fn one_senders_updates_are_handled_in_turn_across_chats() {
    let t = db().await;
    let held = Held::new();
    let r = Router::new(FlowStore::new(t.db().clone()))
        .on_text(held.handler())
        .callback("ok", held.handler());
    // Two messages and a press in a group, all of person 9; person 10 does not wait for them.
    let text = json!({"text": "x"});
    let mut running = spawn_all(
        &r,
        [
            msg(1, 9, text.clone()),
            msg(2, 9, text.clone()),
            press(3, 9, -100),
            msg(4, 10, text),
        ],
    );
    assert_eq!(held.settled(2).await, 2);
    held.gate.add_permits(4);
    while let Some(done) = running.join_next().await {
        done.unwrap();
    }
    assert_eq!(held.entered.load(Ordering::SeqCst), 4);
    t.cleanup().await;
}

#[tokio::test]
async fn a_host_can_choose_whose_updates_wait_for_each_other() {
    let t = db().await;
    let by_chat = |u: &Update| Some(u.callback_query.as_ref()?.message.as_ref()?.chat.id);
    let none = |_: &Update| None;
    let build =
        |held: &Held| Router::new(FlowStore::new(t.db().clone())).callback("ok", held.handler());
    // Two people in one group, then one person twice.
    let held = Held::new();
    let r = build(&held).turn_by(by_chat);
    let mut running = spawn_all(&r, [press(1, 9, -100), press(2, 10, -100)]);
    assert_eq!(held.settled(1).await, 1);
    held.gate.add_permits(2);
    while let Some(done) = running.join_next().await {
        done.unwrap();
    }

    // Without a sender the chat counts: two posts of one channel.
    let held = Held::new();
    let r = Router::new(FlowStore::new(t.db().clone())).on_text(held.handler());
    let post = |id: i64| {
        let mut u = msg(id, -200, json!({"text": "x"}));
        u.message.as_mut().unwrap().from = None;
        u
    };
    let mut running = spawn_all(&r, [post(5), post(6)]);
    assert_eq!(held.settled(1).await, 1);
    held.gate.add_permits(2);
    while let Some(done) = running.join_next().await {
        done.unwrap();
    }

    let held = Held::new();
    let r = build(&held).turn_by(none);
    let mut running = spawn_all(&r, [press(3, 9, -100), press(4, 9, -100)]);
    assert_eq!(held.settled(2).await, 2);
    held.gate.add_permits(2);
    while let Some(done) = running.join_next().await {
        done.unwrap();
    }
    t.cleanup().await;
}

#[tokio::test]
async fn debug_output_holds_nothing_a_person_wrote() {
    let t = db().await;
    let flows = FlowStore::new(t.db().clone());
    let secret = json!({"password": "PRIVATE"});
    flows
        .set(1, "f", "s", &secret, Duration::from_secs(60))
        .await
        .unwrap();
    let flow = flows.get(1).await.unwrap().unwrap();
    let data = kit_telegram::Callback::decode("PRIVATE:PRIVATE".to_lowercase().as_str()).unwrap();
    assert!(!format!("{data:?}").contains("private"));
    let mut u = msg(
        1,
        9,
        json!({"text": "/start PRIVATE", "caption": "PRIVATE",
        "document": {"file_id": "PRIVATE", "file_unique_id": "PRIVATE", "file_name": "PRIVATE"},
        "contact": {"phone_number": "PRIVATE", "first_name": "PRIVATE"}}),
    );
    let from =
        json!({"id": 9, "first_name": "PRIVATE", "last_name": "PRIVATE", "username": "PRIVATE"});
    u.message.as_mut().unwrap().from = serde_json::from_value(from.clone()).unwrap();
    let query = update(json!({"update_id": 2, "callback_query": {
        "id": "PRIVATE", "from": from, "data": "PRIVATE:1"}}));
    let send = SendMessage::new(9, "PRIVATE").html();
    let edit = kit_telegram::EditMessageText::new(9, 1, "PRIVATE");
    let file = kit_telegram::InputFile::Url("https://PRIVATE".into());
    let media = kit_telegram::SendMedia::new(9, file).caption("PRIVATE");
    let broadcast = kit_telegram::BroadcastSpec::new("PRIVATE");
    let tg_file: kit_telegram::TgFile =
        serde_json::from_value(json!({"file_id": "PRIVATE", "file_path": "PRIVATE"})).unwrap();
    let shown =
        format!("{u:?} {query:?} {send:?} {edit:?} {media:?} {broadcast:?} {flow:?} {tg_file:?}");
    assert!(!shown.contains("PRIVATE"), "{shown}");
    assert!(shown.contains("message_id: 1"), "{shown}");
    t.cleanup().await;
}

/// A host's own futures hold this one, so what routing needs must not be in it.
#[tokio::test]
async fn dispatching_holds_little_more_than_the_update() {
    let t = db().await;
    let r = Router::new(FlowStore::new(t.db().clone()));
    let held = size_of_val(&r.dispatch_keeping_unhandled(update(json!({"update_id": 1}))));
    assert!(held <= 3 * size_of::<Update>(), "{held}");
    t.cleanup().await;
}

#[tokio::test]
async fn handler_errors_propagate() {
    let t = db().await;
    let r = Router::new(FlowStore::new(t.db().clone()))
        .on_text(handler(|_| async { Err("boom".into()) }));
    assert!(r.dispatch(msg(1, 1, json!({"text": "x"}))).await.is_err());
    t.cleanup().await;
}

#[tokio::test]
async fn an_unhandled_message_is_handed_back() {
    let t = db().await;
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let r = Router::new(FlowStore::new(t.db().clone())).on_text(recorder(&log, "text"));
    for (id, content) in [
        (1, json!({"text": "/nope"})),
        (
            2,
            json!({"voice": {"file_id": "v", "file_unique_id": "u", "duration": 1}}),
        ),
        (3, json!({})),
    ] {
        let (done, message) = r
            .dispatch_keeping_unhandled(msg(id, 9, content))
            .await
            .unwrap();
        assert_eq!(done, Dispatched::Unhandled);
        let Some(Unhandled::Message(m)) = message else {
            panic!("update {id} came back without its message");
        };
        assert_eq!(m.chat.id, 9);
    }
    // A button nobody knows and one without readable data: the host answers both.
    for data in ["old:1", ""] {
        let mut press = press(5, 9, 9);
        press.callback_query.as_mut().unwrap().data = Some(data.into());
        let (_, left) = r.dispatch_keeping_unhandled(press).await.unwrap();
        assert!(matches!(left, Some(Unhandled::Callback(q)) if q.id == "q"));
    }
    let (done, message) = r
        .dispatch_keeping_unhandled(msg(4, 9, json!({"text": "hi"})))
        .await
        .unwrap();
    assert_eq!((done, message.is_none()), (Dispatched::Text, true));
    t.cleanup().await;
}
