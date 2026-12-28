//! Contacts with their tags and notes, and the people of the team who wrote them.

mod common;

use std::collections::BTreeSet;

use common::{BY, PERSON, World, ago, named, refusal, with_phone};
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use mod_contacts::core::EmailSource;
use mod_contacts::{ContactError, ContactFilter, ContactPatch, MESSAGES, SplitOptions, TABLES};
use ports::account::AccountDataPort;
use ports::contacts::{ContactHint, ContactResolution, ContactsPort};
use serde_json::{Map, Value, json};

fn extra(value: Value) -> ContactPatch {
    ContactPatch {
        extra: value.as_object().unwrap().clone(),
        ..ContactPatch::default()
    }
}

#[tokio::test]
async fn a_contact_is_made_changed_and_deleted() {
    let world = World::new().await;
    let id = world.make(&named(" Ann ")).await;
    let made = world.contact(id).await;
    assert_eq!(made.display_name, "Ann");
    assert_eq!(made.extra, Map::new());
    assert_eq!(format!("{made:?}"), format!("Contact({id})"));

    let patch = ContactPatch {
        phone: Some(Some("0912 000 1122".to_owned())),
        email: Some(Some(("ann@example.com".to_owned(), EmailSource::Team))),
        avatar_url: Some(Some("https://example.com/a.png".to_owned())),
        ..extra(json!({"company": "A"}))
    };
    let changed = world.change(id, &patch).await;
    assert_eq!(changed.display_name, "Ann", "as before");
    assert_eq!(changed.email_source, Some(EmailSource::Team));
    let patch = ContactPatch {
        phone: Some(None),
        email: Some(Some((" ".to_owned(), EmailSource::Ai))),
        ..extra(json!({"company": null}))
    };
    let changed = world.change(id, &patch).await;
    assert_eq!((changed.phone, changed.email), (None, None));
    assert_eq!(changed.email_source, None);
    assert_eq!(changed.extra, Map::new());
    assert!(changed.avatar_url.is_some());

    let (app, scope) = (&world.app, world.scope);
    let delete = async |id| {
        world
            .tx(async |conn| app.delete(conn, scope, id).await)
            .await
    };
    delete(id).await.unwrap();
    assert_eq!(refusal(delete(id).await), "contact_not_found");
    let mut conn = world.conn().await;
    let gone = app.get(&mut conn, scope, id).await;
    assert_eq!(refusal(gone), "contact_not_found");
}

#[tokio::test]
async fn values_that_cannot_be_stored_are_refused() {
    let world = World::new().await;
    let phone = |phone: &str| with_phone("Ann", phone);
    let url = |url: String| ContactPatch {
        avatar_url: Some(Some(url)),
        ..named("Ann")
    };
    let unnamed = ContactPatch::default();
    for (field, patch) in [
        ("display_name", unnamed),
        ("display_name", named(" ")),
        ("display_name", named(&"a".repeat(301))),
        ("display_name", named("a\0b")),
        ("phone", phone(&"1".repeat(101))),
        ("avatar_url", url("é".repeat(3000))),
        (
            "extra",
            ContactPatch {
                display_name: Some("A".into()),
                ..extra(json!({"other": 1}))
            },
        ),
        (
            "extra",
            ContactPatch {
                display_name: Some("A".into()),
                ..extra(json!({"company": ["a\0"]}))
            },
        ),
        (
            "extra",
            ContactPatch {
                display_name: Some("A".into()),
                ..extra(json!({"company": "a".repeat(70_000)}))
            },
        ),
    ] {
        let made = world
            .tx(async |conn| world.app.create(conn, world.scope, &patch).await)
            .await;
        let Err(ContactError::InvalidField(which)) = made else {
            panic!("{field} was taken");
        };
        assert_eq!(which, field);
    }
}

#[tokio::test]
async fn lists_search_and_page() {
    let world = World::new().await;
    let mut all = Vec::new();
    for (name, minutes) in [("Ann علی", 1), ("Bob_100%", 2), ("Carl", 3), ("Dora", 4)] {
        let id = world.named(name).await;
        let at = ago(minutes).to_rfc3339();
        world
            .exec(&format!(
                "UPDATE contacts.contacts SET last_activity_at = '{at}' WHERE id = '{id}'"
            ))
            .await;
        all.push(id);
    }
    let patch = ContactPatch {
        phone: Some(Some("+98 912 000 1122".to_owned())),
        email: Some(Some(("Carl@Example.com".to_owned(), EmailSource::Team))),
        ..ContactPatch::default()
    };
    world.change(all[2], &patch).await;
    let (app, scope) = (&world.app, world.scope);
    let mut conn = world.conn().await;
    let none = ContactFilter::default();
    let first = app.list(&mut conn, scope, &none, None, 3).await.unwrap();
    let ids = |page: &mod_contacts::Page<mod_contacts::Contact>| -> Vec<Uuid> {
        page.items.iter().map(|contact| contact.id).collect()
    };
    assert_eq!(ids(&first), all[..3]);
    let rest = app.list(&mut conn, scope, &none, first.next.as_ref(), 3);
    let rest = rest.await.unwrap();
    assert_eq!(ids(&rest), all[3..]);
    assert!(rest.next.is_none());
    for (search, found) in [
        ("ann", &all[..1]),
        ("علي", &all[..1]),
        ("_100%", &all[1..2]),
        ("0912000", &all[2..3]),
        ("۰۹۱۲", &all[2..3]),
        ("carl@ex", &all[2..3]),
        ("nobody", &[][..]),
        (" ", &all[..]),
    ] {
        let filter = ContactFilter {
            search: Some(search.to_owned()),
            ..ContactFilter::default()
        };
        let page = app.list(&mut conn, scope, &filter, None, 10).await.unwrap();
        assert_eq!(ids(&page), found, "{search}");
    }
    let elsewhere = ScopeId::from_uuid(new_id());
    let page = app.list(&mut conn, elsewhere, &none, None, 10).await;
    assert!(page.unwrap().items.is_empty());
    let page = app.get_many(&mut conn, elsewhere, &all).await;
    assert!(page.unwrap().is_empty());
}

#[tokio::test]
async fn tags_and_notes() {
    let world = World::new().await;
    let (app, scope) = (&world.app, world.scope);
    let ann = world.named("Ann").await;
    let mut conn = world.conn().await;
    let conn = &mut *conn;
    let vip = app.create_tag(conn, scope, " VIP ", "red").await.unwrap();
    assert_eq!(vip.name, "VIP");
    assert_eq!(
        refusal(app.create_tag(conn, scope, "vip", "red").await),
        "name_taken"
    );
    assert_eq!(
        refusal(app.create_tag(conn, scope, "", "red").await),
        "field_invalid"
    );
    let new = app.create_tag(conn, scope, "new", "red").await.unwrap();
    let renamed = app.update_tag(conn, scope, new.id, Some("Vip"), None).await;
    assert_eq!(refusal(renamed), "name_taken");
    let blue = app
        .update_tag(conn, scope, new.id, None, Some("blue"))
        .await
        .unwrap();
    assert_eq!((blue.name.as_str(), blue.color.as_str()), ("new", "blue"));

    assert!(app.add_tag(conn, scope, ann, vip.id).await.unwrap());
    assert!(!app.add_tag(conn, scope, ann, vip.id).await.unwrap());
    let missing = app.add_tag(conn, scope, ann, new_id()).await;
    assert_eq!(refusal(missing), "tag_not_found");
    let missing = app.add_tag(conn, scope, new_id(), vip.id).await;
    assert_eq!(refusal(missing), "contact_not_found");
    let counts: Vec<_> = app.tags(conn, scope).await.unwrap();
    let counts: Vec<_> = counts
        .iter()
        .map(|one| (one.tag.name.as_str(), one.contacts))
        .collect();
    assert_eq!(counts, [("new", 0), ("VIP", 1)]);
    let tagged = ContactFilter {
        tag: Some(vip.id),
        ..ContactFilter::default()
    };
    let page = app.list(conn, scope, &tagged, None, 10).await.unwrap();
    assert_eq!(page.items[0].id, ann);
    assert!(app.remove_tag(conn, scope, ann, vip.id).await.unwrap());
    assert!(!app.remove_tag(conn, scope, ann, vip.id).await.unwrap());
    app.delete_tag(conn, scope, vip.id).await.unwrap();
    let gone = app.delete_tag(conn, scope, vip.id).await;
    assert_eq!(refusal(gone), "tag_not_found");

    let elsewhere = ScopeId::from_uuid(new_id());
    let user = Some(PERSON);
    let first = app.add_note(conn, scope, ann, user, "one").await.unwrap();
    let second = app.add_note(conn, scope, ann, None, "two").await.unwrap();
    let foreign = app.add_note(conn, elsewhere, ann, user, "x").await;
    assert_eq!(refusal(foreign), "contact_not_found");
    let page = app.notes(conn, scope, ann, None, 1).await.unwrap();
    assert_eq!(page.items[0].id, second.id);
    let page = app.notes(conn, scope, ann, page.next.as_ref(), 1).await;
    let page = page.unwrap();
    assert_eq!((page.items[0].id, page.next.is_none()), (first.id, true));
    let found = app.note(conn, scope, first.id).await.unwrap();
    assert_eq!((found.user_id, found.body.as_str()), (user, "one"));
    let foreign = app.delete_note(conn, elsewhere, first.id).await;
    assert_eq!(refusal(foreign), "note_not_found");
    app.delete_note(conn, scope, first.id).await.unwrap();
    assert_eq!(
        refusal(app.note(conn, scope, first.id).await),
        "note_not_found"
    );
}

fn hint(phone: Option<&str>, name: Option<&str>) -> ContactHint {
    let mut hint = ContactHint::new(new_id(), "chat", "u1");
    hint.phone = phone.map(str::to_owned);
    hint.name = name.map(str::to_owned);
    hint
}

#[tokio::test]
async fn a_new_sender_finds_the_contact_with_the_number() {
    let world = World::new().await;
    let staff = world.make(&with_phone("Staff", "+98 912 000 1122")).await;
    let old = world.make(&with_phone("Old", "+98 912 000 1122")).await;
    world.make(&with_phone("Newer", "+989120001122")).await;
    let (app, scope) = (&world.app, world.scope);
    let mut conn = world.conn().await;
    app.protect(&mut conn, scope, staff, Some("is_staff"))
        .await
        .unwrap();
    let bad = app.protect(&mut conn, scope, staff, Some("Not a code"));
    assert_eq!(refusal(bad.await), "field_invalid");
    let known = hint(Some("00989120001122"), None);
    let found = app.resolve_for_identity(&mut conn, scope, &known).await;
    let expected = ContactResolution::Existing {
        contact: old,
        matched_digits: Some("989120001122".to_owned()),
    };
    assert_eq!(found.unwrap(), expected);

    for (hint, name, phone) in [
        (hint(Some("+44 7700 900 123"), Some(" ")), "u1", true),
        (hint(Some("12"), Some("Eve\0")), "Eve", false),
        (hint(None, Some(&"é".repeat(400))), &*"é".repeat(300), false),
    ] {
        let made = app.resolve_for_identity(&mut conn, scope, &hint).await;
        let Ok(ContactResolution::Created(id)) = made else {
            panic!("{made:?}");
        };
        let made = app.get(&mut conn, scope, id).await.unwrap();
        assert_eq!(made.display_name, name);
        assert_eq!(made.phone.is_some(), phone);
    }

    let (early, late) = (ago(9), ago(5));
    for (at, expected) in [(late, late), (early, late)] {
        app.touch_activity(&mut conn, scope, old, at).await.unwrap();
        let is = app.get(&mut conn, scope, old).await.unwrap();
        let is = is.last_activity_at.unwrap();
        assert_eq!(is.timestamp_micros(), expected.timestamp_micros());
    }
}

#[tokio::test]
async fn deletion_leaves_nothing_of_a_contact() {
    let world = World::new().await;
    let [ann, bob, carl] = [
        world.writes("ann").await,
        world.writes("bob").await,
        world.named("Carl").await,
    ];
    world.merge(ann, bob).await;
    let other = world.hint(bob, carl).await.suggestion.id;
    world.dismiss(other).await;
    let eve = world.named("Eve").await;
    let kept = world.merge(eve, carl).await.event;
    world
        .tx(async |conn| {
            let app = &world.app;
            app.add_note(conn, world.scope, bob, None, "x").await?;
            app.merge(conn, world.scope, bob, carl, &Default::default(), BY)
                .await
        })
        .await
        .unwrap();
    world
        .tx(async |conn| world.app.delete(conn, world.scope, carl).await)
        .await
        .unwrap();
    for table in [
        "contacts.contacts",
        "contacts.notes",
        "contacts.suggestions",
        "contacts.events",
        "conversations.identities",
        "conversations.conversations",
        "conversations.messages",
    ] {
        assert_eq!(world.count(table).await, 0, "{table}");
    }
    assert_eq!(refusal(world.try_undo(kept).await), "event_not_found");
}

#[tokio::test]
async fn deletion_leaves_nothing_in_the_history_of_others() {
    let world = World::new().await;
    let [ann, bob, carl, eve] = [
        world.named("Ann").await,
        world.named("Bob").await,
        world.named("Carl").await,
        world.named("Eve").await,
    ];
    for other in [carl, eve] {
        world.hint(ann, other).await;
    }
    let merged = world.merge(ann, bob).await.event;
    let delete = world.tx(async |conn| world.app.delete(conn, world.scope, carl).await);
    delete.await.unwrap();
    for table in ["events", "suggestions"] {
        let left = format!("contacts.{table} t WHERE t::text LIKE '%{carl}%'");
        assert_eq!(world.count(&left).await, 0, "{table}");
    }
    world.try_undo(merged).await.unwrap();
    let open = world.open().await;
    assert_eq!(open.len(), 1);
    assert!([open[0].contact_a_id, open[0].contact_b_id].contains(&eve));
}

#[tokio::test]
async fn an_identity_that_joins_during_a_deletion_is_noticed() {
    let world = World::new().await;
    let ann = world.make(&with_phone("Ann", "+98 912 000 1122")).await;
    let mut tx = world.pool().begin().await.unwrap();
    let hi = mod_conversations::Event::Message(world.by_number("989120001122"));
    let told = mod_conversations::Arrival::Told(common::now());
    let applied = world.inbox.apply(&mut tx, world.scope, &hi, told).await;
    applied.unwrap();
    let delete = async || {
        let deleted = world.tx(async |conn| world.app.delete(conn, world.scope, ann).await);
        deleted.await
    };
    let commit = async {
        world.test.wait_for_locks(1).await;
        tx.commit().await.unwrap();
    };
    let (deleted, ()) = tokio::join!(delete(), commit);
    assert_eq!(refusal(deleted), "contact_changed");
    delete().await.unwrap();
    assert_eq!(world.count("conversations.identities").await, 0);
}

#[tokio::test]
async fn a_contact_with_too_much_can_still_be_changed() {
    let world = World::new().await;
    let with = |key: &str| ContactPatch {
        extra: std::iter::once((key.to_owned(), "x".repeat(40 << 10).into())).collect(),
        ..named("Ann")
    };
    let (one, other) = (
        world.make(&with("company")).await,
        world.make(&with("assistant")).await,
    );
    world.merge(one, other).await;
    let contact = world.change(other, &named("Bob")).await;
    assert_eq!(contact.extra.len(), 2);
    let less = ContactPatch {
        extra: std::iter::once(("company".to_owned(), "y".into())).collect(),
        ..ContactPatch::default()
    };
    world.change(other, &less).await;
    let more = world.tx(async |conn| {
        let app = &world.app;
        app.update(conn, world.scope, other, &with("company")).await
    });
    assert_eq!(refusal(more.await), "field_invalid");
}

#[tokio::test]
async fn an_account_of_the_team_is_forgotten() {
    let world = World::new().await;
    let [ann, bob, carl] = [
        world.writes("ann").await,
        world.writes("bob").await,
        world.named("Carl").await,
    ];
    world
        .tx(async |conn| {
            let app = &world.app;
            app.add_note(conn, world.scope, ann, Some(PERSON), "x")
                .await?;
            app.add_note(conn, world.scope, ann, Some(new_id()), "y")
                .await
        })
        .await
        .unwrap();
    let dismissed = world.hint(ann, bob).await.suggestion.id;
    world.dismiss(dismissed).await;
    world.hint(ann, carl).await;
    let eve = world.named("Eve").await;
    for other in [bob, carl] {
        world.hint(eve, other).await;
    }
    let decided = world.hint(eve, ann).await.suggestion.id;
    world.dismiss(decided).await;
    let merged = world.merge(eve, bob).await.event;
    let mut conn = world.conn().await;
    let sections = world.app.export(&mut conn, PERSON).await.unwrap();
    let keys: Vec<_> = sections.iter().map(|section| section.key).collect();
    assert_eq!(keys, ["contacts_notes", "contacts_decisions"]);
    let text = sections[0].data.to_string();
    assert!(text.contains("\"x\"") && !text.contains("\"y\""), "{text}");
    let text = sections[1].data.to_string();
    assert!(text.contains("suggestion_dismissed"), "{text}");
    assert!(!text.contains("Carl"), "{text}");

    world.app.anonymise(&mut conn, PERSON).await.unwrap();
    let person = PERSON.to_string();
    for table in ["notes", "events", "suggestions"] {
        let left = format!("contacts.{table} t WHERE t::text LIKE '%{person}%'");
        assert_eq!(world.count(&left).await, 0, "{table}");
    }
    assert_eq!(world.count("contacts.notes").await, 2);
    let hints = "contacts.suggestions WHERE reasons -> 0 ->> 'kind' = 'operator_hint'";
    assert_eq!(world.count(hints).await, 3);
    world.try_undo(merged).await.unwrap();
    let left = format!(
        "contacts.suggestions s WHERE s::text LIKE '%{person}%' AND s.id <> (
        SELECT suggestion_id FROM contacts.events WHERE id = '{merged}')"
    );
    assert_eq!(world.count(&left).await, 0, "the undo brings nobody back");
    let sections = world.app.export(&mut conn, PERSON).await.unwrap();
    assert!(!sections[0].data.to_string().contains("\"x\""));
}

/// The registry names every table, and every error has its texts.
#[tokio::test]
async fn nothing_is_forgotten_in_the_lists() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let tables: Vec<String> = kit_db::sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = 'contacts'",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    let named: BTreeSet<&str> = TABLES.iter().map(|entry| entry.table).collect();
    let tables: BTreeSet<&str> = tables.iter().map(String::as_str).collect();
    let own = tables
        .iter()
        .copied()
        .filter(|table| !table.starts_with('_'));
    assert_eq!(own.collect::<BTreeSet<_>>(), named);

    let known: BTreeSet<&str> = MESSAGES.iter().map(|message| message.code).collect();
    use ContactError as E;
    for error in [
        E::ContactNotFound,
        E::TagNotFound,
        E::NoteNotFound,
        E::EventNotFound,
        E::SuggestionNotFound,
        E::IdentityNotFound,
        E::NameTaken,
        E::SameContact,
        E::InvalidChoice("x".to_owned()),
        E::Changed,
        E::SuggestionMismatch,
        E::NotUndoable,
        E::AlreadyUndone,
        E::SnapshotExpired,
        E::SurvivorGone,
        E::LastIdentity,
        E::ConversationNotEligible,
        E::PhoneConflict,
    ] {
        let (status, code) = error.code();
        assert!(known.contains(code), "{code}");
        assert!((400..500).contains(&status), "{code}");
    }
    assert_eq!(known.len(), 18);
}

#[tokio::test]
async fn a_follower_has_a_name_of_its_own() {
    let world = World::new().await;
    let twice = ports::contacts::FollowTable::new("notes", "shop.notes").shared();
    let app = world.app.clone();
    let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| app.follower(twice)));
    assert!(made.is_err());
    let options = SplitOptions::default();
    assert_eq!(options.into, None);
    assert_eq!(world.channels().followers().len(), 3);
}
