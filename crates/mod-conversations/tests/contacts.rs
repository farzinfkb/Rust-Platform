//! What the module that keeps contacts asks of the channels.

mod common;

use std::sync::Arc;

use common::{Contacts, World, ago, message_of};
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use mod_conversations::core::{Attachment, ReplyWindow, TextLimits, sender_lock_key};
use mod_conversations::{
    AccountRef, Channel, CommentEvent, Conversations, Event, Participant, Post,
};
use ports::contacts::{ContactChannels, SplitMove};

/// The same conversations, where the people of the mail are numbers.
fn with_numbers() -> Conversations {
    let limits = TextLimits {
        text: 100,
        caption: 100,
    };
    let always = ReplyWindow::Always;
    let channels = vec![
        Channel::new("chat", "api", always, limits),
        Channel::new("mail", "imap", always, limits).phone_numbers(),
    ];
    Conversations::new(channels, Arc::new(Contacts))
}

async fn contact(world: &World, who: &str) -> Uuid {
    let conversation = world.greeted(who).await;
    world.conversation(conversation).await.contact_id
}

#[tokio::test]
async fn identities_and_their_numbers() {
    let world = World::new().await;
    let app = with_numbers();
    let mail = world.connect(world.scope, "mail", "imap", "us").await;
    let ann = contact(&world, "447700900123").await;
    let scope = world.scope;
    world
        .exec(&format!(
            "INSERT INTO conversations.identities (id, scope_id, account_id, external_id, contact_id)
             SELECT gen_random_uuid(), '{}', '{mail}', who, '{ann}'
               FROM unnest(ARRAY['+447700900123', '447700900456', 'not a number', '+']) who",
            scope.as_uuid()
        ))
        .await;
    let mut conn = world.conn().await;
    let all = app.identities(&mut conn, scope, ann).await.unwrap();
    let mut numbers: Vec<_> = all
        .iter()
        .map(|one| (one.external_id.as_str(), one.phone.as_deref()))
        .collect();
    numbers.sort_unstable();
    let expected = [
        ("+", None),
        ("+447700900123", Some("447700900123")),
        ("447700900123", None),
        ("447700900456", Some("447700900456")),
        ("not a number", None),
    ];
    assert_eq!(numbers, expected, "only where people are numbers");
    let one = &all[0];
    assert_eq!(one.lock_key, sender_lock_key(one.account, &one.external_id));
    let found = app.identity(&mut conn, scope, one.id).await.unwrap();
    assert_eq!(found.unwrap().external_id, one.external_id);
    let elsewhere = ScopeId::from_uuid(new_id());
    let found = app.identity(&mut conn, elsewhere, one.id).await.unwrap();
    assert!(found.is_none());

    let other = new_id();
    for (digits, except, count) in [
        ("447700900123", other, 1),
        ("447700900456", other, 1),
        ("447700900123", ann, 0),
        ("447700900999", other, 0),
    ] {
        let found = app.with_number(&mut conn, scope, digits, except, 10);
        assert_eq!(found.await.unwrap().len(), count, "{digits}");
        let found = world.app.with_number(&mut conn, scope, digits, except, 10);
        assert!(found.await.unwrap().is_empty(), "no channel has numbers");
    }
}

#[tokio::test]
async fn a_message_with_the_own_card() {
    let world = World::new().await;
    let mut event = world.from("ann", "m1", "this is me");
    event.attachments = vec![Attachment::own_card("+447700900123")];
    let changes = world.apply(Event::Message(event)).await.unwrap();
    let id = message_of(&changes);
    // The module has a `message` of its own.
    let (app, scope): (&dyn ContactChannels, _) = (&world.app, world.scope);
    let mut conn = world.conn().await;
    let found = app.message(&mut conn, scope, id).await.unwrap().unwrap();
    assert_eq!(found.text.as_deref(), Some("this is me"));
    assert_eq!(found.own_phones, ["+447700900123"]);
    assert!(found.identity_since.unwrap() > ago(60));
    let conversation = world.conversation(found.conversation).await;
    assert_eq!(found.contact, conversation.contact_id);
    let elsewhere = ScopeId::from_uuid(new_id());
    let foreign = app.message(&mut conn, elsewhere, id).await.unwrap();
    assert!(foreign.is_none());
    world
        .exec("UPDATE conversations.messages SET deleted_at = now()")
        .await;
    assert!(app.message(&mut conn, scope, id).await.unwrap().is_none());
}

#[tokio::test]
async fn a_split_takes_the_rows_of_an_identity() {
    let world = World::new().await;
    let (ann, eve) = (contact(&world, "ann").await, contact(&world, "eve").await);
    let scope = world.scope;
    for (id, parent, author) in [
        ("c1", None, Some("ann")),
        ("c2", Some("c1"), None),
        ("c3", Some("c1"), Some("eve")),
    ] {
        let account = AccountRef::Id(world.account);
        let mut event = CommentEvent::new(account, id, Post::new("p"), "x", ago(5));
        event.parent = parent.map(str::to_owned);
        event.author = author.map(Participant::new);
        world.apply(Event::Comment(event)).await.unwrap();
    }
    let mut conn = world.conn().await;
    let identity = world.app.identities(&mut conn, scope, ann).await.unwrap()[0].id;
    let to = new_id();
    let foreign = new_id();
    let split = SplitMove {
        identity,
        from: ann,
        to,
        conversations: &[foreign],
    };
    let moved = world.app.split(&mut conn, scope, &split).await.unwrap();
    assert!(moved.is_none());
    let split = SplitMove {
        conversations: &[],
        ..split
    };
    let moved = world.app.split(&mut conn, scope, &split).await.unwrap();
    let moved = moved.unwrap();
    assert_eq!((moved.conversations.len(), moved.comments.len()), (1, 2));
    for (contact, comments) in [(ann, 0), (to, 2), (eve, 1)] {
        let theirs = format!("conversations.comments WHERE contact_id = '{contact}'");
        assert_eq!(world.count(&theirs).await, comments);
    }
    let last = world.app.last_activity(&mut conn, scope, to).await.unwrap();
    assert!(last.is_some());
    let last = world.app.last_activity(&mut conn, scope, ann).await;
    assert_eq!(last.unwrap(), None);
    world.app.forget(&mut conn, scope, to).await.unwrap();
    assert_eq!(world.count("conversations.identities").await, 1);
}

/// Everything that belongs to a contact follows it.
#[tokio::test]
async fn all_tables_with_a_contact_follow() {
    let world = World::new().await;
    let (ann, bob) = (contact(&world, "ann").await, new_id());
    let mut conn = world.conn().await;
    for follower in world.app.followers() {
        let moved = follower.move_all(&mut conn, world.scope, ann, bob).await;
        moved.unwrap();
    }
    let tables: Vec<String> = kit_db::sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.columns
          WHERE table_schema = 'conversations' AND column_name = 'contact_id'",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    assert!(tables.len() >= 3);
    for table in tables {
        let left = format!("conversations.{table} WHERE contact_id = '{ann}'");
        assert_eq!(world.count(&left).await, 0, "{table}");
    }
}
