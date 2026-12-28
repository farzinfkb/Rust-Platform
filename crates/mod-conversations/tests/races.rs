//! What happens elsewhere while a message is on its way.

mod common;

use std::time::Duration;

use common::{World, ago, refusal};
use kit_db::{Uuid, new_id, sqlx};
use mod_conversations::core::{AfterUnclear, Attachment, Draft, MessageStatus};
use mod_conversations::{
    AccountRef, CommentEvent, EditEvent, Event, NewMessage, Participant, Post, SendError,
    StatusEvent, Writer,
};

fn unclear() -> SendError {
    SendError::Unclear("cut off".to_owned())
}

fn later() -> SendError {
    SendError::Later {
        reason: "busy".to_owned(),
        after: Some(Duration::from_secs(30)),
    }
}

async fn retry(world: &World, message: Uuid) {
    let mut tx = world.pool().begin().await.unwrap();
    let again = world.app.retry(&mut tx, world.scope, message).await;
    again.unwrap();
    tx.commit().await.unwrap();
}

async fn edit(world: &World, message: Uuid, text: &str) {
    let mut tx = world.pool().begin().await.unwrap();
    let done = world.app.edit(&mut tx, world.scope, message, text).await;
    done.unwrap();
    tx.commit().await.unwrap();
}

fn failed(world: &World, external_id: &str) -> Event {
    let account = AccountRef::Id(world.account);
    let status = MessageStatus::Failed;
    Event::Status(StatusEvent::new(account, "ann", external_id, status))
}

async fn text_of(world: &World, message: Uuid) -> String {
    world.message(message).await.text.unwrap()
}

/// Somebody else of the team writes in the app of the platform.
#[tokio::test]
async fn a_message_of_a_colleague_is_not_ours() {
    let world = World::with(AfterUnclear::GiveUp).await;
    let id = world.greeted("ann").await;
    let image = || Attachment::new("image", "ours".into());
    let photo = |caption: Option<&str>| Draft::File {
        file: image(),
        caption: caption.map(str::to_owned),
    };
    let voice = Attachment::new("voice", "theirs".into());
    for (nth, (draft, text, files, hours)) in [
        // The same words, long after.
        (Draft::text("ok"), Some("ok"), vec![], 2),
        // Two photos without words have nothing in common.
        (photo(None), None, vec![image()], 0),
        // Another kind of file under the same words.
        (photo(Some("look")), Some("look"), vec![voice], 0),
    ]
    .into_iter()
    .enumerate()
    {
        world.platform.answers([Err(unclear())]);
        let new = NewMessage::new(draft, Writer::Ai, new_id().to_string());
        let message = world.try_send(id, &new).await.unwrap().0.id;
        assert_eq!(world.deliver(message).await, None);
        assert_eq!(world.state(message).await, ("failed", "unconfirmed"));
        world
            .exec(&format!(
                "UPDATE conversations.messages SET queued_at = queued_at - interval '{hours} hours',
                        tried_at = tried_at - interval '{hours} hours',
                        tried_since = tried_since - interval '{hours} hours' WHERE id = '{message}'"
            ))
            .await;
        let mut echo = world.echo("ann", &format!("e{nth}"), "");
        echo.text = text.map(str::to_owned);
        echo.attachments = files;
        world.apply(Event::Message(echo)).await.unwrap();
        world.platform.asked();
        retry(&world, message).await;
        assert_eq!(world.state(message).await, ("pending", ""), "{nth}");
        assert_eq!(world.deliver(message).await, None);
        assert_eq!(world.platform.asked(), ["send"]);
    }
}

/// The first of several attempts arrived, and nobody learns of it before the last one failed.
#[tokio::test]
async fn the_copy_of_an_early_attempt_is_found() {
    let world = World::with(AfterUnclear::SendAgain).await;
    let id = world.greeted("ann").await;
    world
        .platform
        .answers(std::iter::repeat_n(Err(unclear()), 6));
    let message = world.send(id, "hello").await;
    while world.deliver(message).await.is_some() {
        // A minute goes by.
        world
            .exec("UPDATE conversations.messages SET tried_at = tried_at - interval '1 minute',
                          tried_since = tried_since - interval '1 minute' WHERE tried_at IS NOT NULL")
            .await;
        world.due(message).await;
    }
    assert_eq!(world.state(message).await, ("failed", "unconfirmed"));
    let mut echo = world.echo("ann", "early", "hello");
    echo.sent_at = ago(5 * 60);
    world.apply(Event::Message(echo)).await.unwrap();
    retry(&world, message).await;
    let stored = world.message(message).await;
    assert_eq!(stored.status, MessageStatus::Sent);
    assert_eq!(stored.external_id.as_deref(), Some("early"));
}

/// Two messages with the same words, and the platform tells of the second before it answers.
#[tokio::test]
async fn a_copy_of_what_is_on_its_way_is_not_taken() {
    let world = World::with(AfterUnclear::GiveUp).await;
    let id = world.greeted("ann").await;
    world.platform.answers([Err(unclear())]);
    let first = world.send(id, "ok").await;
    assert_eq!(world.deliver(first).await, None);
    let second = world.send(id, "ok").await;
    // The permit of the first one.
    world.platform.reached.notified().await;
    let gate = world.platform.gate.lock().await;
    let meanwhile = async {
        world.platform.reached.notified().await;
        let echo = world.echo("ann", "p1", "ok");
        world.apply(Event::Message(echo)).await.unwrap();
        retry(&world, first).await;
        assert_eq!(world.state(first).await, ("pending", ""));
        drop(gate);
    };
    let (wait, ()) = tokio::join!(world.deliver(second), meanwhile);
    assert_eq!(wait, None);
    let stored = world.message(second).await;
    assert_eq!(stored.external_id.as_deref(), Some("p1"));
}

/// A message that may have arrived goes in front of one that is under way. When that one has to wait, the first is woken.
#[tokio::test]
async fn an_attempt_that_waits_lets_others_go() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    *world.platform.copies.lock().unwrap() = Err(unclear());
    world.platform.answers([Err(unclear())]);
    let first = world.send(id, "first").await;
    while world.deliver(first).await.is_some() {
        world.due(first).await;
    }
    assert_eq!(world.state(first).await, ("failed", "unconfirmed"));

    world.platform.answers([Err(later())]);
    let second = world.send(id, "second").await;
    // The permit of the first one.
    world.platform.reached.notified().await;
    let gate = world.platform.gate.lock().await;
    let meanwhile = async {
        world.platform.reached.notified().await;
        retry(&world, first).await;
        assert_eq!(world.deliver(first).await, None);
        assert_eq!(world.state(first).await, ("pending", ""));
        world.exec("DELETE FROM kit_jobs.jobs").await;
        drop(gate);
    };
    let (wait, ()) = tokio::join!(world.deliver(second), meanwhile);
    assert_eq!(wait, Some(Duration::from_secs(30)));
    let jobs = |id: Uuid| format!("kit_jobs.jobs WHERE payload = to_jsonb('{id}'::text)");
    assert_eq!(world.count(&jobs(first)).await, 1);
    assert_eq!(world.count(&jobs(second)).await, 0);
}

/// Two people edit one message, one of them here.
#[tokio::test]
async fn the_last_edit_stays() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    for (nth, (seconds, left)) in [(0, "theirs"), (60, "ours")].into_iter().enumerate() {
        let external_id = format!("p{}", nth + 1);
        let message = world.sent(id, "hello").await;
        world
            .exec("UPDATE conversations.messages SET sent_at = now() - interval '5 minutes'")
            .await;
        edit(&world, message, "ours").await;
        let theirs = |text: &str, at| {
            let account = AccountRef::Id(world.account);
            let text = Some(text.to_owned());
            Event::Edited(EditEvent::new(account, "ann", &external_id, text, at))
        };
        let gate = world.platform.gate.lock().await;
        world.platform.asked();
        let meanwhile = async {
            while world.platform.calls.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            world.apply(theirs("theirs", ago(seconds))).await.unwrap();
            drop(gate);
        };
        let (wait, ()) = tokio::join!(world.deliver(message), meanwhile);
        assert_eq!(wait, None);
        assert_eq!(text_of(&world, message).await, left);
        assert!(world.message(message).await.action.is_none());
        // News of an edit from before ours come late.
        world.apply(theirs("before", ago(3))).await.unwrap();
        assert_eq!(text_of(&world, message).await, left);
        // One of the same second counts: a platform can keep whole seconds.
        let begun = world.message(message).await.edited_at.unwrap();
        assert!(left == "theirs" || begun.timestamp_subsec_nanos() == 0);
        world.apply(theirs("last", begun)).await.unwrap();
        assert_eq!(text_of(&world, message).await, "last");
    }
}

/// News of a copy that came back say nothing about the one that was sent after it.
#[tokio::test]
async fn the_copy_that_came_back_is_forgotten() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let message = world.sent(id, "hello").await;
    world.apply(failed(&world, "p1")).await.unwrap();
    retry(&world, message).await;
    // A look finds the old copy too.
    world.platform.answers([Err(unclear())]);
    assert!(world.deliver(message).await.is_some());
    let copies = ["p1", "p9"].map(str::to_owned).to_vec();
    *world.platform.copies.lock().unwrap() = Ok(copies);
    world.due(message).await;
    assert_eq!(world.deliver(message).await, None);
    let stored = world.message(message).await;
    assert_eq!(stored.external_id.as_deref(), Some("p9"));

    let before = world.count("conversations.messages").await;
    let echo = Event::Message(world.echo("ann", "p1", "hello"));
    for event in [failed(&world, "p1"), echo] {
        assert_eq!(world.apply(event).await.unwrap(), []);
    }
    assert_eq!(world.count("conversations.messages").await, before);
    assert_eq!(world.state(message).await, ("sent", ""));
    // One that nobody knows can still come.
    let end = world.apply(failed(&world, "p5")).await;
    assert_eq!(refusal(end), "not_ready");
}

/// Somebody tries again after days, and the platform asks to wait.
#[tokio::test]
async fn trying_again_brings_new_patience() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    *world.platform.copies.lock().unwrap() = Err(unclear());
    world.platform.answers([Err(unclear())]);
    let message = world.send(id, "hello").await;
    while world.deliver(message).await.is_some() {
        world.due(message).await;
    }
    world
        .exec("UPDATE conversations.messages SET queued_at = now() - interval '2 days' WHERE queued_at IS NOT NULL")
        .await;
    *world.platform.copies.lock().unwrap() = Err(later());
    retry(&world, message).await;
    for _ in 0..8 {
        assert_eq!(world.deliver(message).await, Some(Duration::from_secs(30)));
        world.due(message).await;
    }
    *world.platform.copies.lock().unwrap() = Ok(vec!["copy".to_owned()]);
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.state(message).await, ("sent", ""));
}

/// The first comment of a thread goes while an answer to it comes in.
#[tokio::test]
async fn an_answer_to_a_vanishing_comment_is_too_early() {
    let world = World::new().await;
    let comment = |id: &str, parent: Option<&str>, who: &str| {
        let account = AccountRef::Id(world.account);
        let mut event = CommentEvent::new(account, id, Post::new("post"), "x", ago(60));
        event.parent = parent.map(str::to_owned);
        event.author = Some(Participant::new(who));
        Event::Comment(event)
    };
    world.apply(comment("c1", None, "ann")).await.unwrap();
    let mut other = world.pool().begin().await.unwrap();
    sqlx::query("DELETE FROM conversations.comments")
        .execute(&mut *other)
        .await
        .unwrap();
    let release = async {
        let waits =
            "pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'";
        while world.count(waits).await == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        other.commit().await.unwrap();
    };
    let (end, ()) = tokio::join!(world.apply(comment("c2", Some("c1"), "bob")), release);
    assert_eq!(refusal(end), "not_ready");
}
