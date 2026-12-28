//! Streams over a real database. Two hubs stand for two processes.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use http_body_util::BodyExt;
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_realtime::core::{Member, Message, Room};
use kit_realtime::{Gate, Hub, HubConfig, Visit, send, send_later};
use ports::PortError;
use serde_json::json;
use tokio::sync::{Notify, oneshot};

const LONG: Duration = Duration::from_secs(20);

/// Answers with what a test sets.
#[derive(Default)]
struct Door {
    member: Mutex<Option<Member>>,
    broken: Mutex<bool>,
    visits: Mutex<Vec<Visit>>,
    /// While set, an opening waits after it was answered.
    held: Mutex<Option<Arc<Notify>>>,
    asked: Notify,
}

impl Door {
    fn set(&self, member: Option<Member>) {
        *self.member.lock().unwrap() = member;
    }

    fn asked_for(&self, visit: Visit) -> usize {
        let visits = self.visits.lock().unwrap();
        visits.iter().filter(|v| **v == visit).count()
    }

    /// Until streams were looked at again `times` times in all.
    async fn rechecked(&self, times: usize) {
        let looked = async {
            while self.asked_for(Visit::Recheck) < times {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(LONG, looked).await.unwrap();
    }
}

#[async_trait]
impl Gate for Door {
    async fn member(&self, _: &HeaderMap, visit: Visit) -> Result<Option<Member>, PortError> {
        self.visits.lock().unwrap().push(visit);
        let member = self.member.lock().unwrap().clone();
        let held = self.held.lock().unwrap().clone();
        if let (Some(held), Visit::Open) = (held, visit) {
            self.asked.notify_one();
            held.notified().await;
        }
        if *self.broken.lock().unwrap() {
            return Err(PortError("no answer".into()));
        }
        Ok(member)
    }
}

struct World {
    test: TestDb,
    door: Arc<Door>,
    hub: Hub,
    stop: Option<oneshot::Sender<()>>,
}

impl World {
    async fn new(config: HubConfig) -> Self {
        let test = TestDb::new(&[]).await;
        let door = Arc::new(Door::default());
        let hub = Hub::new(door.clone(), config);
        let (stop, stopped) = oneshot::channel::<()>();
        let stopped = async {
            let _ = stopped.await;
        };
        hub.listen(test.db(), stopped).await;
        World {
            test,
            door,
            hub,
            stop: Some(stop),
        }
    }

    async fn send(&self, messages: &[Message]) {
        let mut conn = self.test.db().pool().acquire().await.unwrap();
        send(&mut conn, messages).await.unwrap();
    }

    async fn open(&self) -> Events {
        Events::open(&self.hub).await
    }

    async fn status(&self, headers: &HeaderMap) -> StatusCode {
        match self.hub.open(headers).await {
            Ok(response) => response.status(),
            Err(e) => axum::response::IntoResponse::into_response(e).status(),
        }
    }
}

struct Events {
    body: Body,
    waiting: VecDeque<String>,
}

impl Events {
    async fn open(hub: &Hub) -> Self {
        let response = hub.open(&HeaderMap::new()).await.unwrap();
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert_eq!(response.headers()["cache-control"], "no-cache");
        let mut events = Events {
            body: response.into_body(),
            waiting: VecDeque::new(),
        };
        let ready = events.next().await.unwrap();
        assert!(ready.starts_with("retry: 5000\nevent: ready\n"), "{ready}");
        events
    }

    /// The next frame, or `None` when the stream ended.
    async fn next(&mut self) -> Option<String> {
        while self.waiting.is_empty() {
            let frame = tokio::time::timeout(LONG, self.body.frame()).await;
            let data = frame.expect("in time")?.unwrap().into_data().unwrap();
            let text = String::from_utf8(data.to_vec()).unwrap();
            assert!(text.ends_with("\n\n"), "{text}");
            self.waiting
                .extend(text.split_terminator("\n\n").map(str::to_owned));
        }
        self.waiting.pop_front()
    }

    async fn expect(&mut self, event: &str, data: &str) {
        let got = self.next().await;
        assert_eq!(got.unwrap(), format!("event: {event}\ndata: {data}"));
    }
}

fn anna() -> Member {
    Member::new(new_id(), new_id())
}

fn message(room: Room, event: &str) -> Message {
    Message::new([room], event, &json!({})).unwrap()
}

fn quick() -> HubConfig {
    HubConfig {
        recheck: Duration::from_millis(50),
        ..HubConfig::default()
    }
}

#[tokio::test]
async fn a_message_reaches_its_rooms_in_every_process() {
    let world = World::new(HubConfig::default()).await;
    let there = Hub::new(world.door.clone(), HubConfig::default());
    there.listen(world.test.db(), std::future::pending()).await;
    let scope = new_id();
    let member = anna().in_scope(scope, ["inbox"]);
    world.door.set(Some(member.clone()));
    let mut here = world.open().await;
    let mut there = Events::open(&there).await;
    world.door.set(Some(anna().in_scope(new_id(), ["inbox"])));
    let mut stranger = world.open().await;

    let both = [Room::in_scope(scope, "inbox"), Room::user(member.user)];
    world
        .send(&[
            message(Room::in_scope(scope, "staff"), "not.for.them"),
            Message::new(both, "once", &json!({"n": 1})).unwrap(),
            message(Room::session(member.session), "last"),
        ])
        .await;
    for events in [&mut here, &mut there] {
        events.expect("once", r#"{"n":1}"#).await;
        events.expect("last", "{}").await;
    }
    world
        .send(&[message(
            Room::in_scope(world.scope_of_stranger(), "inbox"),
            "hers",
        )])
        .await;
    stranger.expect("hers", "{}").await;
    world.test.cleanup().await;
}

impl World {
    fn scope_of_stranger(&self) -> Uuid {
        let member = self.door.member.lock().unwrap();
        member.as_ref().unwrap().scope.unwrap()
    }
}

#[tokio::test]
async fn only_what_is_committed_is_told() {
    let world = World::new(HubConfig::default()).await;
    let member = anna();
    let room = Room::user(member.user);
    world.door.set(Some(member));
    let mut events = world.open().await;
    let mut tx = world.test.db().pool().begin().await.unwrap();
    let undone = message(room.clone(), "undone");
    send(&mut tx, &[undone]).await.unwrap();
    tx.rollback().await.unwrap();

    // Longer than one notification, and in order with the ones around it.
    let long = "س".repeat(20_000);
    let mut tx = world.test.db().pool().begin().await.unwrap();
    let first = message(room.clone(), "first");
    let second = Message::new([room.clone()], "second", &long).unwrap();
    send(&mut tx, &[first, second]).await.unwrap();
    send(&mut tx, &[message(room.clone(), "third")])
        .await
        .unwrap();
    send(&mut tx, &[]).await.unwrap();
    tx.commit().await.unwrap();
    events.expect("first", "{}").await;
    events.expect("second", &format!("\"{long}\"")).await;
    events.expect("third", "{}").await;

    send_later(world.test.db(), vec![message(room, "later")]);
    events.expect("later", "{}").await;
    world.test.cleanup().await;
}

#[tokio::test]
async fn who_may_open_a_stream() {
    let world = World::new(HubConfig {
        origins: vec!["https://app.example.com".into()],
        streams_per_user: 2,
        ..HubConfig::default()
    })
    .await;
    let mut headers = HeaderMap::new();
    assert_eq!(world.status(&headers).await, StatusCode::UNAUTHORIZED);
    world.door.set(Some(anna()));
    for foreign in ["https://evil.example.com", "null", "http://app.example.com"] {
        headers.insert("origin", foreign.parse().unwrap());
        let asked = world.door.visits.lock().unwrap().len();
        assert_eq!(world.status(&headers).await, StatusCode::FORBIDDEN);
        assert_eq!(world.door.visits.lock().unwrap().len(), asked);
    }
    headers.insert("origin", "https://app.example.com".parse().unwrap());
    assert_eq!(world.status(&headers).await, StatusCode::OK);
    *world.door.broken.lock().unwrap() = true;
    let failed = world.status(&headers).await;
    assert_eq!(failed, StatusCode::INTERNAL_SERVER_ERROR);
    *world.door.broken.lock().unwrap() = false;

    assert_eq!(world.hub.open_streams(), 0, "an answer that is dropped");
    let one = world.open().await;
    let _two = world.open().await;
    assert_eq!(world.hub.open_streams(), 2);
    assert_eq!(world.status(&headers).await, StatusCode::TOO_MANY_REQUESTS);
    drop(one);
    let _three = world.open().await;
    world.door.set(Some(anna()));
    let _other = world.open().await;
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_member_who_lost_a_right_loses_the_stream() {
    let world = World::new(quick()).await;
    let member = anna();
    let (old, new) = (new_id(), new_id());
    let inbox = member.clone().in_scope(old, ["inbox", "staff"]);
    world.door.set(Some(inbox.clone()));

    let mut events = world.open().await;
    // Nobody reads meanwhile.
    world.door.rechecked(3).await;
    world
        .send(&[message(Room::in_scope(old, "staff"), "x")])
        .await;
    events.expect("x", "{}").await;
    world
        .door
        .set(Some(member.clone().in_scope(old, ["inbox"])));
    assert_eq!(events.next().await, None);
    assert_eq!(events.next().await, None);

    let mut events = world.open().await;
    world.door.set(Some(member.in_scope(new, ["inbox"])));
    let data = json!({"scope": new}).to_string();
    events.expect("scope.switched", &data).await;
    assert_eq!(events.next().await, None);

    let mut events = world.open().await;
    world.door.set(None);
    assert_eq!(events.next().await, None);
    drop(events);
    assert_eq!(world.hub.open_streams(), 0);
    assert_eq!(world.door.asked_for(Visit::Open), 3);
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_gate_that_cannot_tell_keeps_the_stream_for_a_while() {
    let world = World::new(HubConfig {
        unchecked: Duration::from_millis(1500),
        ..quick()
    })
    .await;
    let member = anna();
    let room = Room::user(member.user);
    world.door.set(Some(member));
    let mut events = world.open().await;
    let before = world.door.asked_for(Visit::Recheck);
    *world.door.broken.lock().unwrap() = true;
    world.door.rechecked(before + 3).await;
    world.send(&[message(room, "still")]).await;
    events.expect("still", "{}").await;
    assert_eq!(events.next().await, None);
    world.test.cleanup().await;
}

#[tokio::test]
async fn streams_of_a_user_or_a_session_end_at_once() {
    let world = World::new(HubConfig::default()).await;
    let there = Hub::new(world.door.clone(), HubConfig::default());
    there.listen(world.test.db(), std::future::pending()).await;
    let user = new_id();
    let (one, two) = (Member::new(user, new_id()), Member::new(user, new_id()));
    world.door.set(Some(two));
    let mut second = Events::open(&there).await;
    world.door.set(Some(one.clone()));
    let mut first = world.open().await;

    let after = message(Room::user(user), "after");
    world
        .send(&[Message::close_session(one.session), after])
        .await;
    assert_eq!(first.next().await, None);
    second.expect("after", "{}").await;
    world.send(&[Message::close_user(user)]).await;
    assert_eq!(second.next().await, None);
    world.test.cleanup().await;
}

/// The gate says yes, the session ends, and only then the stream takes its place.
#[tokio::test]
async fn a_session_that_ends_while_a_stream_opens_ends_it_too() {
    let world = World::new(HubConfig::default()).await;
    let member = anna();
    let canary = anna();
    world.door.set(Some(canary.clone()));
    let mut heard = world.open().await;
    world.door.set(Some(member.clone()));
    let go = Arc::new(Notify::new());
    *world.door.held.lock().unwrap() = Some(Arc::clone(&go));
    let headers = HeaderMap::new();
    let opening = world.hub.open(&headers);
    let meanwhile = async {
        world.door.asked.notified().await;
        world.door.set(None);
        let seen = message(Room::user(canary.user), "seen");
        world
            .send(&[Message::close_session(member.session), seen])
            .await;
        heard.expect("seen", "{}").await;
        go.notify_one();
    };
    let (opened, ()) = tokio::join!(opening, meanwhile);
    let all = opened.unwrap().into_body().collect();
    tokio::time::timeout(LONG, all).await.unwrap().unwrap();
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_client_that_reads_too_slowly_is_told_to_read_again() {
    let world = World::new(HubConfig {
        queue: 3,
        ..HubConfig::default()
    })
    .await;
    let member = anna();
    let room = Room::user(member.user);
    world.door.set(Some(member));
    let mut slow = world.open().await;
    let mut quick = world.open().await;
    let many: Vec<Message> = (0..4)
        .map(|n| message(room.clone(), &format!("n{n}")))
        .collect();
    world.send(&many[..3]).await;
    for n in 0..3 {
        quick.expect(&format!("n{n}"), "{}").await;
    }
    world.send(&many[3..]).await;
    quick.expect("n3", "{}").await;
    slow.expect("resync", "{}").await;
    world.send(&[message(room, "after")]).await;
    slow.expect("after", "{}").await;
    world.test.cleanup().await;
}

#[tokio::test]
async fn a_lost_connection_has_everybody_read_again() {
    let world = World::new(HubConfig::default()).await;
    world.door.set(Some(anna()));
    let mut events = world.open().await;
    world.cut().await;
    events.expect("resync", "{}").await;
    world.door.rechecked(1).await;

    // An order to end it may be among what is lost, so the member is looked at again too, long before a minute.
    world.door.set(None);
    world.cut().await;
    while let Some(frame) = events.next().await {
        assert_eq!(frame, "event: resync\ndata: {}");
    }
    world.test.cleanup().await;
}

impl World {
    /// Ends the connection of the listener.
    async fn cut(&self) {
        let cut = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
                   WHERE datname = current_database() AND query LIKE 'LISTEN%' AND pid <> pg_backend_pid()";
        let cut = sqlx::query(cut).execute(self.test.db().pool()).await;
        assert_eq!(cut.unwrap().rows_affected(), 1);
    }
}

#[tokio::test]
async fn a_quiet_stream_is_kept_alive_and_ends_with_the_server() {
    let mut world = World::new(HubConfig {
        heartbeat: Duration::from_millis(100),
        ..HubConfig::default()
    })
    .await;
    world.door.set(Some(anna()));
    let mut events = world.open().await;
    assert_eq!(events.next().await.unwrap(), ": ping");
    world.stop.take().unwrap().send(()).unwrap();
    while let Some(frame) = events.next().await {
        assert_eq!(frame, ": ping");
    }
    let refused = world.status(&HeaderMap::new()).await;
    assert_eq!(refused, StatusCode::SERVICE_UNAVAILABLE);
    world.test.cleanup().await;
}
