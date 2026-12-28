//! A message is sent once, whatever happens on the way.

mod common;

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use common::{World, refusal, write_ai};
use kit_db::Uuid;
use kit_jobs::{CancellationToken, Worker};
use mod_conversations::core::{AfterUnclear, Attachment, Draft, MessageStatus};
use mod_conversations::{
    AccountRef, Change, EditEvent, Event, NewMessage, SendError, StatusEvent, Writer,
};

fn later(after: Option<u64>) -> SendError {
    SendError::Later {
        reason: "busy".to_owned(),
        after: after.map(Duration::from_secs),
    }
}

fn unclear() -> SendError {
    SendError::Unclear("cut off".to_owned())
}

fn keys(world: &World) -> Vec<Uuid> {
    let got = world.platform.got.lock().unwrap();
    got.iter().map(|(_, message)| message.key).collect()
}

/// The platform says that a message did not arrive after all.
async fn came_back(world: &World, external_id: &str) {
    let account = AccountRef::Id(world.account);
    let mut event = StatusEvent::new(account, "ann", external_id, MessageStatus::Failed);
    event.error = Some("no such number".to_owned());
    world.apply(Event::Status(event)).await.unwrap();
}

async fn retry(world: &World, message: Uuid) -> Result<(), mod_conversations::ConversationError> {
    let mut tx = world.pool().begin().await.unwrap();
    world.app.retry(&mut tx, world.scope, message).await?;
    tx.commit().await.unwrap();
    Ok(())
}

async fn edit(
    world: &World,
    message: Uuid,
    text: &str,
) -> Result<Vec<Change>, mod_conversations::ConversationError> {
    let mut tx = world.pool().begin().await.unwrap();
    let done = world.app.edit(&mut tx, world.scope, message, text).await?;
    tx.commit().await.unwrap();
    Ok(done.1)
}

async fn delete(
    world: &World,
    message: Uuid,
) -> Result<Vec<Change>, mod_conversations::ConversationError> {
    let mut tx = world.pool().begin().await.unwrap();
    let done = world.app.delete(&mut tx, world.scope, message).await?;
    tx.commit().await.unwrap();
    Ok(done.1)
}

#[tokio::test]
async fn what_is_sent_is_sent_once() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let message = world.send(id, "hello").await;
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.state(message).await, ("sent", ""));
    let stored = world.message(message).await;
    assert_eq!(stored.external_id.as_deref(), Some("p1"));
    let told = std::mem::take(&mut *world.sink.0.lock().unwrap());
    assert_eq!(told, [Change::MessageUpdated(message)]);
    // The job can come again, also for a message that is gone.
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.deliver(Uuid::nil()).await, None);
    assert_eq!(world.platform.asked(), ["send"]);
}

#[tokio::test]
async fn a_refusal_is_final_until_somebody_tries_again() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    world
        .platform
        .answers([Err(SendError::Refused("blocked".to_owned()))]);
    let message = world.send(id, "hello").await;
    assert_eq!(refusal(retry(&world, message).await), "not_retryable");
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.state(message).await, ("failed", "refused"));
    let stored = world.message(message).await;
    assert_eq!(stored.failure_text.as_deref(), Some("blocked"));

    retry(&world, message).await.unwrap();
    assert_eq!(world.state(message).await, ("pending", ""));
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.state(message).await, ("sent", ""));
    assert_eq!(refusal(retry(&world, message).await), "not_retryable");
    let keys = keys(&world);
    assert_ne!(keys[0], keys[1], "it certainly did not arrive");
}

#[tokio::test]
async fn attempts_end_and_waits_that_were_asked_for_are_free() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let message = world.send(id, "hello").await;
    let attempts = async || {
        let sql = format!("conversations.messages WHERE id = '{message}' AND attempts = ");
        for n in 0..10 {
            if world.count(&format!("{sql}{n}")).await == 1 {
                return n;
            }
        }
        unreachable!()
    };
    world.platform.answers([Err(later(Some(30)))]);
    let wait = world.deliver(message).await;
    assert_eq!(wait, Some(Duration::from_secs(30)));
    assert_eq!(attempts().await, 0);
    // Too early: nothing is asked.
    assert!(world.deliver(message).await.unwrap() > Duration::from_secs(20));
    assert_eq!(world.platform.asked(), ["send"]);

    world.platform.answers((0..6).map(|_| Err(later(None))));
    for (nth, seconds) in [5, 10, 20, 40, 80].into_iter().enumerate() {
        world.due(message).await;
        let wait = world.deliver(message).await;
        assert_eq!(wait, Some(Duration::from_secs(seconds)));
        assert_eq!(attempts().await, nth + 1);
    }
    world.due(message).await;
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.state(message).await, ("failed", "unreachable"));
    assert_eq!(world.platform.asked().len(), 6);

    // For ever is not free.
    let message = world.send(id, "again").await;
    world
        .exec("UPDATE conversations.messages SET waiting_since = now() - interval '2 days' WHERE due_at IS NOT NULL")
        .await;
    world.platform.answers((0..6).map(|_| Err(later(Some(30)))));
    while world.deliver(message).await.is_some() {
        world.due(message).await;
    }
    assert_eq!(world.state(message).await, ("failed", "unreachable"));
}

#[tokio::test]
async fn an_unclear_send_is_looked_for() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    // The first copy belongs to an earlier message with the same words.
    let earlier = world.sent(id, "hello").await;
    assert_eq!(
        world.message(earlier).await.external_id.as_deref(),
        Some("p1")
    );
    world.platform.answers([Err(unclear())]);
    let found = world.send(id, "hello").await;
    assert!(world.deliver(found).await.is_some());
    assert_eq!(world.state(found).await, ("pending", ""));
    *world.platform.copies.lock().unwrap() = Ok(vec!["p1".to_owned(), "copy".to_owned()]);
    world.due(found).await;
    assert_eq!(world.deliver(found).await, None);
    assert_eq!(world.platform.asked(), ["send", "find"]);
    let stored = world.message(found).await;
    assert_eq!(stored.external_id.as_deref(), Some("copy"));

    // Not there: it is sent again, with the same key.
    *world.platform.copies.lock().unwrap() = Ok(vec!["p1".to_owned()]);
    world.platform.answers([Err(unclear())]);
    let lost = world.send(id, "hello").await;
    world.deliver(lost).await;
    world.due(lost).await;
    assert_eq!(world.deliver(lost).await, None);
    assert_eq!(world.platform.asked(), ["send", "find", "send"]);
    assert_eq!(world.state(lost).await, ("sent", ""));
    let keys = keys(&world);
    assert_eq!(keys[keys.len() - 1], keys[keys.len() - 2]);

    // When nobody can look, nothing is sent.
    *world.platform.copies.lock().unwrap() = Err(unclear());
    world.platform.answers([Err(unclear())]);
    let unknown = world.send(id, "hello").await;
    while world.deliver(unknown).await.is_some() {
        world.due(unknown).await;
    }
    assert_eq!(world.state(unknown).await, ("failed", "unconfirmed"));
    let asked = world.platform.asked();
    assert_eq!(asked.iter().filter(|call| *call == "send").count(), 1);

    // Trying again looks first as well.
    *world.platform.copies.lock().unwrap() = Ok(vec!["late".to_owned()]);
    retry(&world, unknown).await.unwrap();
    assert_eq!(world.deliver(unknown).await, None);
    assert_eq!(world.platform.asked(), ["find"]);
    assert_eq!(world.state(unknown).await, ("sent", ""));
}

#[tokio::test]
async fn an_unclear_send_ends_when_nobody_can_look() {
    let world = World::with(AfterUnclear::GiveUp).await;
    let id = world.greeted("ann").await;
    world.platform.answers([Err(unclear())]);
    let message = world.send(id, "hello").await;
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.state(message).await, ("failed", "unconfirmed"));
    assert_eq!(world.platform.asked(), ["send"]);
    // Somebody looked at the chat and wants it sent.
    retry(&world, message).await.unwrap();
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.state(message).await, ("sent", ""));
}

#[tokio::test]
async fn a_platform_that_drops_copies_gets_the_same_key() {
    let world = World::with(AfterUnclear::SendAgain).await;
    let id = world.greeted("ann").await;
    world.platform.answers([Err(unclear())]);
    let message = world.send(id, "hello").await;
    world.deliver(message).await;
    world.due(message).await;
    assert_eq!(world.deliver(message).await, None);
    let keys = keys(&world);
    assert_eq!(keys[0], keys[1]);
    assert_eq!(world.state(message).await, ("sent", ""));
}

/// The process dies after the platform took the message and before that was written down.
#[tokio::test]
async fn a_dead_process_sends_nothing_twice() {
    for (can, asked, state) in [
        (
            AfterUnclear::GiveUp,
            vec!["send"],
            ("failed", "unconfirmed"),
        ),
        (AfterUnclear::LookUp, vec!["send", "find"], ("sent", "")),
    ] {
        let world = World::with(can).await;
        let id = world.greeted("ann").await;
        let message = world.send(id, "hello").await;
        *world.platform.silent.lock().unwrap() = true;
        let dies = tokio::time::timeout(Duration::from_millis(500), world.deliver(message)).await;
        assert!(dies.is_err());
        *world.platform.silent.lock().unwrap() = false;
        // As long as the attempt can still run, another one waits.
        assert!(world.deliver(message).await.unwrap() > Duration::from_secs(120));
        *world.platform.copies.lock().unwrap() = Ok(vec!["copy".to_owned()]);
        world.due(message).await;
        assert_eq!(world.deliver(message).await, None);
        assert_eq!(world.platform.asked(), asked);
        assert_eq!(world.state(message).await, state);
    }
}

#[tokio::test]
async fn two_jobs_for_one_message_send_once() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let message = world.send(id, "hello").await;
    let (a, b) = tokio::join!(world.deliver(message), world.deliver(message));
    // The second one found nothing to do, or an attempt under way.
    assert!(a.is_none() || b.is_none());
    assert_eq!(world.platform.asked(), ["send"]);
    assert_eq!(world.state(message).await, ("sent", ""));
}

/// The platform tells about our message before it answers.
#[tokio::test]
async fn an_early_copy_becomes_the_message() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let message = world.send(id, "hello").await;
    let copy = Event::Message(world.echo("ann", "p1", "hello"));
    let copy = common::message_of(&world.apply(copy).await.unwrap());
    let account = AccountRef::Id(world.account);
    let text = Some("hello!".to_owned());
    let edited = EditEvent::new(account.clone(), "ann", "p1", text, Utc::now());
    world.apply(Event::Edited(edited)).await.unwrap();
    let read = StatusEvent::new(account, "ann", "p1", MessageStatus::Read);
    world.apply(Event::Status(read)).await.unwrap();

    assert_eq!(world.deliver(message).await, None);
    let told = std::mem::take(&mut *world.sink.0.lock().unwrap());
    assert_eq!(
        told[..2],
        [
            Change::MessageRemoved(copy),
            Change::MessageUpdated(message)
        ]
    );
    let stored = world.message(message).await;
    assert_eq!(stored.text.as_deref(), Some("hello!"));
    assert_eq!(stored.status, MessageStatus::Read);
    assert_eq!(world.count("conversations.messages").await, 2);
    // After it was linked a copy is no news.
    let late = Event::Message(world.echo("ann", "p1", "hello"));
    assert!(world.apply(late).await.unwrap().is_empty());

    // An id that belongs to another message of ours.
    world
        .platform
        .answers([Ok(Some("p1".to_owned())), Ok(None)]);
    for _ in 0..2 {
        let other = world.send(id, "other").await;
        assert_eq!(world.deliver(other).await, None);
        assert_eq!(world.state(other).await, ("sent", ""));
        assert_eq!(world.message(other).await.external_id, None);
        assert_eq!(refusal(edit(&world, other, "x").await), "edit_not_allowed");
    }
}

#[tokio::test]
async fn a_message_that_came_back_is_sent_anew() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let message = world.sent(id, "hello").await;
    came_back(&world, "p1").await;
    assert_eq!(world.state(message).await, ("failed", "not_delivered"));
    retry(&world, message).await.unwrap();
    assert_eq!(world.message(message).await.external_id, None);
    assert_eq!(world.deliver(message).await, None);
    let stored = world.message(message).await;
    assert_eq!(stored.external_id.as_deref(), Some("p2"));
    let keys = keys(&world);
    assert_ne!(keys[0], keys[1]);
}

#[tokio::test]
async fn what_changed_since_it_was_written_counts() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    // The window closed meanwhile, and the platform agrees.
    let (kept, _) = world.try_send(id, &write_ai("x", "a")).await.unwrap();
    world.last_wrote(id, 30).await;
    assert_eq!(world.deliver(kept.id).await, None);
    assert_eq!(world.state(kept.id).await, ("failed", "person_required"));
    assert_eq!(world.platform.asked(), ["last"]);
    // It knows of a newer message.
    world.last_wrote(id, 1).await;
    let (sent, _) = world.try_send(id, &write_ai("x", "b")).await.unwrap();
    world.last_wrote(id, 30).await;
    *world.platform.last_inbound.lock().unwrap() = Some(common::ago(60));
    assert_eq!(world.deliver(sent.id).await, None);
    assert_eq!(world.state(sent.id).await, ("sent", ""));
    assert_eq!(world.platform.asked(), ["last", "send"]);
    // A person still may, and the platform is told that it is one.
    *world.platform.last_inbound.lock().unwrap() = None;
    world.last_wrote(id, 30).await;
    world.sent(id, "from a person").await;
    assert!(
        world
            .platform
            .got
            .lock()
            .unwrap()
            .pop()
            .unwrap()
            .0
            .person_only
    );

    let message = world.send(id, "too late").await;
    let mut conn = world.conn().await;
    let end = world
        .app
        .disconnect_account(&mut conn, world.scope, world.account);
    end.await.unwrap();
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(
        world.state(message).await,
        ("failed", "account_disconnected")
    );
    assert_eq!(
        refusal(retry(&world, message).await),
        "account_disconnected"
    );
    assert!(world.platform.asked().is_empty());
}

#[tokio::test]
async fn changes_reach_the_platform_first() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let message = world.sent(id, "hello").await;
    assert!(edit(&world, message, "hello").await.unwrap().is_empty());
    assert_eq!(refusal(edit(&world, message, " ").await), "message_empty");

    edit(&world, message, "hello!").await.unwrap();
    assert_eq!(world.message(message).await.text.as_deref(), Some("hello"));
    assert_eq!(
        refusal(edit(&world, message, "x").await),
        "edit_not_allowed"
    );
    assert_eq!(refusal(delete(&world, message).await), "delete_not_allowed");
    // The first answer is lost: a change can be made twice.
    let answers = [Err(unclear()), Ok(())];
    world.platform.changes.lock().unwrap().extend(answers);
    assert!(world.deliver(message).await.is_some());
    world.due(message).await;
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.platform.asked(), ["edit p1 hello!", "edit p1 hello!"]);
    let stored = world.message(message).await;
    assert_eq!(stored.text.as_deref(), Some("hello!"));
    assert!(stored.edited_at.is_some() && stored.action.is_none());
    let row = world.conversation(id).await;
    assert_eq!(row.last_message_preview.as_deref(), Some("hello!"));

    // A change that is refused leaves the message as it was.
    let refused = Err(SendError::Refused("too old".to_owned()));
    world.platform.changes.lock().unwrap().push_back(refused);
    edit(&world, message, "third").await.unwrap();
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.state(message).await, ("sent", "refused"));
    assert_eq!(world.message(message).await.text.as_deref(), Some("hello!"));
    assert_eq!(refusal(retry(&world, message).await), "not_retryable");

    delete(&world, message).await.unwrap();
    assert_eq!(world.deliver(message).await, None);
    let stored = world.message(message).await;
    assert!(stored.deleted_at.is_some());
    assert_eq!(world.state(message).await, ("sent", ""));
    assert_eq!(world.conversation(id).await.last_message_preview, None);
    assert_eq!(refusal(delete(&world, message).await), "delete_not_allowed");

    let old = world.sent(id, "old").await;
    world
        .exec("UPDATE conversations.messages SET sent_at = now() - interval '2 hours' WHERE deleted_at IS NULL")
        .await;
    assert_eq!(refusal(edit(&world, old, "x").await), "edit_not_allowed");
    delete(&world, old).await.unwrap();
}

#[tokio::test]
async fn a_lost_job_is_made_again() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let message = world.send(id, "hello").await;
    let remind = || world.app.remind(world.pool(), 10);
    assert_eq!(remind().await.unwrap(), 0, "its job has a minute");
    world.exec("DELETE FROM kit_jobs.jobs").await;
    world.due(message).await;
    assert_eq!(remind().await.unwrap(), 1);
    assert_eq!(remind().await.unwrap(), 0);
    assert_eq!(world.count("kit_jobs.jobs").await, 1);
    world.deliver(message).await;
    let left = world
        .count("conversations.messages WHERE remind_at IS NOT NULL")
        .await;
    assert_eq!(left, 0);
}

/// Everything together: a worker with the job, and an answer that comes at the second attempt.
#[tokio::test]
async fn a_worker_sends_what_is_written() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    world.platform.answers([Err(later(Some(1)))]);
    let message = world.send(id, "hello").await;
    let worker = Worker::new(world.pool().clone()).poll_interval(Duration::from_millis(50));
    let worker = world.app.register(worker, Arc::clone(&world.sink) as _);
    let stop = CancellationToken::new();
    let watch = async {
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if world.state(message).await.0 == "sent" {
                break;
            }
        }
        stop.cancel();
    };
    tokio::join!(worker.run(stop.clone()), watch);
    assert_eq!(world.state(message).await, ("sent", ""));
    assert_eq!(world.platform.asked(), ["send", "send"]);
}

/// What was written first goes out first, and the end of one has the next one sent.
#[tokio::test]
async fn messages_keep_their_order() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let mut messages = Vec::new();
    for text in ["one", "two", "three"] {
        messages.push(world.send(id, text).await);
    }
    let other = world.greeted("bob").await;
    let other = world.send(other, "elsewhere").await;
    for later in &messages[1..] {
        assert_eq!(world.deliver(*later).await, None);
        assert_eq!(world.state(*later).await, ("pending", ""));
    }
    assert!(world.platform.asked().is_empty());
    assert_eq!(world.deliver(other).await, None);
    assert_eq!(world.state(other).await, ("sent", ""));

    // Also when the first one fails, for whatever reason.
    let refused = Err(SendError::Refused("no".to_owned()));
    world.platform.answers([refused]);
    for (nth, state) in ["failed", "sent", "sent"].into_iter().enumerate() {
        world.exec("DELETE FROM kit_jobs.jobs").await;
        assert_eq!(world.deliver(messages[nth]).await, None);
        assert_eq!(world.state(messages[nth]).await.0, state);
        for (at, message) in messages.iter().enumerate() {
            let jobs = format!("kit_jobs.jobs WHERE payload = to_jsonb('{message}'::text)");
            assert_eq!(world.count(&jobs).await, i64::from(at == nth + 1));
        }
    }
    let got = world.platform.got.lock().unwrap();
    let texts: Vec<_> = got.iter().map(|(_, sent)| sent.draft.clone()).collect();
    let wrote = ["elsewhere", "one", "two", "three"].map(Draft::text);
    assert_eq!(texts, wrote);
}

/// The window closes, or the account goes, while nobody knows whether a message arrived.
#[tokio::test]
async fn doubt_outlives_the_right_to_send() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let ends = async |found: Option<&str>| {
        world.last_wrote(id, 1).await;
        world.platform.answers([Err(unclear())]);
        let message = world.send(id, "hello").await;
        assert!(world.deliver(message).await.is_some());
        world.last_wrote(id, 24 * 30).await;
        let copies = found.iter().map(|&id| id.to_owned()).collect();
        *world.platform.copies.lock().unwrap() = Ok(copies);
        world.due(message).await;
        assert_eq!(world.deliver(message).await, None);
        message
    };
    let message = ends(Some("copy")).await;
    assert_eq!(world.state(message).await, ("sent", ""));
    assert_eq!(world.platform.asked(), ["send", "last", "find"]);
    // Somebody looked, and it is not there.
    let message = ends(None).await;
    assert_eq!(world.state(message).await, ("failed", "window_closed"));
    assert_eq!(world.platform.asked(), ["send", "last", "find"]);
    // Trying again looks once more, and ends the same way.
    retry(&world, message).await.unwrap();
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.state(message).await, ("failed", "window_closed"));
    assert_eq!(world.platform.asked(), ["last", "find"]);
    // The contact wrote meanwhile, so it goes out.
    *world.platform.last_inbound.lock().unwrap() = Some(common::ago(60));
    let message = ends(None).await;
    assert_eq!(world.state(message).await, ("sent", ""));
    assert_eq!(world.platform.asked(), ["send", "last", "find", "send"]);

    world.platform.answers([Err(unclear())]);
    let message = world.send(id, "hello").await;
    world.deliver(message).await;
    world.due(message).await;
    let mut conn = world.conn().await;
    let end = world
        .app
        .disconnect_account(&mut conn, world.scope, world.account);
    end.await.unwrap();
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.state(message).await, ("failed", "unconfirmed"));
}

/// To look for a message needs no open window.
#[tokio::test]
async fn trying_again_can_look_at_any_time() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    *world.platform.copies.lock().unwrap() = Err(unclear());
    world.platform.answers([Err(unclear())]);
    let message = world.send(id, "hello").await;
    while world.deliver(message).await.is_some() {
        world.due(message).await;
    }
    assert_eq!(world.state(message).await, ("failed", "unconfirmed"));
    world.last_wrote(id, 24 * 30).await;
    *world.platform.copies.lock().unwrap() = Ok(vec!["copy".to_owned()]);
    retry(&world, message).await.unwrap();
    assert_eq!(world.deliver(message).await, None);
    let stored = world.message(message).await;
    assert_eq!(stored.external_id.as_deref(), Some("copy"));
}

/// An event told of the message that nobody could look for.
#[tokio::test]
async fn trying_again_finds_what_an_event_told() {
    let world = World::with(AfterUnclear::GiveUp).await;
    let id = world.greeted("ann").await;
    world.platform.answers([Err(unclear())]);
    let message = world.send(id, "hello").await;
    world.deliver(message).await;
    assert_eq!(world.state(message).await, ("failed", "unconfirmed"));
    for (external_id, text) in [("e1", "other words"), ("e2", "hello")] {
        let echo = Event::Message(world.echo("ann", external_id, text));
        world.apply(echo).await.unwrap();
    }
    world.platform.asked();
    let mut tx = world.pool().begin().await.unwrap();
    let again = world.app.retry(&mut tx, world.scope, message).await;
    let (stored, changes) = again.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(stored.external_id.as_deref(), Some("e2"));
    assert_eq!(stored.status, MessageStatus::Sent);
    assert!(matches!(changes[0], Change::MessageRemoved(_)));
    assert_eq!(world.deliver(message).await, None);
    assert!(world.platform.asked().is_empty());
}

/// The platform took the message, and the database or the feed did not.
#[tokio::test]
async fn an_end_that_cannot_be_written_is_no_second_message() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let fail = |times| {
        world
            .sink
            .1
            .store(times, std::sync::atomic::Ordering::Relaxed)
    };
    let message = world.send(id, "hello").await;
    fail(2);
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.state(message).await, ("sent", ""));
    assert_eq!(world.platform.asked(), ["send"]);

    let message = world.send(id, "again").await;
    fail(3);
    let sink = world.sink.as_ref();
    let end = world.app.deliver(world.pool(), sink, message).await;
    assert_eq!(refusal(end), "internal");
    *world.platform.copies.lock().unwrap() = Ok(vec!["p1".to_owned(), "p2".to_owned()]);
    world.due(message).await;
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.platform.asked(), ["send", "find"]);
    let stored = world.message(message).await;
    assert_eq!(stored.external_id.as_deref(), Some("p2"));
}

/// An attempt that took too long comes to its end after another one began.
#[tokio::test]
async fn a_late_end_counts_only_when_it_was_sent() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    for (answer, state) in [
        (Ok(Some("late".to_owned())), ("sent", "")),
        (Err(SendError::Refused("no".to_owned())), ("pending", "")),
        (Err(later(None)), ("pending", "")),
    ] {
        world
            .exec("DELETE FROM conversations.messages WHERE status = 'pending'")
            .await;
        world.platform.answers([answer]);
        let message = world.send(id, "hello").await;
        let gate = world.platform.gate.lock().await;
        let other = Uuid::from_u128(5);
        let meanwhile = async {
            world.platform.reached.notified().await;
            world
                .exec(&format!(
                    "UPDATE conversations.messages SET claim = '{other}' WHERE id = '{message}'"
                ))
                .await;
            drop(gate);
        };
        tokio::join!(world.deliver(message), meanwhile);
        assert_eq!(world.state(message).await, state);
        let held = format!("conversations.messages WHERE claim = '{other}'");
        assert_eq!(world.count(&held).await, i64::from(state.0 == "pending"));
    }
}

/// The process dies while the platform changes a message.
#[tokio::test]
async fn a_change_that_was_cut_off_is_made_again() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let message = world.sent(id, "hello").await;
    edit(&world, message, "hello!").await.unwrap();
    *world.platform.silent.lock().unwrap() = true;
    let dies = tokio::time::timeout(Duration::from_millis(500), world.deliver(message)).await;
    assert!(dies.is_err());
    *world.platform.silent.lock().unwrap() = false;
    assert!(world.deliver(message).await.unwrap() > Duration::from_secs(120));
    world.due(message).await;
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.platform.asked(), ["edit p1 hello!", "edit p1 hello!"]);
    assert_eq!(world.message(message).await.text.as_deref(), Some("hello!"));

    // The doubt was about the change, not about the message. It comes back and is sent anew.
    came_back(&world, "p1").await;
    retry(&world, message).await.unwrap();
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.platform.asked(), ["send"]);
    let keys = keys(&world);
    assert_ne!(keys[0], keys[1]);
}

/// A change waits as long as the platform asks, however old its message is.
#[tokio::test]
async fn a_change_has_its_own_patience() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let message = world.sent(id, "hello").await;
    world
        .exec("UPDATE conversations.messages SET queued_at = now() - interval '2 days' WHERE queued_at IS NOT NULL")
        .await;
    edit(&world, message, "hello!").await.unwrap();
    let busy = (0..8).map(|_| Err(later(Some(30))));
    world.platform.changes.lock().unwrap().extend(busy);
    for _ in 0..8 {
        assert_eq!(world.deliver(message).await, Some(Duration::from_secs(30)));
        world.due(message).await;
    }
    assert_eq!(world.deliver(message).await, None);
    assert_eq!(world.message(message).await.text.as_deref(), Some("hello!"));
}

/// The platform has another call for the words under a file.
#[tokio::test]
async fn an_edit_says_what_it_changes() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let file = Draft::File {
        file: Attachment::new("image", "key".into()),
        caption: Some("a".to_owned()),
    };
    let new = NewMessage::new(file, Writer::Ai, "k");
    let (stored, _) = world.try_send(id, &new).await.unwrap();
    world.deliver(stored.id).await;
    world.platform.asked();
    edit(&world, stored.id, "b").await.unwrap();
    world.deliver(stored.id).await;
    assert_eq!(world.platform.asked(), ["edit p1 b with files"]);
}

/// The list shows the latest message: what it says now, and nothing when it is gone.
#[tokio::test]
async fn a_list_shows_no_deleted_words() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let first = world.sent(id, "first").await;
    let last = world.sent(id, "last").await;
    let shown = async || world.conversation(id).await.last_message_preview;
    delete(&world, first).await.unwrap();
    world.deliver(first).await;
    assert_eq!(shown().await.as_deref(), Some("last"));
    delete(&world, last).await.unwrap();
    world.deliver(last).await;
    assert_eq!(shown().await, None);
}
