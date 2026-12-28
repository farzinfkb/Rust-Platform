//! What several merges into one contact said about others, when they are undone in any order. And what is left when somebody
//! is deleted meanwhile.

mod common;

use common::{BY, LONG, PERSON, World, with_phone};
use kit_db::{Uuid, sqlx};
use mod_contacts::MergeOptions;
use mod_contacts::core::{Reason, Strength};
use ports::account::AccountDataPort;

/// The suggestion about two contacts: what became of it, and whose words it has.
async fn said(world: &World, one: Uuid, other: Uuid) -> Option<(String, String)> {
    sqlx::query_as(
        "SELECT status, COALESCE(reasons -> 0 ->> 'note', '') FROM contacts.suggestions
          WHERE contact_a_id = LEAST($1, $2) AND contact_b_id = GREATEST($1, $2)",
    )
    .bind(one)
    .bind(other)
    .fetch_optional(world.pool())
    .await
    .unwrap()
}

async fn hint(world: &World, one: Uuid, other: Uuid, words: &str, dismissed: bool) {
    let hint = world.tx(async |conn| {
        let app = &world.app;
        app.hint(conn, world.scope, (one, other), PERSON, Some(words))
            .await
    });
    let id = hint.await.unwrap().suggestion.id;
    if dismissed {
        world.dismiss(id).await;
    }
}

/// Ann and Bob become one with Eve, one after the other. Both know something about Joe.
#[tokio::test]
async fn what_another_merge_says_as_well_stays() {
    let world = World::new().await;
    for (ann_is_not, bob_is_not) in [(true, true), (true, false), (false, true), (false, false)] {
        for ann_first in [true, false] {
            let case = format!("{ann_is_not} {bob_is_not} {ann_first}");
            let [ann, bob, eve, joe] = [
                world.named("Ann").await,
                world.named("Bob").await,
                world.named("Eve").await,
                world.named("Joe").await,
            ];
            hint(&world, ann, joe, "of ann", ann_is_not).await;
            hint(&world, bob, joe, "of bob", bob_is_not).await;
            let first = world.merge(ann, eve).await.event;
            let second = world.merge(bob, eve).await.event;
            let status = |no: bool| if no { "dismissed" } else { "open" };
            let both = said(&world, eve, joe).await.unwrap();
            assert_eq!(both.0, status(ann_is_not || bob_is_not), "{case}");

            let (undone, left) = if ann_first {
                (first, second)
            } else {
                (second, first)
            };
            world.try_undo(undone).await.unwrap();
            let expected = if ann_first {
                (status(bob_is_not).to_owned(), "of bob".to_owned())
            } else {
                (status(ann_is_not).to_owned(), "of ann".to_owned())
            };
            assert_eq!(said(&world, eve, joe).await, Some(expected), "{case}");
            world.try_undo(left).await.unwrap();
            assert_eq!(said(&world, eve, joe).await, None, "{case}");
            let ann = said(&world, ann, joe).await.unwrap().0;
            let bob = said(&world, bob, joe).await.unwrap().0;
            assert_eq!([&*ann, &*bob], [status(ann_is_not), status(bob_is_not)]);
        }
    }
}

/// Somebody says something about Eve herself while the words about Ann and Bob hold for her.
#[tokio::test]
async fn what_was_said_since_stays() {
    let world = World::new().await;
    for ann_first in [true, false] {
        let [ann, bob, eve, joe] = [
            world.named("Ann").await,
            world.named("Bob").await,
            world.named("Eve").await,
            world.named("Joe").await,
        ];
        hint(&world, ann, joe, "of ann", false).await;
        hint(&world, bob, joe, "of bob", true).await;
        let first = world.merge(ann, eve).await.event;
        phone_too(&world, eve, joe).await;
        let second = world.merge(bob, eve).await.event;
        assert_eq!(said(&world, eve, joe).await.unwrap().0, "dismissed");
        for event in if ann_first {
            [first, second]
        } else {
            [second, first]
        } {
            world.try_undo(event).await.unwrap();
        }
        let left = said(&world, eve, joe).await;
        assert_eq!(left, Some(("open".into(), "of ann".into())), "{ann_first}");
    }

    // Looked at again, and still two people.
    let [ann, eve, joe] = [
        world.named("Ann").await,
        world.named("Eve").await,
        world.named("Joe").await,
    ];
    hint(&world, ann, joe, "of ann", true).await;
    let event = world.merge(ann, eve).await.event;
    let again = phone_too(&world, eve, joe).await;
    world.dismiss(again).await;
    world.try_undo(event).await.unwrap();
    assert_eq!(said(&world, eve, joe).await.unwrap().0, "dismissed");
}

/// What was known of Ann is outdated when somebody finds out more, so it does not count when Bob goes.
#[tokio::test]
async fn an_old_word_does_not_come_back() {
    let world = World::new().await;
    for (ann_first, known) in [(true, true), (true, false), (false, true), (false, false)] {
        let [ann, bob, eve, joe] = [
            world.named("Ann").await,
            world.named("Bob").await,
            world.named("Eve").await,
            world.named("Joe").await,
        ];
        if known {
            hint(&world, eve, joe, "of eve", false).await;
        }
        hint(&world, ann, joe, "of ann", true).await;
        hint(&world, bob, joe, "of bob", true).await;
        let first = world.merge(ann, eve).await.event;
        phone_too(&world, eve, joe).await;
        let second = world.merge(bob, eve).await.event;
        let mut events = [first, second];
        assert_eq!(said(&world, eve, joe).await.unwrap().0, "dismissed");
        let expected = if ann_first {
            ["dismissed", "open"]
        } else {
            events.reverse();
            ["open", "open"]
        };
        for (event, status) in events.into_iter().zip(expected) {
            world.try_undo(event).await.unwrap();
            let now = said(&world, eve, joe).await.unwrap().0;
            assert_eq!(now, status, "{ann_first} {known}");
        }
    }
}

/// A reason that is stronger than a hint.
async fn phone_too(world: &World, one: Uuid, other: Uuid) -> Uuid {
    let suggested = world.tx(async |conn| {
        let reason = Reason::new("same_phone", common::now()).value("1");
        let app = &world.app;
        app.suggest(conn, world.scope, (one, other), reason, Strength::Strong)
            .await
    });
    suggested.await.unwrap().suggestion.id
}

/// An undo and the deletion of an account wait for the first merge before they hold the second, so they never wait for each
/// other.
#[tokio::test]
async fn the_history_is_locked_in_its_order() {
    let world = World::new().await;
    let [ann, bob, eve, joe] = [
        world.named("Ann").await,
        world.named("Bob").await,
        world.named("Eve").await,
        world.named("Joe").await,
    ];
    hint(&world, ann, joe, "x", true).await;
    hint(&world, bob, joe, "x", true).await;
    let first = world.merge(ann, eve).await.event;
    let second = world.merge(bob, eve).await.event;
    let lock = "SELECT id FROM contacts.events WHERE id = $1 FOR UPDATE NOWAIT";
    for undo in [false, true] {
        let mut tx = world.pool().begin().await.unwrap();
        let held = sqlx::query(lock).bind(first).execute(&mut *tx).await;
        held.unwrap();
        let work = async {
            if undo {
                world.try_undo(second).await.unwrap();
            } else {
                let mut account = world.pool().begin().await.unwrap();
                let done = world.app.anonymise(&mut account, PERSON).await;
                done.unwrap();
                account.commit().await.unwrap();
            }
        };
        let other = async {
            world.test.wait_for_locks(1).await;
            let free = sqlx::query(lock).bind(second).execute(&mut *tx).await;
            free.unwrap();
            tx.commit().await.unwrap();
        };
        tokio::time::timeout(LONG, async { tokio::join!(work, other) })
            .await
            .unwrap();
    }
}

/// What was known of Eve before opens only when nobody says any more that she is not Joe.
#[tokio::test]
async fn what_was_there_opens_with_the_last() {
    let world = World::new().await;
    for ann_first in [true, false] {
        let [ann, bob, eve, joe] = [
            world.named("Ann").await,
            world.named("Bob").await,
            world.named("Eve").await,
            world.named("Joe").await,
        ];
        hint(&world, eve, joe, "of eve", false).await;
        hint(&world, ann, joe, "of ann", true).await;
        hint(&world, bob, joe, "of bob", true).await;
        let mut events = [
            world.merge(ann, eve).await.event,
            world.merge(bob, eve).await.event,
        ];
        if !ann_first {
            events.reverse();
        }
        for status in ["dismissed", "open"] {
            let now = said(&world, eve, joe).await;
            assert_eq!(now, Some(("dismissed".into(), "of eve".into())));
            let event = events[usize::from(status == "open")];
            world.try_undo(event).await.unwrap();
            let now = said(&world, eve, joe).await;
            assert_eq!(now, Some((status.into(), "of eve".into())), "{ann_first}");
        }
    }
}

/// Bob was merged after Ann, so what is kept for his return has her number.
#[tokio::test]
async fn an_undone_merge_keeps_no_values() {
    let world = World::new().await;
    let ann = world.make(&with_phone("Ann", "+98 912 000 0001")).await;
    let (bob, eve) = (world.named("Bob").await, world.named("Eve").await);
    let first = world.merge(ann, eve).await.event;
    let second = world.merge(bob, eve).await.event;
    world.try_undo(second).await.unwrap();
    world.try_undo(first).await.unwrap();
    let delete = world.tx(async |conn| world.app.delete(conn, world.scope, ann).await);
    delete.await.unwrap();
    for table in ["events", "contacts"] {
        let left = format!(
            "contacts.{table} t WHERE t::text LIKE '%9120000001%' OR t::text LIKE '%912 000 0001%'"
        );
        assert_eq!(world.count(&left).await, 0, "{table}");
    }
}

/// A merge that holds the suggestions writes them into the history while somebody who is named there is deleted.
#[tokio::test]
async fn a_deletion_during_a_merge_leaves_nothing() {
    let world = World::new().await;
    let [ann, bob, joe] = [
        world.named("Ann").await,
        world.named("Bob").await,
        world.named("Joe").await,
    ];
    hint(&world, ann, joe, "x", true).await;
    hint(&world, bob, joe, "x", true).await;
    // One that is open names whoever made the hint, and nobody who decided.
    let kim = world.named("Kim").await;
    hint(&world, ann, kim, "x", false).await;
    let options = MergeOptions::default();
    let app = &world.app;
    for account in [true, false] {
        let mut tx = world.pool().begin().await.unwrap();
        let merge = app.merge(&mut tx, world.scope, ann, bob, &options, BY);
        let event = merge.await.unwrap().event;
        let deletion = async {
            if account {
                let mut conn = world.conn().await;
                app.anonymise(&mut conn, PERSON).await.unwrap();
            } else {
                let delete = world.tx(async |conn| app.delete(conn, world.scope, joe).await);
                delete.await.unwrap();
            }
        };
        let commit = async {
            world.test.wait_for_locks(1).await;
            tx.commit().await.unwrap();
        };
        tokio::time::timeout(LONG, async { tokio::join!(deletion, commit) })
            .await
            .unwrap();
        let gone = if account { PERSON } else { joe };
        for (table, but) in [
            ("events", "t.actor_user_id IS NULL AND"),
            ("suggestions", ""),
        ] {
            let left = format!("contacts.{table} t WHERE {but} t::text LIKE '%{gone}%'");
            assert_eq!(world.count(&left).await, 0, "{table} {account}");
        }
        world.try_undo(event).await.unwrap();
    }
}
