//! What may be written, and what is refused.

mod common;

use common::{World, refusal, write};
use kit_db::{Uuid, new_id};
use mod_conversations::core::{Attachment, Author, Draft, TemplateRef, WindowState};
use mod_conversations::{Change, Event, NewMessage, Writer};

#[tokio::test]
async fn one_key_is_one_message() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let hello = write("hello", "k1");
    let (first, changes) = world.try_send(id, &hello).await.unwrap();
    assert_eq!(first.status.as_str(), "pending");
    assert_eq!(
        changes,
        [
            Change::MessageCreated(first.id),
            Change::ConversationUpdated(id)
        ]
    );
    let row = world.conversation(id).await;
    assert_eq!(row.unread_count, 0, "who answers has read");
    assert_eq!(row.last_message_preview.as_deref(), Some("hello"));

    let (again, changes) = world.try_send(id, &hello).await.unwrap();
    assert_eq!((again.id, changes.len()), (first.id, 0));
    let other = world.try_send(id, &write("other", "k1")).await;
    assert_eq!(refusal(other), "idempotency_key_reused");
    let same_words = write("hello", "k1").reply_to(first.id);
    let other = world.try_send(id, &same_words).await;
    assert_eq!(refusal(other), "idempotency_key_reused");
    for key in ["", " ", &"k".repeat(201)] {
        let bad = world.try_send(id, &write("x", key)).await;
        assert_eq!(refusal(bad), "field_invalid");
    }
}

#[tokio::test]
async fn twenty_requests_at_once_are_one_message() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let world = std::sync::Arc::new(world);
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let world = world.clone();
        requests.spawn(async move { world.try_send(id, &write("hello", "k")).await.unwrap().0.id });
    }
    let mut ids = requests.join_all().await;
    ids.dedup();
    assert_eq!(ids.len(), 1);
    assert_eq!(
        world
            .count("conversations.messages WHERE direction = 'out'")
            .await,
        1
    );
    assert_eq!(world.count("kit_jobs.jobs").await, 1);
}

#[tokio::test]
async fn drafts_have_to_fit() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let file = |caption: &str| Draft::File {
        file: Attachment::new("image", "key".into()),
        caption: Some(caption.to_owned()),
    };
    for (draft, want) in [
        (Draft::text(" "), "message_empty"),
        (Draft::text("x".repeat(101)), "text_too_long"),
        (file("eleven char"), "text_too_long"),
        (Draft::text("a\0"), "message_unreadable"),
    ] {
        let new = NewMessage::new(draft, Writer::Ai, new_id().to_string());
        assert_eq!(refusal(world.try_send(id, &new).await), want);
    }
    let large = write("x", "k").origin(serde_json::json!("x".repeat(16 << 10)));
    assert_eq!(refusal(world.try_send(id, &large).await), "field_invalid");
    let new =
        NewMessage::new(file("ten chars!"), Writer::Ai, "k").origin(serde_json::json!({"flow": 7}));
    let (stored, _) = world.try_send(id, &new).await.unwrap();
    assert_eq!(stored.attachments[0].source, "key");
    assert_eq!((stored.author, stored.author_id), (Author::Ai, None));
    assert_eq!(stored.origin, new.origin);
}

#[tokio::test]
async fn the_window_decides_who_may_write() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let by = |writer| NewMessage::new(Draft::text("x"), writer, new_id().to_string());
    let person = Writer::Person(Uuid::from_u128(1));
    let template = |writer| {
        let draft = Draft::Template {
            template: TemplateRef {
                name: "hello".to_owned(),
                language: "en".to_owned(),
                parameters: vec![],
            },
            text: None,
        };
        NewMessage::new(draft, writer, new_id().to_string())
    };
    for (hours, new, want) in [
        (23, by(Writer::Ai), ""),
        (25, by(person), ""),
        (25, by(Writer::Ai), "person_required"),
        (24 * 8, by(person), "window_closed"),
        (24 * 8, template(Writer::Ai), ""),
    ] {
        world.last_wrote(id, hours).await;
        let got = world.try_send(id, &new).await;
        let got = got.map_or_else(|error| error.code().1, |_| "");
        assert_eq!(got, want, "{hours} hours, {new:?}");
    }

    // The platform knows of a message that we missed.
    *world.platform.last_inbound.lock().unwrap() = Some(common::ago(60));
    let window = world
        .app
        .refresh_window(world.pool(), world.scope, id)
        .await;
    assert_eq!(window.unwrap().state, WindowState::Open);
    world.try_send(id, &by(Writer::Ai)).await.unwrap();
    // An older time changes nothing.
    *world.platform.last_inbound.lock().unwrap() = Some(common::ago(999_999));
    let window = world
        .app
        .refresh_window(world.pool(), world.scope, id)
        .await;
    assert_eq!(window.unwrap().state, WindowState::Open);
}

#[tokio::test]
async fn an_account_has_to_work() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let hello = write("hello", "k");
    world.try_send(id, &hello).await.unwrap();
    let mut conn = world.conn().await;
    world
        .app
        .pause_account(&mut conn, world.scope, world.account)
        .await
        .unwrap();
    let new = world.try_send(id, &write("x", "k2")).await;
    assert_eq!(refusal(new), "account_disconnected");
    // An answer that is there is given all the same.
    world.try_send(id, &hello).await.unwrap();

    let mail = world.connect(world.scope, "mail", "imap", "a@b").await;
    let mut event = world.from("ann", "1", "hi");
    event.account = mod_conversations::AccountRef::Id(mail);
    let changes = world.apply(Event::Message(event)).await.unwrap();
    let id = common::conversation_of(&changes);
    let new = world.try_send(id, &write("x", "k")).await;
    assert_eq!(refusal(new), "channel_not_configured");
}

#[tokio::test]
async fn answers_name_a_message_of_the_conversation() {
    let world = World::new().await;
    let ann = world.greeted("ann").await;
    let changes = world.apply(Event::Message(world.from("ann", "q", "why?")));
    let question = common::message_of(&changes.await.unwrap());
    let elsewhere = Event::Message(world.from("bob", "z", "x"));
    let elsewhere = common::message_of(&world.apply(elsewhere).await.unwrap());
    let unsent = world.send(ann, "not sent yet").await;
    let answer = |to| write("because", &new_id().to_string()).reply_to(to);
    let other = world.try_send(ann, &answer(elsewhere)).await;
    assert_eq!(refusal(other), "reply_target_not_found");
    let other = world.try_send(ann, &answer(unsent)).await;
    assert_eq!(refusal(other), "reply_not_allowed");
    let (sent, _) = world.try_send(ann, &answer(question)).await.unwrap();
    assert_eq!(sent.reply_to_external_id.as_deref(), Some("q"));
    world.deliver(unsent).await;
    world.deliver(sent.id).await;
    let got = world.platform.got.lock().unwrap().pop().unwrap().1;
    assert_eq!(got.reply_to.unwrap().text.as_deref(), Some("why?"));
}
