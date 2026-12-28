//! What an inbox shows, and what the team changes about a conversation.

mod common;

use common::{World, refusal};
use kit_db::{Batches, Uuid, new_id};
use kit_tenant::ScopeId;
use mod_conversations::core::{ConversationStatus, Cursor, Priority, WindowState};
use mod_conversations::{
    AccountRef, Assignee, Change, CommentEvent, ConversationFilter, ConversationPatch, Event,
    Ordering, Participant, Post, Search,
};
use ports::account::AccountDataPort as _;

/// All conversations of a filter, in pages of `limit`.
async fn all(
    world: &World,
    filter: &ConversationFilter,
    ordering: Ordering,
    limit: u32,
) -> Vec<Uuid> {
    let mut conn = world.conn().await;
    let mut ids = Vec::new();
    let mut cursor: Option<Cursor> = None;
    loop {
        let (app, scope) = (&world.app, world.scope);
        let page =
            app.list_conversations(&mut conn, scope, filter, ordering, cursor.as_ref(), limit);
        let page = page.await.unwrap();
        assert!(page.items.len() <= limit.max(1) as usize);
        ids.extend(page.items.iter().map(|row| row.id));
        // As a client sends it back.
        cursor = page
            .next
            .map(|next| Cursor::decode(&next.encode()).unwrap());
        if cursor.is_none() {
            return ids;
        }
    }
}

/// Many rows of one time, and some that have none: nothing is skipped and nothing comes twice.
#[tokio::test]
async fn pages_have_every_row_once() {
    let world = World::new().await;
    let greeted = world.greeted("ann").await;
    world
        .exec(&format!(
            "INSERT INTO conversations.conversations
                    (id, scope_id, account_id, external_id, contact_id, last_message_at, priority)
             SELECT gen_random_uuid(), '{scope}', '{account}', 'c' || i, gen_random_uuid(),
                    CASE WHEN i % 5 > 0 THEN now() END, (ARRAY['high', 'normal', 'low'])[i % 3 + 1]
               FROM generate_series(1, 500) i;
             INSERT INTO conversations.messages
                    (id, scope_id, conversation_id, direction, author, status, sent_at)
             SELECT gen_random_uuid(), '{scope}', '{greeted}', 'in', 'contact', 'sent', now()
               FROM generate_series(1, 500) i",
            scope = world.scope.as_uuid(),
            account = world.account,
        ))
        .await;
    for (ordering, sql) in [
        (Ordering::Recent, "sort_at DESC, id DESC"),
        (Ordering::Priority, "urgency DESC, sort_at DESC, id DESC"),
    ] {
        let got = all(&world, &ConversationFilter::default(), ordering, 7).await;
        let sql = format!("SELECT id FROM conversations.conversations ORDER BY {sql}");
        let want: Vec<Uuid> = kit_db::sqlx::query_scalar(kit_db::sqlx::AssertSqlSafe(sql))
            .fetch_all(world.pool())
            .await
            .unwrap();
        assert_eq!(got.len(), 501);
        assert_eq!(got, want, "{ordering:?}");
    }

    let mut conn = world.conn().await;
    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let (app, scope) = (&world.app, world.scope);
        let page = app.list_messages(&mut conn, scope, greeted, cursor.as_ref(), 7);
        let page = page.await.unwrap();
        assert!(page.items.is_sorted_by_key(|row| (row.sent_at, row.id)));
        seen.extend(page.items.iter().map(|row| row.id));
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen.len(), 501);
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), 501);
}

#[tokio::test]
async fn filters_narrow_a_list() {
    let world = World::new().await;
    let mut ids = Vec::new();
    for who in ["ann", "bob", "cat", "dan"] {
        ids.push(world.greeted(who).await);
    }
    let [ann, bob, cat, dan] = ids[..] else {
        unreachable!()
    };
    let me = Uuid::from_u128(1);
    let mut conn = world.conn().await;
    let (app, scope) = (&world.app, world.scope);
    for (id, patch) in [
        (
            ann,
            ConversationPatch {
                assignee: Some(Assignee::Person(me)),
                priority: Some(Priority::High),
                ..ConversationPatch::default()
            },
        ),
        (
            bob,
            ConversationPatch {
                status: Some(ConversationStatus::Closed),
                ..ConversationPatch::default()
            },
        ),
    ] {
        let changes = app.update_conversation(&mut conn, scope, id, &patch).await;
        assert_eq!(changes.unwrap(), [Change::ConversationUpdated(id)]);
    }
    let read = app.mark_read(&mut conn, scope, cat, None).await.unwrap();
    assert_eq!(read, [Change::ConversationUpdated(cat)]);
    assert!(
        app.mark_read(&mut conn, scope, cat, None)
            .await
            .unwrap()
            .is_empty()
    );
    let special = world.from("dan", "2", "50% off_er");
    world.apply(Event::Message(special)).await.unwrap();
    let contact = world.conversation(cat).await.contact_id;

    let any = ConversationFilter::default;
    let search = |text: &str, contacts: &[Uuid]| ConversationFilter {
        search: Some(Search {
            text: text.to_owned(),
            contacts: contacts.to_vec(),
        }),
        ..any()
    };
    for (filter, mut want) in [
        (any(), vec![ann, bob, cat, dan]),
        (
            ConversationFilter {
                statuses: vec![ConversationStatus::Open],
                ..any()
            },
            vec![ann, cat, dan],
        ),
        (
            ConversationFilter {
                assigned: vec![Assignee::Person(me)],
                ..any()
            },
            vec![ann],
        ),
        (
            ConversationFilter {
                assigned: vec![Assignee::Nobody],
                ..any()
            },
            vec![bob, cat, dan],
        ),
        (
            ConversationFilter {
                assigned: vec![Assignee::Nobody, Assignee::Person(me)],
                ..any()
            },
            vec![ann, bob, cat, dan],
        ),
        (
            ConversationFilter {
                priorities: vec![Priority::High],
                ..any()
            },
            vec![ann],
        ),
        (
            ConversationFilter {
                unread: true,
                with_messages: true,
                ..any()
            },
            vec![ann, bob, dan],
        ),
        (
            ConversationFilter {
                contact: Some(contact),
                ..any()
            },
            vec![cat],
        ),
        (
            ConversationFilter {
                contact: Some(contact),
                except: Some(cat),
                ..any()
            },
            vec![],
        ),
        (
            ConversationFilter {
                channels: vec!["mail".to_owned()],
                ..any()
            },
            vec![],
        ),
        (search("0% OFF", &[]), vec![dan]),
        (search("0_ off", &[]), vec![]),
        (search("\0off", &[contact]), vec![cat, dan]),
        (search("  ", &[contact]), vec![ann, bob, cat, dan]),
    ] {
        let mut got = all(&world, &filter, Ordering::Recent, 3).await;
        got.sort_unstable();
        want.sort_unstable();
        assert_eq!(got, want, "{filter:?}");
    }
    let first = all(&world, &any(), Ordering::Priority, 100).await[0];
    assert_eq!(first, ann);

    let nobody = ConversationPatch {
        assignee: Some(Assignee::Nobody),
        ..ConversationPatch::default()
    };
    app.update_conversation(&mut conn, scope, ann, &nobody)
        .await
        .unwrap();
    let row = world.conversation(ann).await;
    assert_eq!((row.assigned_to, row.priority), (None, Priority::High));
    assert_eq!(app.window(&row).state, WindowState::Open);
}

#[tokio::test]
async fn others_find_nothing() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let message = world.send(id, "hello").await;
    let mut conn = world.conn().await;
    let (app, other) = (&world.app, ScopeId::from_uuid(new_id()));
    let new = common::write("x", "k");
    let patch = ConversationPatch::default();
    for got in [
        refusal(app.conversation(&mut conn, other, id).await),
        refusal(app.update_conversation(&mut conn, other, id, &patch).await),
        refusal(app.send(&mut conn, other, id, &new).await),
        refusal(app.refresh_window(world.pool(), other, id).await),
    ] {
        assert_eq!(got, "conversation_not_found");
    }
    for got in [
        refusal(app.message(&mut conn, other, message).await),
        refusal(app.retry(&mut conn, other, message).await),
        refusal(app.edit(&mut conn, other, message, "x").await),
        refusal(app.delete(&mut conn, other, message).await),
    ] {
        assert_eq!(got, "message_not_found");
    }
    assert!(
        app.mark_read(&mut conn, other, id, None)
            .await
            .unwrap()
            .is_empty()
    );
    let page = app.list_messages(&mut conn, other, id, None, 10).await;
    assert!(page.unwrap().items.is_empty());
}

#[tokio::test]
async fn people_can_go() {
    let world = World::new().await;
    let ann = world.greeted("ann").await;
    let bob = world.greeted("bob").await;
    let me = Uuid::from_u128(1);
    let mine = world.send(ann, "from me").await;
    let mut conn = world.conn().await;
    let (app, scope) = (&world.app, world.scope);
    let patch = ConversationPatch {
        assignee: Some(Assignee::Person(me)),
        ..ConversationPatch::default()
    };
    app.update_conversation(&mut conn, scope, ann, &patch)
        .await
        .unwrap();
    let sections = app.export(&mut conn, me).await.unwrap();
    assert_eq!(sections[0].key, "conversations_messages");
    let told = sections[0].data.to_string();
    assert!(
        told.contains("from me") && !told.contains("\"hi\""),
        "{told}"
    );

    app.anonymise(&mut conn, me).await.unwrap();
    assert_eq!(world.message(mine).await.author_id, None);
    assert_eq!(world.conversation(ann).await.assigned_to, None);
    assert_eq!(sections[1].key, "conversations_assigned");
    assert!(sections[1].data.to_string().contains(&ann.to_string()));

    let contact = world.conversation(ann).await.contact_id;
    let other = ScopeId::from_uuid(new_id());
    app.delete_contact(&mut conn, other, contact).await.unwrap();
    assert_eq!(world.count("conversations.identities").await, 2);
    app.delete_contact(&mut conn, scope, contact).await.unwrap();
    assert_eq!(world.count("conversations.identities").await, 1);
    assert_eq!(world.count("conversations.messages").await, 1);
    assert_eq!(world.conversation(bob).await.id, bob);
}

/// In small steps, and only what is to go.
#[tokio::test]
async fn what_an_account_brought_can_go() {
    let world = World::new().await;
    let other = world.connect(world.scope, "chat", "api", "branch").await;
    for account in [world.account, other] {
        for i in 0..3 {
            let who = format!("{account}-{i}");
            let mut event = world.from(&who, &who, "hi");
            event.account = AccountRef::Id(account);
            world.apply(Event::Message(event)).await.unwrap();
        }
        for (id, parent) in [("c1", None), ("c2", Some("c1")), ("c3", Some("c2"))] {
            let account = AccountRef::Id(account);
            let mut event = CommentEvent::new(account, id, Post::new("p"), "x", common::ago(9));
            event.parent = parent.map(str::to_owned);
            event.author = Some(Participant::new("ann"));
            world.apply(Event::Comment(event)).await.unwrap();
        }
    }
    let (app, pool, scope) = (&world.app, world.pool(), world.scope);
    let mut runs = 1;
    while !app
        .delete_account(pool, scope, other, Batches::new(1, 2))
        .await
        .unwrap()
    {
        runs += 1;
        assert!(runs < 20);
    }
    assert!(runs > 1);
    for (table, left) in [
        ("channel_accounts", 1),
        ("conversations", 3),
        ("messages", 3),
        ("comments", 3),
        ("identities", 4),
    ] {
        assert_eq!(
            world.count(&format!("conversations.{table}")).await,
            left,
            "{table}"
        );
    }
    let all = Batches::new(1000, 10);
    assert!(
        app.delete_workspace(pool, ScopeId::from_uuid(new_id()), all)
            .await
            .unwrap()
    );
    assert_eq!(world.count("conversations.messages").await, 3);
    assert!(app.delete_workspace(pool, scope, all).await.unwrap());
    for table in [
        "channel_accounts",
        "conversations",
        "messages",
        "comments",
        "identities",
    ] {
        assert_eq!(
            world.count(&format!("conversations.{table}")).await,
            0,
            "{table}"
        );
    }
}

#[tokio::test]
async fn read_up_to_a_message() {
    let world = World::new().await;
    let id = world.greeted("ann").await;
    let mut messages = Vec::new();
    for i in 0..3 {
        let event = Event::Message(world.from("ann", &format!("m{i}"), "x"));
        messages.push(common::message_of(&world.apply(event).await.unwrap()));
    }
    let elsewhere = world.greeted("bob").await;
    let mut conn = world.conn().await;
    let (app, scope) = (&world.app, world.scope);
    for (conversation, message, changes, unread) in [
        (id, messages[1], 1, 1),
        (id, messages[0], 0, 1),
        (elsewhere, messages[2], 0, 1),
        (id, messages[2], 1, 0),
    ] {
        let read = app
            .mark_read(&mut conn, scope, conversation, Some(message))
            .await;
        assert_eq!(read.unwrap().len(), changes);
        assert_eq!(world.conversation(conversation).await.unread_count, unread);
    }
}
