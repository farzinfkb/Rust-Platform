//! Who may be the same person.

mod common;

use common::{BY, LONG, PERSON, World, ago, named, now, refusal, with_phone};
use kit_db::{Uuid, new_id, sqlx};
use kit_jobs::Worker;
use mod_contacts::core::{EmailSource, Outcome, Reason, Strength};
use mod_contacts::{ContactPatch, MATCH_JOB, Suggested};
use mod_conversations::core::Attachment;
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn with_email(name: &str, email: &str) -> ContactPatch {
    ContactPatch {
        email: Some(Some((email.to_owned(), EmailSource::Team))),
        ..named(name)
    }
}

/// The other contact, the strength and the kinds of the reasons.
fn found(suggested: &[Suggested], about: Uuid) -> Vec<(Uuid, Strength, Vec<&str>)> {
    let mut found: Vec<_> = suggested
        .iter()
        .map(|one| {
            let row = &one.suggestion;
            let other = if row.contact_a_id == about {
                row.contact_b_id
            } else {
                row.contact_a_id
            };
            let kinds = row.reasons.iter().map(|reason| reason.kind.as_str());
            (other, row.strength, kinds.collect())
        })
        .collect();
    found.sort_unstable_by_key(|(id, ..)| *id);
    found
}

#[tokio::test]
async fn what_two_have_in_common() {
    let world = World::new().await;
    let ann = world
        .make(&ContactPatch {
            phone: Some(Some("+98 912 000 1122".to_owned())),
            ..with_email("Ann Smith", "ann@example.com")
        })
        .await;
    let by_phone = world.make(&with_phone("A", "00989120001122")).await;
    let by_email = world.make(&with_email("B", "ANN@example.com")).await;
    let by_name = world.named("ann  SMITH").await;
    let staff = world.make(&with_phone("Staff", "+989120001122")).await;
    world.named("Ann").await;
    world
        .tx(async |conn| {
            let code = Some("is_staff");
            world.app.protect(conn, world.scope, staff, code).await
        })
        .await
        .unwrap();
    let elsewhere = kit_tenant::ScopeId::from_uuid(new_id());
    world
        .tx(async |conn| {
            let same = with_phone("Ann Smith", "+989120001122");
            world.app.create(conn, elsewhere, &same).await
        })
        .await
        .unwrap();

    let suggested = world.matched(ann, None).await;
    let expected = [
        (by_phone, Strength::Strong, vec!["same_phone"]),
        (by_email, Strength::Strong, vec!["same_email"]),
        (by_name, Strength::Weak, vec!["same_name"]),
    ];
    assert_eq!(found(&suggested, ann), expected);
    assert!(
        suggested
            .iter()
            .all(|one| one.outcome == Some(Outcome::Created))
    );
    assert!(world.matched(ann, None).await.is_empty(), "nothing new");
    assert!(
        world.matched(by_phone, None).await.is_empty(),
        "the same pair"
    );
    assert!(world.matched(staff, None).await.is_empty());
    assert!(world.matched(new_id(), None).await.is_empty());

    let mut conn = world.conn().await;
    let counts = world.app.suggestion_counts(&mut conn, world.scope).await;
    let counts = counts.unwrap();
    assert_eq!((counts.strong, counts.medium, counts.weak), (2, 0, 1));
    let of = world.app.suggestions_of(&mut conn, world.scope, ann).await;
    assert_eq!(of.unwrap().len(), 2, "none that is weak");
    let weak = Some(Strength::Weak);
    let list = world
        .app
        .suggestions(&mut conn, world.scope, weak, None, 10);
    assert_eq!(list.await.unwrap().items.len(), 1);
    let all = world.app.suggestions(&mut conn, world.scope, None, None, 2);
    let first = all.await.unwrap();
    let rest = world
        .app
        .suggestions(&mut conn, world.scope, None, first.next.as_ref(), 2)
        .await
        .unwrap();
    assert_eq!((first.items.len(), rest.items.len()), (2, 1));
    assert!(rest.next.is_none());
}

#[tokio::test]
async fn a_name_that_many_have_says_nothing() {
    let world = World::new().await;
    let mut last = Uuid::nil();
    for _ in 0..5 {
        last = world.named("Ann Smith").await;
    }
    assert_eq!(world.matched(last, None).await.len(), 4);
    last = world.named("Ann Smith").await;
    assert!(world.matched(last, None).await.is_empty());
}

#[tokio::test]
async fn one_run_has_its_limits() {
    let world = World::new().await;
    let ann = world
        .make(&ContactPatch {
            phone: Some(Some("+98 912 000 1122".to_owned())),
            ..with_email("Ann", "ann@example.com")
        })
        .await;
    for nth in 0..12 {
        let name = format!("P{nth}");
        world.make(&with_phone(&name, "+989120001122")).await;
        world.make(&with_email(&name, "ann@example.com")).await;
    }
    assert_eq!(world.matched(ann, None).await.len(), 20);
}

/// Their id on a channel with numbers is a number of theirs.
#[tokio::test]
async fn numbers_of_a_channel() {
    let world = World::new().await;
    world
        .arrives(world.message(world.phone, "989120001122", "hi"))
        .await;
    let sender = world.contact_of("989120001122").await;
    let ann = world.make(&with_phone("Ann", "+98 912 000 1122")).await;
    for (who, other) in [(sender, ann), (ann, sender)] {
        let suggested = world.matched(who, None).await;
        let expected = [(other, Strength::Strong, vec!["same_phone"])];
        assert_eq!(found(&suggested, who), expected);
        world.exec("DELETE FROM contacts.suggestions").await;
    }
}

#[tokio::test]
async fn what_somebody_writes() {
    let world = World::new().await;
    let called = world.make(&with_phone("Called", "+989120001122")).await;
    let mailed = world.make(&with_email("Mailed", "m@example.com")).await;
    let shared = world.make(&with_phone("Shared", "+989120003344")).await;
    let mut message = world.message(world.chat, "ann", "0912 000 1122 or m@example.com");
    message
        .attachments
        .push(Attachment::own_card("+989120003344"));
    world.arrives(message).await;
    let ann = world.contact_of("ann").await;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM conversations.messages")
        .fetch_one(world.pool())
        .await
        .unwrap();
    let suggested = world.matched(ann, Some(id)).await;
    let expected = [
        (mailed, Strength::Medium, vec!["mentioned"]),
        (shared, Strength::Strong, vec!["shared_contact"]),
    ];
    let local = found(&suggested, ann);
    let local: Vec<_> = local.into_iter().filter(|(id, ..)| *id != called).collect();
    assert_eq!(local, expected);
    let reason = &suggested
        .iter()
        .find(|one| one.suggestion.strength == Strength::Medium)
        .unwrap()
        .suggestion
        .reasons[0];
    assert_eq!(reason.message_id, Some(id));
    assert_eq!(
        reason.conversation_id,
        Some(world.conversation_of("ann").await)
    );
    // The message is of somebody else.
    assert!(world.matched(called, Some(id)).await.is_empty());
}

async fn queued(world: &World) -> i64 {
    let runs = format!("kit_jobs.jobs WHERE kind = '{MATCH_JOB}'");
    world.count(&runs).await
}

#[tokio::test]
async fn changes_and_messages_ask_for_a_run() {
    let world = World::new().await;
    let clear = async || world.exec("DELETE FROM kit_jobs.jobs").await;
    let ann = world.writes("ann").await;
    assert_eq!(queued(&world).await, 1, "a new contact");
    clear().await;
    world.change(ann, &named("Anna")).await;
    world.change(ann, &named("Annabel")).await;
    assert_eq!(queued(&world).await, 1, "one for both");
    clear().await;
    let avatar = ContactPatch {
        avatar_url: Some(None),
        ..ContactPatch::default()
    };
    world.change(ann, &avatar).await;
    assert_eq!(queued(&world).await, 0, "nothing that is compared");

    let after = async |text: &str| {
        let message = world.message(world.chat, "ann", text);
        let external = message.external_id.clone();
        world.arrives(message).await;
        clear().await;
        let id: Uuid =
            sqlx::query_scalar("SELECT id FROM conversations.messages WHERE external_id = $1")
                .bind(external)
                .fetch_one(world.pool())
                .await
                .unwrap();
        world
            .tx(async |conn| world.app.after_message(conn, world.scope, id).await)
            .await
            .unwrap();
        queued(&world).await
    };
    assert_eq!(after("hello").await, 1, "they are new");
    world
        .exec("UPDATE conversations.identities SET created_at = now() - interval '16 minutes'")
        .await;
    assert_eq!(after("hello").await, 0);
    assert_eq!(after("call +989120001122").await, 1);
    clear().await;
    world
        .tx(async |conn| world.app.after_message(conn, world.scope, new_id()).await)
        .await
        .unwrap();
    assert_eq!(queued(&world).await, 0);

    world.named("Bob").await;
    clear().await;
    let mut conn = world.conn().await;
    let last = world.app.match_sweep(&mut conn, None).await.unwrap();
    assert_eq!(queued(&world).await, 2);
    assert_eq!(world.app.match_sweep(&mut conn, last).await.unwrap(), None);
}

#[tokio::test]
async fn a_worker_finds_them() {
    let world = World::new().await;
    world.make(&with_phone("Ann", "+989120001122")).await;
    world.make(&with_phone("Bob", "+989120001122")).await;
    world.exec("UPDATE kit_jobs.jobs SET run_at = now()").await;
    let worker = world.app.register(Worker::new(world.pool().clone()));
    let stop = CancellationToken::new();
    let running = tokio::spawn(worker.run(stop.clone()));
    tokio::time::timeout(LONG, async {
        while world.open().await.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    running.await.unwrap();
    assert_eq!(world.open().await.len(), 1);
    let bad = world.app.run_match(world.pool(), json!({"scope": 1})).await;
    assert!(bad.is_err());
}

#[tokio::test]
async fn a_person_decides() {
    let world = World::new().await;
    let (ann, bob) = (world.named("Ann").await, world.named("Bob").await);
    let hint = async |a, b, note: Option<String>| {
        world
            .tx(async |conn| {
                let app = &world.app;
                app.hint(conn, world.scope, (a, b), PERSON, note.as_deref())
                    .await
            })
            .await
    };
    assert_eq!(refusal(hint(ann, ann, None).await), "same_contact");
    assert_eq!(
        refusal(hint(ann, new_id(), None).await),
        "contact_not_found"
    );
    let long = Some("a".repeat(301));
    assert_eq!(refusal(hint(ann, bob, long).await), "field_invalid");
    let made = hint(bob, ann, Some(" they said so ".to_owned()))
        .await
        .unwrap();
    let row = &made.suggestion;
    assert_eq!((row.contact_a_id, row.contact_b_id), (ann, bob));
    assert_eq!(row.strength, Strength::Medium);
    assert_eq!(row.reasons[0].user_id, Some(PERSON));
    assert_eq!(row.reasons[0].note.as_deref(), Some("they said so"));
    assert!(world.dismiss(row.id).await);

    let suggest = async |kind: &str, strength| {
        let reason = Reason::new(kind, now());
        world
            .tx(async |conn| {
                let app = &world.app;
                app.suggest(conn, world.scope, (ann, bob), reason, strength)
                    .await
            })
            .await
            .unwrap()
    };
    assert_eq!(suggest("weak_one", Strength::Weak).await.outcome, None);
    assert!(world.open().await.is_empty());
    let again = suggest("strong_one", Strength::Strong).await;
    assert_eq!(again.outcome, Some(Outcome::Reopened));
    assert_eq!(again.suggestion.id, row.id);
    assert_eq!(again.suggestion.decided_by, None);
    let more = suggest("one_more", Strength::Weak).await;
    assert_eq!(more.outcome, Some(Outcome::Reinforced));
    let missing = world
        .tx(async |conn| {
            let app = &world.app;
            app.dismiss_suggestion(conn, world.scope, new_id(), BY)
                .await
        })
        .await;
    assert_eq!(refusal(missing), "suggestion_not_found");
}

/// Two find the first reason about the same pair at once.
#[tokio::test]
async fn the_same_pair_at_the_same_time() {
    let world = World::new().await;
    let (ann, bob) = (world.named("Ann").await, world.named("Bob").await);
    let mut tx = world.pool().begin().await.unwrap();
    let reason = Reason::new("first", ago(1));
    let first = world
        .app
        .suggest(&mut tx, world.scope, (ann, bob), reason, Strength::Weak)
        .await
        .unwrap();
    let commit = async {
        world.test.wait_for_locks(1).await;
        tx.commit().await.unwrap();
    };
    let (second, ()) = tokio::join!(world.hint(bob, ann), commit);
    assert_eq!(second.outcome, Some(Outcome::Reinforced));
    assert_eq!(second.suggestion.id, first.suggestion.id);
    assert_eq!(second.suggestion.reasons.len(), 2);
}
