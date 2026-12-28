//! Two contacts become one, and two again.

mod common;

use std::collections::BTreeMap;

use chrono::TimeDelta;
use common::{BY, LONG, PERSON, World, ago, named, now, refusal, with_phone};
use kit_db::{Uuid, new_id, sqlx};
use mod_contacts::core::{EmailSource, Pick, SuggestionStatus};
use mod_contacts::{Actor, ContactPatch, Contacts, EventKind, MergeOptions};
use serde_json::json;

async fn tag(world: &World, name: &str, contacts: &[Uuid]) -> Uuid {
    world
        .tx(async |conn| {
            let made = world.app.create_tag(conn, world.scope, name, "red").await;
            let tag = made?.id;
            for contact in contacts {
                world.app.add_tag(conn, world.scope, *contact, tag).await?;
            }
            Ok(tag)
        })
        .await
        .unwrap()
}

async fn tags(world: &World, contact: Uuid) -> Vec<String> {
    let mut conn = world.conn().await;
    let tags = world.app.tags_of(&mut conn, world.scope, &[contact]).await;
    tags.unwrap().into_iter().map(|tag| tag.tag.name).collect()
}

async fn note(world: &World, contact: Uuid) -> Uuid {
    let note = world
        .tx(async |conn| {
            world
                .app
                .add_note(conn, world.scope, contact, Some(PERSON), "x")
                .await
        })
        .await;
    note.unwrap().id
}

fn ids(map: &BTreeMap<String, Vec<Uuid>>) -> BTreeMap<&str, usize> {
    let counts = map.iter().map(|(name, ids)| (name.as_str(), ids.len()));
    counts.filter(|(_, count)| *count > 0).collect()
}

#[tokio::test]
async fn everything_moves_and_comes_back() {
    let world = World::new().await;
    let (ann, bob) = (world.writes("ann").await, world.writes("bob").await);
    let patch = ContactPatch {
        phone: Some(Some("+98 912 000 1122".to_owned())),
        email: Some(Some(("ann@example.com".to_owned(), EmailSource::Ai))),
        extra: json!({"company": "A", "assistant": "off"})
            .as_object()
            .unwrap()
            .clone(),
        ..named("Ann")
    };
    let before = world.change(ann, &patch).await;
    let extra = json!({"company": "B", "assistant": "free"});
    let patch = ContactPatch {
        extra: extra.as_object().unwrap().clone(),
        ..named("Bob")
    };
    world.change(bob, &patch).await;
    let (order, note) = (world.order(ann).await, note(&world, ann).await);
    tag(&world, "both", &[ann, bob]).await;
    tag(&world, "hers", &[ann]).await;

    let mut options = MergeOptions::default();
    options.picks.insert("company".to_owned(), Pick::Source);
    let merged = world.try_merge(ann, bob, &options).await.unwrap();
    assert!(!world.is_there(ann).await);
    let contact = &merged.contact;
    assert_eq!(contact.id, bob);
    assert_eq!(contact.display_name, "Bob");
    assert_eq!(contact.phone, before.phone, "it had none");
    assert_eq!(contact.email_source, Some(EmailSource::Ai));
    assert_eq!(contact.extra["company"], "A", "as picked");
    assert_eq!(contact.extra["assistant"], "off", "the stricter one");
    let moved = [
        ("conversations", 1),
        ("identities", 1),
        ("notes", 1),
        ("orders", 1),
    ];
    assert_eq!(ids(&merged.moved), BTreeMap::from(moved));
    assert_eq!(world.contact_of("ann").await, bob);
    assert_eq!(tags(&world, bob).await, ["both", "hers"]);

    let mut conn = world.conn().await;
    for id in [ann, bob] {
        let history = world.app.history(&mut conn, world.scope, id, None, 10);
        let history = history.await.unwrap().items;
        assert_eq!(history.len(), 1);
        let event = &history[0];
        assert_eq!((event.id, event.kind), (merged.event, EventKind::Merged));
        assert_eq!(event.user_id, Some(PERSON));
        assert_eq!(event.contact_name, "Bob");
        assert_eq!(event.other, Some((ann, "Ann".to_owned())));
        assert_eq!(event.identity_ids.len(), 1);
        assert!(event.undoable);
    }
    drop(conn);

    // Since then, she wrote again: her conversation is known.
    world.arrives(world.by_number("989120001122")).await;
    assert_eq!(world.contact_of("989120001122").await, bob);
    let undone = world.try_undo(merged.event).await.unwrap();
    assert_eq!(undone.contact.fields().phone, before.fields().phone);
    assert_eq!(undone.contact.extra, before.extra);
    assert_eq!(undone.contact.created_at, before.created_at);
    assert_eq!(undone.survivor.phone, None);
    assert_eq!(undone.survivor.email, None);
    assert_eq!(undone.survivor.extra["company"], "B");
    assert_eq!(undone.survivor.extra["assistant"], "free");
    assert_eq!(ids(&undone.moved), BTreeMap::from(moved));
    assert!(undone.skipped.is_empty());
    assert_eq!(world.owner("shop.orders", order).await, ann);
    assert_eq!(world.owner("contacts.notes", note).await, ann);
    assert_eq!(world.contact_of("ann").await, ann);
    assert_eq!(
        world.contact_of("989120001122").await,
        bob,
        "that is not from her identity"
    );
    assert_eq!(tags(&world, ann).await, ["both", "hers"]);
    assert_eq!(tags(&world, bob).await, ["both"]);
    let mut conn = world.conn().await;
    let history = world.app.history(&mut conn, world.scope, ann, None, 10);
    let history = history.await.unwrap().items;
    assert_eq!(history[0].kind, EventKind::MergeUndone);
    assert_eq!((history[0].id, history[0].contact_id), (undone.event, ann));
    assert_eq!(history[1].undone_by_event_id, Some(undone.event));
    assert!(!history[1].undoable);
}

#[tokio::test]
async fn what_changed_since_the_merge_stays() {
    let world = World::new().await;
    let (ann, bob) = (world.writes("ann").await, world.writes("bob").await);
    let carl = world.named("Carl").await;
    let [kept, gone, elsewhere] = [
        world.order(ann).await,
        world.order(ann).await,
        world.order(ann).await,
    ];
    let merged = world.merge(ann, bob).await;
    world.change(bob, &named("Robert")).await;
    world
        .exec(&format!(
            "DELETE FROM shop.orders WHERE id = '{gone}';
             UPDATE shop.orders SET contact_id = '{carl}' WHERE id = '{elsewhere}'"
        ))
        .await;
    let theirs = note(&world, bob).await;
    // A new conversation of the identity that goes back.
    world
        .exec(
            "INSERT INTO conversations.conversations (id, scope_id, account_id, external_id, contact_id, identity_id)
             SELECT gen_random_uuid(), scope_id, account_id, 'second', contact_id, identity_id
               FROM conversations.conversations WHERE external_id = 'ann'"
        )
        .await;
    let undone = world.try_undo(merged.event).await.unwrap();
    assert_eq!(undone.survivor.display_name, "Robert");
    assert_eq!(world.owner("shop.orders", kept).await, ann);
    assert_eq!(world.owner("shop.orders", elsewhere).await, carl);
    let mut skipped = undone.skipped["orders"].clone();
    skipped.sort_unstable();
    let mut expected = [gone, elsewhere];
    expected.sort_unstable();
    assert_eq!(skipped, expected);
    assert_eq!(world.owner("contacts.notes", theirs).await, bob);
    let second = world.conversation_of("second").await;
    assert_eq!(
        world.owner("conversations.conversations", second).await,
        ann
    );
    assert!(undone.moved["conversations"].contains(&second));
    let kept = world
        .count(&format!(
            "contacts.events WHERE id = '{}' AND snapshot = '{{\"skipped\": 2, \"followed\": {{\"conversations\": [\"{second}\"]}}}}'",
            undone.event
        ))
        .await;
    assert_eq!(kept, 1);
}

#[tokio::test]
async fn a_tag_of_another_merge_stays() {
    let world = World::new().await;
    let [ann, eve, bob] = [
        world.named("Ann").await,
        world.named("Eve").await,
        world.named("Bob").await,
    ];
    tag(&world, "shared", &[ann, eve]).await;
    let first = world.merge(ann, bob).await;
    let second = world.merge(eve, bob).await;
    world.try_undo(first.event).await.unwrap();
    assert_eq!(tags(&world, bob).await, ["shared"], "Eve brought it, too");
    world.try_undo(second.event).await.unwrap();
    assert_eq!(tags(&world, eve).await, ["shared"]);
    assert_eq!(tags(&world, bob).await, [""; 0], "nobody brings it now");
}

/// The first of two merges is undone: the second did what it would have done alone.
#[tokio::test]
async fn merges_are_undone_in_any_order() {
    let world = World::new().await;
    let bob = world.named("Bob").await;
    let mut events = Vec::new();
    for number in ["+98 912 000 0001", "+98 912 000 0002"] {
        let patch = ContactPatch {
            extra: json!({"assistant": "off"}).as_object().unwrap().clone(),
            ..with_phone("Ann", number)
        };
        let mut options = MergeOptions::default();
        options.picks.insert("phone".to_owned(), Pick::Source);
        let merged = world.try_merge(world.make(&patch).await, bob, &options);
        events.push(merged.await.unwrap().event);
    }
    let contact = world.try_undo(events[0]).await.unwrap().survivor;
    assert_eq!(contact.phone.as_deref(), Some("+98 912 000 0002"));
    assert_eq!(
        contact.extra["assistant"], "off",
        "the second wants it, too"
    );
    let contact = world.try_undo(events[1]).await.unwrap().survivor;
    assert_eq!(contact.phone, None, "not that of the first");
    assert!(
        contact
            .extra
            .get("assistant")
            .is_none_or(|value| value.is_null())
    );
}

#[tokio::test]
async fn an_undo_has_its_limits() {
    let world = World::new().await;
    let [ann, bob, carl] = [
        world.writes("ann").await,
        world.writes("bob").await,
        world.writes("carl").await,
    ];
    assert_eq!(refusal(world.try_undo(new_id()).await), "event_not_found");
    let first = world.merge(ann, bob).await;
    let second = world.merge(bob, carl).await;
    assert_eq!(refusal(world.try_undo(first.event).await), "survivor_gone");
    let undone = world.try_undo(second.event).await.unwrap();
    assert_eq!(
        refusal(world.try_undo(second.event).await),
        "already_undone"
    );
    assert_eq!(refusal(world.try_undo(undone.event).await), "not_undoable");

    let protect = |code: Option<&'static str>| {
        let world = &world;
        async move {
            world
                .tx(async |conn| world.app.protect(conn, world.scope, bob, code).await)
                .await
                .unwrap();
        }
    };
    protect(Some("is_staff")).await;
    assert_eq!(refusal(world.try_undo(first.event).await), "is_staff");
    protect(None).await;

    let old = format!(
        "UPDATE contacts.events SET created_at = now() - interval '180 days' WHERE id = '{}'",
        first.event
    );
    world.exec(&old).await;
    assert_eq!(
        refusal(world.try_undo(first.event).await),
        "snapshot_expired"
    );
    let pruned = world.app.prune_snapshots(world.pool(), 10).await.unwrap();
    assert_eq!(pruned, 1);
    let pruned = world.app.prune_snapshots(world.pool(), 10).await.unwrap();
    assert_eq!(pruned, 0);
    assert_eq!(
        refusal(world.try_undo(first.event).await),
        "snapshot_expired"
    );
    let left = "contacts.events WHERE kind = 'merged' AND snapshot IS NULL AND undone_at IS NULL";
    assert_eq!(world.count(left).await, 1);
}

#[tokio::test]
async fn a_merge_is_refused() {
    let world = World::new().await;
    let [ann, bob, carl] = [
        world.named("Ann").await,
        world.named("Bob").await,
        world.named("Carl").await,
    ];
    let options = MergeOptions::default();
    let refused = async |source, into, options: &MergeOptions| {
        refusal(world.try_merge(source, into, options).await)
    };
    assert_eq!(refused(ann, ann, &options).await, "same_contact");
    assert_eq!(refused(ann, new_id(), &options).await, "contact_not_found");
    assert_eq!(refused(new_id(), ann, &options).await, "contact_not_found");
    let with = |suggestion| MergeOptions {
        suggestion: Some(suggestion),
        ..MergeOptions::default()
    };
    let missing = refused(ann, bob, &with(new_id())).await;
    assert_eq!(missing, "suggestion_not_found");
    let other = world.hint(ann, carl).await.suggestion.id;
    assert_eq!(refused(ann, bob, &with(other)).await, "suggestion_mismatch");
    let mut unknown = MergeOptions::default();
    unknown.picks.insert("nothing".to_owned(), Pick::Source);
    assert_eq!(refused(ann, bob, &unknown).await, "merge_choice_invalid");
    world
        .tx(async |conn| {
            let code = Some("is_staff");
            world.app.protect(conn, world.scope, bob, code).await
        })
        .await
        .unwrap();
    assert_eq!(refused(ann, bob, &options).await, "is_staff");
    assert_eq!(refused(bob, ann, &options).await, "is_staff");
    let hint = world.tx(async |conn| {
        let (app, both) = (&world.app, (ann, bob));
        app.hint(conn, world.scope, both, PERSON, None).await
    });
    assert_eq!(refusal(hint.await), "is_staff", "nobody could accept it");

    let elsewhere = kit_tenant::ScopeId::from_uuid(new_id());
    let merge = world.tx(async |conn| {
        let app = &world.app;
        app.merge(conn, elsewhere, ann, carl, &options, BY).await
    });
    assert_eq!(refusal(merge.await), "contact_not_found");
    assert_eq!(world.count("contacts.events").await, 0);
}

#[tokio::test]
async fn an_accepted_suggestion_comes_back_dismissed() {
    let world = World::new().await;
    let (ann, bob) = (world.named("Ann").await, world.named("Bob").await);
    let suggestion = world.hint(ann, bob).await.suggestion;
    let options = MergeOptions {
        suggestion: Some(suggestion.id),
        ..MergeOptions::default()
    };
    let merged = world.try_merge(bob, ann, &options).await.unwrap();
    assert_eq!(world.count("contacts.suggestions").await, 0);
    world.try_undo(merged.event).await.unwrap();
    assert!(world.open().await.is_empty());
    let again = world.hint(ann, bob).await;
    assert_eq!(again.outcome, None, "known, and looked at");
    let now = again.suggestion;
    assert_eq!(
        (now.id, now.status),
        (suggestion.id, SuggestionStatus::Dismissed)
    );
    assert_eq!(now.reasons, suggestion.reasons);
    assert_eq!(now.decided_by, Some(PERSON));
}

/// Whoever may be Ann may be Bob after they became one.
#[tokio::test]
async fn open_suggestions_go_along() {
    let world = World::new().await;
    let [ann, bob, eve, joe] = [
        world.named("Ann").await,
        world.named("Bob").await,
        world.named("Eve").await,
        world.named("Joe").await,
    ];
    let both = world.hint(ann, bob).await.suggestion.id;
    let with_eve = world.hint(ann, eve).await.suggestion.id;
    let with_joe = world.hint(ann, joe).await.suggestion.id;
    let merged = world.merge(ann, bob).await;
    let open = world.open().await;
    assert_eq!(open.len(), 2);
    for one in &open {
        assert!([one.contact_a_id, one.contact_b_id].contains(&bob));
        assert_eq!(one.reasons[0].kind, "operator_hint");
    }
    // Bob is not Joe, says somebody.
    let about_joe = open
        .iter()
        .find(|one| [one.contact_a_id, one.contact_b_id].contains(&joe));
    world.dismiss(about_joe.unwrap().id).await;

    world.try_undo(merged.event).await.unwrap();
    let mut open: Vec<Uuid> = world.open().await.iter().map(|one| one.id).collect();
    open.sort_unstable();
    let mut expected = vec![with_eve, with_joe];
    expected.sort_unstable();
    assert_eq!(open, expected, "as they were");
    let again = world.hint(ann, bob).await;
    assert_eq!(again.outcome, None, "the undo says that they are two");
    assert_eq!(again.suggestion.id, both);
    assert_eq!(world.count("contacts.suggestions").await, 4);
}

/// Whoever is somebody else than Ann is somebody else than Bob after they became one.
#[tokio::test]
async fn different_people_stay_different() {
    let world = World::new().await;
    let [ann, bob, open, new, known] = [
        world.named("Ann").await,
        world.named("Bob").await,
        world.named("Open").await,
        world.named("New").await,
        world.named("Known").await,
    ];
    for other in [open, new, known, bob] {
        let id = world.hint(ann, other).await.suggestion.id;
        assert!(world.dismiss(id).await);
        assert!(!world.dismiss(id).await, "only once");
    }
    let reopened = world.hint(bob, open).await.suggestion.id;
    let kept = world.hint(bob, known).await.suggestion.id;
    world.dismiss(kept).await;
    assert_eq!(world.open().await.len(), 1);

    let merged = world.merge(ann, bob).await;
    assert!(world.open().await.is_empty(), "the open one is decided");
    let about = |contact: Uuid| {
        format!("contacts.suggestions WHERE '{contact}' IN (contact_a_id, contact_b_id)")
    };
    assert_eq!(world.count(&about(bob)).await, 3);
    assert_eq!(world.count("contacts.suggestions").await, 3);

    world.try_undo(merged.event).await.unwrap();
    assert_eq!(world.count(&about(ann)).await, 4);
    assert_eq!(world.count(&about(bob)).await, 3);
    let open: Vec<Uuid> = world.open().await.iter().map(|one| one.id).collect();
    assert_eq!(open, [reopened]);
}

#[tokio::test]
async fn contacts_without_channels() {
    let world = World::new().await;
    let app = Contacts::new(Vec::new());
    let (ann, bob) = (world.named("Ann").await, world.named("Bob").await);
    let note = note(&world, ann).await;
    let merged = world
        .tx(async |conn| {
            let options = MergeOptions::default();
            app.merge(conn, world.scope, ann, bob, &options, Actor::System)
                .await
        })
        .await
        .unwrap();
    assert_eq!(world.owner("contacts.notes", note).await, bob);
    let undone = world
        .tx(async |conn| {
            app.undo_merge(conn, world.scope, merged.event, Actor::System)
                .await
        })
        .await;
    assert_eq!(undone.unwrap().contact.id, ann);
    let split = world.tx(async |conn| {
        let options = mod_contacts::SplitOptions::default();
        app.split(conn, world.scope, ann, new_id(), &options, BY)
            .await
    });
    assert_eq!(refusal(split.await), "identity_not_found");
}

/// What Ann writes while she is merged is stored after the merge, and it is at Bob.
#[tokio::test]
async fn a_message_during_a_merge_lands_at_the_one_that_stays() {
    let world = World::new().await;
    let (ann, bob) = (world.writes("ann").await, world.writes("bob").await);
    let options = MergeOptions::default();
    let mut tx = world.pool().begin().await.unwrap();
    let app = &world.app;
    let merged = app
        .merge(&mut tx, world.scope, ann, bob, &options, BY)
        .await;
    merged.unwrap();
    let mut message = world.message(world.chat, "ann", "are you there?");
    message.conversation = "another".to_owned();
    let waits = world.arrives(message);
    let commit = async {
        world.test.wait_for_locks(1).await;
        tx.commit().await.unwrap();
    };
    tokio::time::timeout(LONG, async { tokio::join!(waits, commit) })
        .await
        .unwrap();
    let another = world.conversation_of("another").await;
    assert_eq!(
        world.owner("conversations.conversations", another).await,
        bob
    );
}

/// A second merge of the same contact waits for the first, and then there is nothing left to merge.
#[tokio::test]
async fn two_merges_of_one_contact() {
    let world = World::new().await;
    let [ann, bob, carl] = [
        world.writes("ann").await,
        world.writes("bob").await,
        world.writes("carl").await,
    ];
    let options = MergeOptions::default();
    let mut tx = world.pool().begin().await.unwrap();
    let app = &world.app;
    let first = app
        .merge(&mut tx, world.scope, ann, bob, &options, BY)
        .await;
    let event = first.unwrap().event;
    let second = world.try_merge(ann, carl, &options);
    let commit = async {
        world.test.wait_for_locks(1).await;
        tx.commit().await.unwrap();
    };
    let (second, ()) = tokio::join!(second, commit);
    assert_eq!(refusal(second), "contact_not_found");

    // The same for two that undo it.
    let mut tx = world.pool().begin().await.unwrap();
    let undone = app.undo_merge(&mut tx, world.scope, event, BY).await;
    undone.unwrap();
    let commit = async {
        world.test.wait_for_locks(1).await;
        tx.commit().await.unwrap();
    };
    let (again, ()) = tokio::join!(world.try_undo(event), commit);
    assert_eq!(refusal(again), "already_undone");
}

/// People write all the time while they are merged, undone and split: no deadlock, and nothing is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merges_and_messages_at_the_same_time() {
    let world = std::sync::Arc::new(World::new().await);
    let (ann, bob) = (world.writes("ann").await, world.writes("bob").await);
    let writers = ["ann", "bob"].map(|who| {
        let world = world.clone();
        tokio::spawn(async move {
            for _ in 0..40 {
                let mut message = world.message(world.chat, who, "again");
                message.sent_at = now();
                world.arrives(message).await;
            }
        })
    });
    let mut merges = 0;
    for (source, into) in [(ann, bob), (bob, ann)].into_iter().cycle().take(20) {
        let merged = world.merge(source, into).await;
        world.try_undo(merged.event).await.unwrap();
        merges += 1;
    }
    for writer in writers {
        tokio::time::timeout(LONG, writer).await.unwrap().unwrap();
    }
    assert_eq!(merges, 20);
    assert_eq!(world.contact_of("ann").await, ann);
    assert_eq!(world.contact_of("bob").await, bob);
    assert_eq!(world.count("conversations.messages").await, 82);
    let astray =
        "conversations.conversations c JOIN conversations.identities i ON i.id = c.identity_id
                   WHERE i.contact_id <> c.contact_id";
    assert_eq!(world.count(astray).await, 0);
}

/// An identity joins the contact after the merge has read whose senders it must hold.
#[tokio::test]
async fn an_identity_that_joins_during_a_merge_is_noticed() {
    let world = World::new().await;
    let ann = world.make(&with_phone("Ann", "+98 912 000 1122")).await;
    let bob = world.named("Bob").await;
    let mut tx = world.pool().begin().await.unwrap();
    let hi = mod_conversations::Event::Message(world.by_number("989120001122"));
    let told = mod_conversations::Arrival::Told(now());
    let applied = world.inbox.apply(&mut tx, world.scope, &hi, told).await;
    applied.unwrap();
    let options = MergeOptions::default();
    let merge = world.try_merge(ann, bob, &options);
    let commit = async {
        world.test.wait_for_locks(1).await;
        tx.commit().await.unwrap();
    };
    let (merged, ()) = tokio::join!(merge, commit);
    assert_eq!(refusal(merged), "contact_changed");
    world.try_merge(ann, bob, &options).await.unwrap();
    assert_eq!(world.contact_of("989120001122").await, bob);
}

/// The rows of an earlier release, as they are stored.
#[tokio::test]
async fn a_stored_snapshot_can_be_undone() {
    let world = World::new().await;
    let (ann, bob) = (new_id(), world.named("Bob").await);
    let (order, event) = (world.order(bob).await, new_id());
    let snapshot = include_str!("snapshots/merge-v1.json")
        .replace("ORDER", &order.to_string())
        .replace("CREATED", &ago(60).to_rfc3339());
    sqlx::query(
        "INSERT INTO contacts.events (id, scope_id, kind, actor_kind, contact_id, contact_name, other_contact_id,
                                      other_contact_name, snapshot)
         VALUES ($1, $2, 'merged', 'system', $3, 'Bob', $4, 'Ann', $5::text::jsonb)",
    )
    .bind(event)
    .bind(world.scope.as_uuid())
    .bind(bob)
    .bind(ann)
    .bind(snapshot)
    .execute(world.pool())
    .await
    .unwrap();
    let undone = world.try_undo(event).await.unwrap();
    assert_eq!(undone.contact.id, ann);
    assert_eq!(undone.contact.display_name, "Ann");
    assert_eq!(undone.contact.email.as_deref(), Some("ann@example.com"));
    assert!(now() - undone.contact.created_at >= TimeDelta::minutes(59));
    assert_eq!(world.owner("shop.orders", order).await, ann);
    assert_eq!(
        undone.skipped.keys().collect::<Vec<_>>(),
        ["a table that is gone"]
    );
}
