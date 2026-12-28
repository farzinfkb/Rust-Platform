//! Events are stored once, in any order.

mod common;

use chrono::{TimeDelta, Utc};
use common::{World, ago, conversation_of, message_of, new_account, refusal};
use kit_db::{Batches, new_id};
use kit_tenant::ScopeId;
use mod_conversations::core::{
    Attachment, ConversationStatus, Direction, MAX_DRAFT_BYTES, MAX_NAME_CHARS, MAX_TEXT_CHARS,
    MAX_URL_BYTES, MessageStatus,
};
use mod_conversations::{
    AccountRef, Arrival, Change, ChangedBy, ConversationError, DeleteEvent, EditEvent, Event,
    MessageEvent, Participant, StatusEvent,
};

#[tokio::test]
async fn a_message_counts_once() {
    let world = World::new().await;
    let mut event = world.from("ann", "1", "hello\0 there");
    event.attachments = vec![Attachment::new("image", serde_json::json!("a\0b"))];
    let changes = world.apply(Event::Message(event.clone())).await.unwrap();
    let (id, conversation) = (message_of(&changes), conversation_of(&changes));
    assert!(world.apply(Event::Message(event)).await.unwrap().is_empty());

    let stored = world.message(id).await;
    assert_eq!(stored.text.as_deref(), Some("hello there"));
    assert_eq!(stored.attachments[0].source, "ab");
    assert_eq!(stored.status, MessageStatus::Sent);
    let row = world.conversation(conversation).await;
    assert_eq!(row.unread_count, 1);
    assert_eq!(row.last_message_preview.as_deref(), Some("hello there"));
    assert_eq!(row.last_message_direction, Some(Direction::In));
    assert_eq!(row.last_inbound_at, Some(stored.sent_at));
    assert_eq!(world.count("contacts WHERE active_at IS NOT NULL").await, 1);
}

#[tokio::test]
async fn two_first_messages_make_one_contact() {
    let world = World::new().await;
    let events = (0..8).map(|i| {
        let mut event = world.from("ann", &format!("m{i}"), "hi");
        // Each in a conversation of its own, so that only the person is shared.
        event.conversation = format!("c{i}");
        world.apply(Event::Message(event))
    });
    let mut running = Vec::new();
    for event in events {
        running.push(event);
    }
    let [a, b, c, d, e, f, g, h]: [_; 8] = running.try_into().unwrap_or_else(|_| unreachable!());
    let (a, b, c, d, e, f, g, h) = tokio::join!(a, b, c, d, e, f, g, h);
    for changes in [a, b, c, d, e, f, g, h] {
        assert_eq!(changes.unwrap().len(), 2);
    }
    assert_eq!(world.count("contacts").await, 1);
    assert_eq!(world.count("conversations.identities").await, 1);
    assert_eq!(world.count("conversations.conversations").await, 8);
}

#[tokio::test]
async fn a_phone_number_joins_an_earlier_contact() {
    let world = World::new().await;
    let known = |who: &str| {
        let mut person = Participant::new(who);
        person.phone = Some("989121234567".to_owned());
        person
    };
    let mut rows = Vec::new();
    for who in ["ann", "ann-too"] {
        let mut event = world.from(who, who, "hi");
        event.participant = Some(known(who));
        let changes = world.apply(Event::Message(event)).await.unwrap();
        rows.push(world.conversation(conversation_of(&changes)).await);
    }
    assert_eq!(rows[0].contact_id, rows[1].contact_id);
    assert_eq!(world.count("links WHERE digits = '989121234567'").await, 1);
}

#[tokio::test]
async fn names_follow_the_person() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    for (name, want) in [
        (Some("Ann"), Some("Ann")),
        (None, Some("Ann")),
        (Some(" "), Some("Ann")),
        (Some("Ann B."), Some("Ann B.")),
    ] {
        let mut event = world.from("ann", &format!("{name:?}{want:?}"), "x");
        event.participant.as_mut().unwrap().name = name.map(str::to_owned);
        world.apply(Event::Message(event)).await.unwrap();
        let row = world.conversation(id).await;
        assert_eq!(row.display_name.as_deref(), want);
    }
}

#[tokio::test]
async fn history_is_no_news() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let old = |who: &str, id: &str, seconds| {
        let mut event = world.from(who, id, "old");
        event.sent_at = ago(seconds);
        event
    };
    let history = |news_after| Arrival::History { news_after };

    // Older than what is there: only the message is new.
    let event = Event::Message(old("ann", "o1", 5000));
    world.arrive(event, history(None)).await.unwrap();
    let row = world.conversation(id).await;
    assert_eq!(row.unread_count, 1);
    assert_eq!(row.last_message_preview.as_deref(), Some("hi"));

    for (who, news_after, status, unread) in [
        ("bob", None, ConversationStatus::Closed, 0),
        ("cat", Some(ago(4000)), ConversationStatus::Closed, 0),
        ("dan", Some(ago(6000)), ConversationStatus::Open, 1),
    ] {
        let event = Event::Message(old(who, "o1", 5000));
        let changes = world.arrive(event, history(news_after)).await.unwrap();
        let row = world.conversation(conversation_of(&changes)).await;
        assert_eq!((row.status, row.unread_count), (status, unread), "{who}");
        // It still decides whether we may answer.
        assert!(row.last_inbound_at.is_some());
    }
    // What the contact writes next opens it.
    world
        .apply(Event::Message(world.from("bob", "2", "hey")))
        .await
        .unwrap();
    assert_eq!(
        world
            .count("conversations.conversations WHERE status = 'open'")
            .await,
        3
    );
}

#[tokio::test]
async fn a_wrong_clock_does_not_count() {
    let world = World::new().await;
    for (who, sent_at) in [
        ("ann", Utc::now() + TimeDelta::days(9)),
        ("bob", chrono::DateTime::UNIX_EPOCH - TimeDelta::days(9)),
    ] {
        let mut event = world.from(who, "1", "x");
        event.sent_at = sent_at;
        let changes = world.apply(Event::Message(event)).await.unwrap();
        let stored = world.message(message_of(&changes)).await.sent_at;
        assert!(stored <= Utc::now() + TimeDelta::seconds(5));
        assert!(stored >= chrono::DateTime::UNIX_EPOCH);
    }
}

#[tokio::test]
async fn a_paused_account_takes_in_what_came_before() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let pause = world
        .app
        .pause_account(&mut conn, world.scope, world.account);
    pause.await.unwrap();
    let mut nth = 0;
    let mut event = || {
        nth += 1;
        Event::Message(world.from("ann", &format!("m{nth}"), "x"))
    };
    let history = Arrival::History { news_after: None };
    for (arrival, stored) in [
        (Arrival::Told(ago(60)), true),
        (Arrival::Told(Utc::now() + TimeDelta::seconds(60)), false),
        (Arrival::HandedOver, true),
        (history, false),
    ] {
        let changes = world.arrive(event(), arrival).await.unwrap();
        assert_eq!(!changes.is_empty(), stored, "{arrival:?}");
    }
    let resume = world
        .app
        .resume_account(&mut conn, world.scope, world.account);
    resume.await.unwrap();
    assert!(!world.apply(event()).await.unwrap().is_empty());
    let end = world
        .app
        .disconnect_account(&mut conn, world.scope, world.account);
    end.await.unwrap();
    let late = world.arrive(event(), Arrival::HandedOver).await.unwrap();
    assert!(late.is_empty());
}

#[tokio::test]
async fn an_event_for_somebody_else_is_nothing() {
    let world = World::new().await;
    let other = ScopeId::from_uuid(new_id());
    let mut conn = world.conn().await;
    let event = Event::Message(world.from("ann", "1", "x"));
    let arrival = Arrival::HandedOver;
    let changes = world.app.apply(&mut conn, other, &event, arrival).await;
    assert!(changes.unwrap().is_empty());

    let mut event = world.from("ann", "1", "x");
    event.account = AccountRef::External {
        provider: "api".to_owned(),
        external_id: "shop".to_owned(),
    };
    assert_eq!(world.apply(Event::Message(event)).await.unwrap().len(), 2);
}

#[tokio::test]
async fn ids_that_cannot_be_stored_are_refused() {
    let world = World::new().await;
    for bad in [String::new(), "a\0".to_owned(), "x".repeat(501)] {
        let with = |change: fn(&mut MessageEvent, String)| {
            let mut event = world.from("ann", "1", "x");
            change(&mut event, bad.clone());
            world.apply(Event::Message(event))
        };
        for result in [
            with(|event, bad| event.external_id = bad).await,
            with(|event, bad| event.conversation = bad).await,
            with(|event, bad| event.reply_to = Some(bad)).await,
            with(|event, bad| event.participant = Some(Participant::new(bad))).await,
            with(|event, bad| {
                event.account = AccountRef::External {
                    provider: "api".to_owned(),
                    external_id: bad,
                };
            })
            .await,
            world.apply(status(&world, &bad, MessageStatus::Read)).await,
            world
                .apply(edited(&world, &bad, ChangedBy::Us, "x", 0))
                .await,
            world.apply(deleted(&world, &bad, ChangedBy::Us)).await,
        ] {
            assert_eq!(refusal(result), "field_invalid");
        }
    }
    assert_eq!(world.count("conversations.messages").await, 0);
}

fn status(world: &World, external_id: &str, status: MessageStatus) -> Event {
    let mut event = StatusEvent::new(AccountRef::Id(world.account), "ann", external_id, status);
    event.error = Some("blocked".to_owned());
    Event::Status(event)
}

fn edited(world: &World, id: &str, by: ChangedBy, text: &str, seconds: i64) -> Event {
    let account = AccountRef::Id(world.account);
    let mut event = EditEvent::new(account, "ann", id, Some(text.to_owned()), ago(seconds));
    event.by = by;
    Event::Edited(event)
}

fn deleted(world: &World, id: &str, by: ChangedBy) -> Event {
    let mut event = DeleteEvent::new(AccountRef::Id(world.account), "ann", id, Utc::now());
    event.by = by;
    Event::Deleted(event)
}

#[tokio::test]
async fn long_things_are_cut() {
    let world = World::new().await;
    let mut event = world.from("ann", "1", &"س".repeat(MAX_TEXT_CHARS + 5));
    event.attachments = (0..60)
        .map(|i| Attachment::new("image", serde_json::json!(i)))
        .collect();
    let person = event.participant.as_mut().unwrap();
    person.name = Some("n".repeat(1000));
    person.avatar_url = Some("u".repeat(MAX_URL_BYTES + 1));
    let changes = world.apply(Event::Message(event)).await.unwrap();
    let stored = world.message(message_of(&changes)).await;
    assert_eq!(stored.text.unwrap().chars().count(), MAX_TEXT_CHARS);
    assert_eq!(stored.attachments.len(), 50);
    let row = world.conversation(conversation_of(&changes)).await;
    assert_eq!(row.display_name.unwrap().len(), MAX_NAME_CHARS);

    let mut event = world.from("ann", "2", "x");
    event.attachments = ["a".to_owned(), "b".repeat(MAX_DRAFT_BYTES), "c".to_owned()]
        .map(|source| Attachment::new("file", source.into()))
        .into();
    let changes = world.apply(Event::Message(event)).await.unwrap();
    let stored = world.message(message_of(&changes)).await;
    let kept: Vec<_> = stored.attachments.iter().map(|file| &file.source).collect();
    assert_eq!(kept, ["a", "c"]);
}

/// A paused account tells what becomes of its messages. It never gets the ones it did not take in.
#[tokio::test]
async fn news_for_an_account_that_rests() {
    let world = World::new().await;
    world.greeted("ann").await;
    world
        .apply(Event::Message(world.echo("ann", "e1", "hello")))
        .await
        .unwrap();
    let (app, scope, mut conn) = (&world.app, world.scope, world.conn().await);
    app.pause_account(&mut conn, scope, world.account)
        .await
        .unwrap();
    let read = |id: &str| status(&world, id, MessageStatus::Read);
    assert_eq!(world.apply(read("e1")).await.unwrap().len(), 1);
    // It was here before the pause, so it may still come.
    let before = world.arrive(read("e2"), Arrival::Told(ago(60))).await;
    assert_eq!(refusal(before), "not_ready");
    let news = [
        read("e2"),
        edited(&world, "e2", ChangedBy::Us, "x", 0),
        deleted(&world, "e2", ChangedBy::Us),
    ];
    let after = Arrival::Told(Utc::now() + TimeDelta::seconds(60));
    for event in news {
        assert!(world.arrive(event, after).await.unwrap().is_empty());
    }
    app.disconnect_account(&mut conn, scope, world.account)
        .await
        .unwrap();
    for event in [
        edited(&world, "e1", ChangedBy::Us, "x", 0),
        deleted(&world, "e1", ChangedBy::Us),
    ] {
        assert!(
            world
                .arrive(event, Arrival::HandedOver)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

/// An edit that comes after the message is gone, and one that comes twice.
#[tokio::test]
async fn late_and_repeated_changes_are_nothing() {
    let world = World::new().await;
    world.greeted("ann").await;
    let id = message_of(
        &world
            .apply(Event::Message(world.echo("ann", "e1", "a")))
            .await
            .unwrap(),
    );
    let edit = edited(&world, "e1", ChangedBy::Us, "b", 10);
    assert_eq!(world.apply(edit.clone()).await.unwrap().len(), 2);
    assert!(world.apply(edit.clone()).await.unwrap().is_empty());
    world
        .apply(deleted(&world, "e1", ChangedBy::Us))
        .await
        .unwrap();
    let late = edited(&world, "e1", ChangedBy::Us, "c", 0);
    assert!(world.apply(late).await.unwrap().is_empty());
    let stored = world.message(id).await;
    assert!(stored.deleted_at.is_some() && stored.text.as_deref() != Some("c"));
    // What the contact wrote has no way of its own.
    let read = status(&world, "hi-ann", MessageStatus::Read);
    assert!(world.apply(read).await.unwrap().is_empty());
}

#[tokio::test]
async fn one_event_twice_at_once_is_one_message() {
    let world = World::new().await;
    let event = || Event::Message(world.from("ann", "1", "hi"));
    let (a, b) = tokio::join!(world.apply(event()), world.apply(event()));
    assert_eq!(a.unwrap().len() + b.unwrap().len(), 2);
    // Two first messages of one new conversation.
    let first = |id| world.apply(Event::Message(world.from("bob", id, "hi")));
    let (a, b) = tokio::join!(first("1b"), first("2b"));
    let conversation = conversation_of(&a.unwrap());
    assert_eq!(conversation, conversation_of(&b.unwrap()));
    assert_eq!(world.conversation(conversation).await.unread_count, 2);
}

#[tokio::test]
async fn news_of_a_message_wait_for_it() {
    let world = World::new().await;
    let read = || status(&world, "e1", MessageStatus::Read);
    // Neither the conversation nor the message.
    assert!(matches!(
        world.apply(read()).await,
        Err(ConversationError::NotReady(_))
    ));
    let echo = || Event::Message(world.echo("ann", "e1", "hello"));
    assert_eq!(refusal(world.apply(echo()).await), "not_ready");
    let conversation = world.greeted("ann").await;
    assert_eq!(refusal(world.apply(read()).await), "not_ready");

    let id = message_of(&world.apply(echo()).await.unwrap());
    let row = world.conversation(conversation).await;
    assert_eq!(row.last_message_direction, Some(Direction::Out));
    assert_eq!(row.unread_count, 1, "what we write reads nothing");
    for (news, changes) in [
        (MessageStatus::Read, 1),
        (MessageStatus::Read, 0),
        (MessageStatus::Delivered, 0),
        (MessageStatus::Failed, 1),
    ] {
        let got = world.apply(status(&world, "e1", news)).await.unwrap();
        assert_eq!(got.len(), changes, "{news:?}");
    }
    let message = world.message(id).await;
    assert_eq!(message.failure_text.as_deref(), Some("blocked"));
    assert_eq!(world.state(id).await, ("failed", "not_delivered"));
}

#[tokio::test]
async fn everybody_changes_their_own_messages() {
    let world = World::new().await;
    let conversation = world.greeted("ann").await;
    let echo = Event::Message(world.echo("ann", "ours", "hello"));
    world.apply(echo).await.unwrap();
    let edit = |id: &str, by, text: &str, seconds| edited(&world, id, by, text, seconds);
    let delete = |id: &str, by| deleted(&world, id, by);
    let shown = async || {
        let row = world.conversation(conversation).await;
        row.last_message_preview
    };
    for (event, changes) in [
        (edit("ours", ChangedBy::Contact, "forged", 50), 0),
        (edit("hi-ann", ChangedBy::Us, "forged", 50), 0),
        (delete("ours", ChangedBy::Contact), 0),
        (delete("hi-ann", ChangedBy::Us), 0),
        // Not the last one, so the list stays.
        (edit("hi-ann", ChangedBy::Contact, "hi!", 50), 1),
        (edit("ours", ChangedBy::Us, "hello 2", 40), 2),
        (edit("ours", ChangedBy::Author, "late", 45), 0),
    ] {
        let got = world.apply(event).await.unwrap();
        assert_eq!(got.len(), changes, "{got:?}");
    }
    assert_eq!(shown().await.as_deref(), Some("hello 2"));
    let gone = world
        .apply(delete("ours", ChangedBy::Author))
        .await
        .unwrap();
    assert!(gone.contains(&Change::ConversationUpdated(conversation)));
    assert_eq!(shown().await, None);
    let again = world.apply(delete("ours", ChangedBy::Author)).await;
    assert!(again.unwrap().is_empty());
}

#[tokio::test]
async fn an_account_works_in_one_workspace() {
    let world = World::new().await;
    let other = ScopeId::from_uuid(new_id());
    let new = new_account("chat", "api", "shop");
    let mut conn = world.conn().await;
    let app = &world.app;
    let taken = app.connect_account(&mut conn, other, &new).await;
    assert_eq!(refusal(taken), "account_taken");

    app.pause_account(&mut conn, world.scope, world.account)
        .await
        .unwrap();
    // A paused one stays paused when its name comes again.
    let same = app.connect_account(&mut conn, world.scope, &new).await;
    assert_eq!(same.unwrap().status.as_str(), "paused");
    app.connect_account(&mut conn, other, &new).await.unwrap();
    let resumed = app
        .resume_account(&mut conn, world.scope, world.account)
        .await;
    assert_eq!(refusal(resumed), "account_taken");

    for scope in [world.scope, other] {
        assert_eq!(app.accounts(&mut conn, scope).await.unwrap().len(), 1);
    }
    let theirs = app.pause_account(&mut conn, other, world.account).await;
    assert_eq!(refusal(theirs), "account_not_found");
    let batches = Batches::new(1, 1);
    let theirs = app
        .delete_account(world.pool(), other, world.account, batches)
        .await;
    assert_eq!(refusal(theirs), "account_not_found");
    // Its conversations are of another kind.
    let new = new_account("mail", "api", "shop");
    let mail = app.connect_account(&mut conn, other, &new).await;
    assert_eq!(refusal(mail), "account_taken");
    let mut new = new_account("chat", "api", "nul");
    new.username = Some("a\0b".to_owned());
    let stored = app.connect_account(&mut conn, other, &new).await.unwrap();
    assert_eq!(stored.username.as_deref(), Some("ab"));
}
