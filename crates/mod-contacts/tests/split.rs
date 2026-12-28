//! An identity turns out to be somebody else.

mod common;

use common::{BY, World, ago, named, refusal, with_phone};
use kit_db::{Uuid, new_id};
use mod_contacts::{ContactPatch, EventKind, MergeOptions, SplitOptions};
use mod_conversations::{AccountRef, Arrival, CommentEvent, Event, Participant, Post};
use ports::contacts::FollowTable;
use serde_json::json;

/// Ann, with an identity in the chat and a number.
async fn ann_with_a_number(world: &World) -> Uuid {
    let ann = world.writes("ann").await;
    world
        .change(ann, &with_phone("Ann", "+98 912 000 1122"))
        .await;
    world.arrives(world.by_number("989120001122")).await;
    assert_eq!(world.contact_of("989120001122").await, ann);
    ann
}

async fn comment(world: &World, id: &str, parent: Option<&str>, who: Option<&str>) {
    let account = AccountRef::Id(world.chat);
    let mut event = CommentEvent::new(account, id, Post::new("post"), "nice", ago(1));
    event.parent = parent.map(str::to_owned);
    event.author = who.map(Participant::new);
    let mut tx = world.pool().begin().await.unwrap();
    let told = Arrival::Told(ago(0));
    let event = Event::Comment(event);
    let done = world.inbox.apply(&mut tx, world.scope, &event, told).await;
    done.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn an_identity_gets_a_contact_of_its_own() {
    let world = World::new().await;
    let ann = ann_with_a_number(&world).await;
    let extra = json!({"company": "A", "assistant": "off"});
    let patch = ContactPatch {
        extra: extra.as_object().unwrap().clone(),
        ..ContactPatch::default()
    };
    world.change(ann, &patch).await;
    world
        .exec("UPDATE conversations.identities SET display_name = ' Someone ' WHERE external_id = '989120001122'")
        .await;
    let identity = world.identity_of("989120001122").await;
    let split = world
        .try_split(ann, identity, &SplitOptions::default())
        .await
        .unwrap();
    assert!(split.created && split.phone_moved);
    let new = &split.contact;
    assert_eq!(new.display_name, "Someone");
    assert_eq!(new.phone.as_deref(), Some("+98 912 000 1122"));
    assert_eq!(new.extra.get("company"), None);
    assert_eq!(new.extra["assistant"], "off", "as strict as before");
    assert_eq!(split.from.phone, None);
    assert!(new.last_activity_at.is_some());
    assert_eq!(
        split.conversations,
        [world.conversation_of("989120001122").await]
    );
    assert_eq!(world.contact_of("989120001122").await, new.id);
    assert_eq!(world.contact_of("ann").await, ann);

    let mut conn = world.conn().await;
    let history = world
        .app
        .history(&mut conn, world.scope, new.id, None, 10)
        .await
        .unwrap()
        .items;
    assert_eq!(history[0].kind, EventKind::IdentitySplit);
    assert_eq!(history[0].id, split.event);
    assert_eq!(history[0].other, Some((ann, "Ann".to_owned())));
    assert_eq!(history[0].identity_ids, [identity]);
    assert!(!history[0].undoable);
}

#[tokio::test]
async fn an_identity_moves_to_another_contact() {
    let world = World::new().await;
    let ann = ann_with_a_number(&world).await;
    let bob = world.named("Bob").await;
    let identity = world.identity_of("ann").await;
    let to_bob = SplitOptions {
        into: Some(bob),
        ..SplitOptions::default()
    };
    comment(&world, "c1", None, Some("ann")).await;
    comment(&world, "c2", Some("c1"), None).await;
    let split = world.try_split(ann, identity, &to_bob).await.unwrap();
    assert!(!split.created && !split.phone_moved);
    assert_eq!(split.contact.id, bob);
    assert_eq!(split.contact.phone, None, "the number is not of the chat");
    assert_eq!(split.comments.len(), 2, "with our answer");
    assert_eq!(
        world
            .count(&format!(
                "conversations.comments WHERE contact_id = '{bob}'"
            ))
            .await,
        2
    );
    let kind = format!(
        "contacts.events WHERE id = '{}' AND kind = 'identity_moved' AND contact_id = '{bob}'",
        split.event
    );
    assert_eq!(world.count(&kind).await, 1);
    assert!(split.contact.last_activity_at.is_some());
}

#[tokio::test]
async fn a_phone_number_moves_as_asked() {
    let world = World::new().await;
    let ann = ann_with_a_number(&world).await;
    let bob = world.make(&with_phone("Bob", "+98 912 999 9999")).await;
    let same = world.make(&with_phone("Same", "0098 912 000 1122")).await;
    let identity = world.identity_of("989120001122").await;
    let into = |into, move_phone| SplitOptions {
        into: Some(into),
        move_phone,
        ..SplitOptions::default()
    };
    let conflict = world.try_split(ann, identity, &into(bob, None)).await;
    assert_eq!(refusal(conflict), "phone_conflict");
    let stays = world
        .try_split(ann, identity, &into(bob, Some(false)))
        .await;
    let stays = stays.unwrap();
    assert!(!stays.phone_moved);
    assert_eq!(stays.from.phone.as_deref(), Some("+98 912 000 1122"));
    // And from there on: Bob keeps his number, for it is not that of the identity.
    let other = world.writes("other").await;
    world.merge(other, bob).await;
    let moved = world.try_split(bob, identity, &into(same, None)).await;
    assert!(!moved.unwrap().phone_moved);
    world.merge(same, ann).await;
    let asked = SplitOptions {
        move_phone: Some(true),
        ..SplitOptions::default()
    };
    let chat = world.identity_of("ann").await;
    let split = world.try_split(ann, chat, &asked).await.unwrap();
    assert!(split.phone_moved);
    assert_eq!(split.from.phone, None);
}

#[tokio::test]
async fn rows_that_came_over_the_identity_go_along() {
    let mut world = World::new().await;
    world
        .exec("CREATE TABLE shop.carts (id uuid PRIMARY KEY, scope_id uuid, contact_id uuid, via uuid)")
        .await;
    let carts = FollowTable::new("carts", "shop.carts").identity("via");
    world.app = world.app.clone().follower(carts.shared());
    let (ann, bob) = (world.writes("ann").await, world.writes("bob").await);
    world.merge(bob, ann).await;
    let (her, his) = (
        world.identity_of("ann").await,
        world.identity_of("bob").await,
    );
    let mut carts = Vec::new();
    for via in [her, his] {
        let id = new_id();
        let scope = world.scope.as_uuid();
        world
            .exec(&format!(
                "INSERT INTO shop.carts VALUES ('{id}', '{scope}', '{ann}', '{via}')"
            ))
            .await;
        carts.push(id);
    }
    let split = world.try_split(ann, his, &SplitOptions::default()).await;
    let split = split.unwrap();
    assert_eq!(split.followed["carts"], carts[1..]);
    assert_eq!(split.followed.len(), 1, "the channels moved theirs");
    assert_eq!(world.owner("shop.carts", carts[1]).await, split.contact.id);
    assert_eq!(world.owner("shop.carts", carts[0]).await, ann);
}

#[tokio::test]
async fn a_split_is_refused() {
    let world = World::new().await;
    let ann = ann_with_a_number(&world).await;
    let bob = world.writes("bob").await;
    let (hers, his) = (
        world.identity_of("ann").await,
        world.identity_of("bob").await,
    );
    let refused = async |contact, identity, options: &SplitOptions| {
        refusal(world.try_split(contact, identity, options).await)
    };
    let new = SplitOptions::default();
    let into = |into| SplitOptions {
        into: Some(into),
        ..SplitOptions::default()
    };
    let with = |conversations| SplitOptions {
        conversations,
        ..SplitOptions::default()
    };
    assert_eq!(refused(ann, hers, &into(ann)).await, "same_contact");
    assert_eq!(refused(ann, his, &new).await, "identity_not_found");
    assert_eq!(refused(ann, new_id(), &new).await, "identity_not_found");
    assert_eq!(refused(bob, his, &new).await, "last_identity");
    assert_eq!(
        refused(ann, hers, &into(new_id())).await,
        "contact_not_found"
    );
    let of_bob = vec![world.conversation_of("bob").await];
    assert_eq!(
        refused(ann, hers, &with(of_bob)).await,
        "conversation_not_eligible"
    );
    world
        .tx(async |conn| {
            let code = Some("is_staff");
            world.app.protect(conn, world.scope, bob, code).await
        })
        .await
        .unwrap();
    assert_eq!(refused(ann, hers, &into(bob)).await, "is_staff");
    assert_eq!(world.contact_of("ann").await, ann);
    assert_eq!(world.count("contacts.contacts").await, 2, "none was made");
}

/// A conversation of which nobody noted the identity goes along when it is picked.
#[tokio::test]
async fn a_picked_conversation_goes_along() {
    let world = World::new().await;
    let ann = ann_with_a_number(&world).await;
    let scope = world.scope.as_uuid();
    let (old, account) = (new_id(), world.chat);
    world
        .exec(&format!(
            "INSERT INTO conversations.conversations (id, scope_id, account_id, external_id, contact_id)
             VALUES ('{old}', '{scope}', '{account}', 'old', '{ann}')"
        ))
        .await;
    let options = SplitOptions {
        conversations: vec![old, old],
        ..SplitOptions::default()
    };
    let identity = world.identity_of("ann").await;
    let split = world.try_split(ann, identity, &options).await.unwrap();
    assert_eq!(split.conversations.len(), 2);
    assert!(split.conversations.contains(&old));
    assert_eq!(split.contact.display_name, "ann", "all that is known");
}

/// Undoing a merge after a split leaves the identity where the split put it.
#[tokio::test]
async fn a_split_between_merge_and_undo() {
    let world = World::new().await;
    let (ann, bob) = (world.writes("ann").await, world.writes("bob").await);
    let merged = world.merge(ann, bob).await;
    let identity = world.identity_of("ann").await;
    let split = world
        .try_split(bob, identity, &SplitOptions::default())
        .await
        .unwrap();
    let undone = world.try_undo(merged.event).await.unwrap();
    assert_eq!(undone.skipped["identities"], [identity]);
    assert_eq!(undone.skipped["conversations"], split.conversations);
    assert_eq!(world.contact_of("ann").await, split.contact.id);
    assert!(world.is_there(ann).await);
}

/// The message that arrives while the identity is moved belongs to its new contact.
#[tokio::test]
async fn a_message_during_a_split() {
    let world = World::new().await;
    let ann = ann_with_a_number(&world).await;
    let identity = world.identity_of("ann").await;
    let mut tx = world.pool().begin().await.unwrap();
    let options = SplitOptions::default();
    let split = world
        .app
        .split(&mut tx, world.scope, ann, identity, &options, BY)
        .await
        .unwrap();
    let mut message = world.message(world.chat, "ann", "hello");
    message.conversation = "another".to_owned();
    let commit = async {
        world.test.wait_for_locks(1).await;
        tx.commit().await.unwrap();
    };
    tokio::join!(world.arrives(message), commit);
    let another = world.conversation_of("another").await;
    let owner = world.owner("conversations.conversations", another).await;
    assert_eq!(owner, split.contact.id);
}

#[tokio::test]
async fn a_merge_back_and_the_last_activity() {
    let world = World::new().await;
    let ann = ann_with_a_number(&world).await;
    world
        .exec(
            "UPDATE conversations.conversations SET last_message_at = now() - interval '3 days'
                WHERE external_id = 'ann'",
        )
        .await;
    let identity = world.identity_of("989120001122").await;
    let split = world
        .try_split(ann, identity, &SplitOptions::default())
        .await
        .unwrap();
    assert!(split.from.last_activity_at.unwrap() < ago(60));
    assert!(split.contact.last_activity_at.unwrap() > ago(60));
    let merged = world.merge(split.contact.id, ann).await;
    assert_eq!(merged.contact.phone.as_deref(), Some("+98 912 000 1122"));
    assert!(merged.contact.last_activity_at.unwrap() > ago(60));
    world.change(ann, &named("Anna")).await;
    let options = MergeOptions::default();
    let gone = world.try_merge(split.contact.id, ann, &options).await;
    assert_eq!(refusal(gone), "contact_not_found");
}
