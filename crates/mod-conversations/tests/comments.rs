//! Comments under posts.

mod common;

use common::{World, ago, refusal};
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use mod_conversations::core::{Cursor, sender_lock_key};
use mod_conversations::{
    AccountRef, Change, CommentEvent, CommentFilter, CommentThread, Event, Participant, Post,
};

fn comment(world: &World, id: &str, parent: Option<&str>, who: Option<&str>) -> CommentEvent {
    let account = AccountRef::Id(world.account);
    let mut event = CommentEvent::new(
        account,
        id,
        Post::new("post"),
        format!("text of {id}"),
        ago(60),
    );
    event.parent = parent.map(str::to_owned);
    event.author = who.map(Participant::new);
    event
}

async fn thread(world: &World, comment: Uuid) -> CommentThread {
    let mut conn = world.conn().await;
    let thread = world
        .app
        .comment_thread(&mut conn, world.scope, comment, None, 50);
    thread.await.unwrap()
}

async fn put(world: &World, id: &str, parent: Option<&str>, who: Option<&str>) -> Vec<Change> {
    let event = Event::Comment(comment(world, id, parent, who));
    world.apply(event).await.unwrap()
}

#[track_caller]
fn made(changes: &[Change]) -> Uuid {
    match changes.first() {
        Some(Change::CommentCreated(id)) => *id,
        other => panic!("no new comment: {other:?}"),
    }
}

#[tokio::test]
async fn a_thread_waits_until_we_answer() {
    let world = World::new().await;
    let first = made(&put(&world, "c1", None, Some("ann")).await);
    assert!(put(&world, "c1", None, Some("ann")).await.is_empty());
    assert!(thread(&world, first).await.root.needs_reply());

    let below = put(&world, "c2", Some("c1"), Some("bob")).await;
    assert_eq!(below[1], Change::CommentUpdated(first));
    // An answer to an answer stands in the same thread.
    let ours = put(&world, "c3", Some("c2"), None).await;
    assert_eq!(ours[1], Change::CommentUpdated(first));
    let thread = thread(&world, made(&ours)).await;
    assert_eq!(thread.root.id, first);
    assert_eq!(thread.root.replies, 2);
    assert!(!thread.root.needs_reply());
    let ids: Vec<_> = thread
        .replies
        .items
        .iter()
        .map(|c| c.external_id.as_str())
        .collect();
    assert_eq!(ids, ["c2", "c3"]);
    assert_eq!(
        thread.replies.items[1].contact_id, thread.replies.items[0].contact_id,
        "ours belongs to whom it answers"
    );
}

/// The platform tells of an answer before it tells of the comment.
#[tokio::test]
async fn an_answer_waits_for_its_comment() {
    let world = World::new().await;
    for who in [None, Some("bob")] {
        let early = Event::Comment(comment(&world, "c2", Some("c1"), who));
        assert_eq!(refusal(world.apply(early).await), "not_ready");
    }
    let first = made(&put(&world, "c1", None, Some("ann")).await);
    put(&world, "c2", Some("c1"), None).await;
    let found = thread(&world, first).await;
    assert!(!found.root.needs_reply());
    // An earlier answer that comes later moves the time back.
    let mut earlier = comment(&world, "c3", Some("c1"), None);
    earlier.at = ago(300);
    world.apply(Event::Comment(earlier)).await.unwrap();
    let after = thread(&world, first).await.root;
    assert!(after.replied_at.unwrap() < found.root.replied_at.unwrap());

    // The comment never comes: ours is then no concern of an inbox, and one of somebody else starts a thread.
    assert!(put(&world, "c4", None, None).await.is_empty());
    let orphan = made(&put(&world, "c5", None, Some("ann")).await);
    assert_eq!(thread(&world, orphan).await.root.id, orphan);
    let mut bad = comment(&world, "c6", Some("a\0"), None);
    assert_eq!(
        refusal(world.apply(Event::Comment(bad.clone())).await),
        "field_invalid"
    );
    bad.parent = Some("x".repeat(501));
    assert_eq!(
        refusal(world.apply(Event::Comment(bad)).await),
        "field_invalid"
    );
}

#[tokio::test]
async fn a_long_thread_has_pages() {
    let world = World::new().await;
    let first = made(&put(&world, "c", None, Some("ann")).await);
    for i in 0..5 {
        let mut reply = comment(&world, &format!("r{i}"), Some("c"), Some("bob"));
        reply.at = ago(50 - i);
        world.apply(Event::Comment(reply)).await.unwrap();
    }
    let mut conn = world.conn().await;
    let (mut pages, mut cursor) = (Vec::new(), None::<Cursor>);
    loop {
        let (app, scope) = (&world.app, world.scope);
        let part = app
            .comment_thread(&mut conn, scope, first, cursor.as_ref(), 2)
            .await
            .unwrap();
        assert_eq!(part.root.replies, 5);
        let ids: Vec<_> = part
            .replies
            .items
            .iter()
            .map(|c| c.external_id.clone())
            .collect();
        pages.push(ids.join(" "));
        cursor = part.replies.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(pages, ["r3 r4", "r1 r2", "r0"]);
}

#[tokio::test]
async fn others_find_no_comments() {
    let world = World::new().await;
    let first = made(&put(&world, "c1", None, Some("ann")).await);
    let mut conn = world.conn().await;
    let (app, other) = (&world.app, ScopeId::from_uuid(new_id()));
    let found = app.comment_thread(&mut conn, other, first, None, 10).await;
    assert_eq!(refusal(found), "comment_not_found");
    let hidden = app.set_comment_hidden(&mut conn, other, first, true).await;
    assert_eq!(refusal(hidden), "comment_not_found");
    let page = app.list_comments(&mut conn, other, CommentFilter::All, None, 10);
    assert!(page.await.unwrap().items.is_empty());
}

#[tokio::test]
async fn lists_go_by_what_waits() {
    let world = World::new().await;
    let mut ids = Vec::new();
    for i in 0..5_u16 {
        let mut event = comment(&world, &format!("c{i}"), None, Some("ann"));
        event.at = ago(60 + i64::from(i));
        ids.push(made(&world.apply(Event::Comment(event)).await.unwrap()));
    }
    put(&world, "r0", Some("c0"), None).await;
    let mut conn = world.conn().await;
    let (app, scope) = (&world.app, world.scope);
    let hide = app.set_comment_hidden(&mut conn, scope, ids[1], true).await;
    assert_eq!(hide.unwrap(), [Change::CommentUpdated(ids[1])]);
    for (filter, want) in [
        (CommentFilter::All, vec![0, 1, 2, 3, 4]),
        (CommentFilter::NeedsReply, vec![2, 3, 4]),
        (CommentFilter::Hidden, vec![1]),
    ] {
        let mut got = Vec::new();
        let mut cursor: Option<Cursor> = None;
        loop {
            let page = app.list_comments(&mut conn, scope, filter, cursor.as_ref(), 2);
            let page = page.await.unwrap();
            got.extend(page.items.iter().map(|comment| comment.id));
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        let want: Vec<Uuid> = want.into_iter().map(|i| ids[i]).collect();
        assert_eq!(got, want, "{filter:?}");
    }
    let missing = app
        .set_comment_hidden(&mut conn, scope, Uuid::nil(), true)
        .await;
    assert_eq!(refusal(missing), "comment_not_found");
    let missing = app
        .comment_thread(&mut conn, scope, Uuid::nil(), None, 10)
        .await;
    assert_eq!(refusal(missing), "comment_not_found");
}

/// A contact is split while our answer comes in: it goes where the comment went.
#[tokio::test]
async fn an_answer_follows_a_moved_comment() {
    let world = World::new().await;
    let first = made(&put(&world, "c1", None, Some("ann")).await);
    let moved = Uuid::from_u128(77);
    let mut split = world.pool().begin().await.unwrap();
    let key = sender_lock_key(world.account, "ann");
    kit_db::sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('conversations:' || $1, 0))",
    )
    .bind(key)
    .execute(&mut *split)
    .await
    .unwrap();
    let answer = put(&world, "c2", Some("c1"), None);
    let finish = async {
        world.test.wait_for_locks(1).await;
        kit_db::sqlx::query("UPDATE conversations.comments SET contact_id = $1 WHERE id = $2")
            .bind(moved)
            .bind(first)
            .execute(&mut *split)
            .await
            .unwrap();
        split.commit().await.unwrap();
    };
    let (answer, ()) = tokio::join!(answer, finish);
    let thread = thread(&world, made(&answer)).await;
    assert_eq!(thread.replies.items[0].contact_id, moved);
}
