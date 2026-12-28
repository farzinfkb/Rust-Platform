//! The queries of an inbox read about as many rows as they return, however much is there.

mod common;

use common::World;
use kit_db::sqlx::{self, AssertSqlSafe, PgConnection};
use kit_db::{Uuid, new_id};
use mod_conversations::core::ConversationStatus;
use mod_conversations::{Assignee, CommentFilter, ConversationFilter, Ordering};

/// Rows that this transaction read from the large tables.
async fn reads(conn: &mut PgConnection) -> i64 {
    sqlx::query_scalar(
        "SELECT sum(seq_tup_read + COALESCE(idx_tup_fetch, 0))::bigint FROM pg_stat_xact_user_tables
          WHERE schemaname = 'conversations' AND relname <> 'channel_accounts'",
    )
    .fetch_one(conn)
    .await
    .unwrap()
}

async fn filled() -> (World, Uuid, Uuid) {
    let world = World::new().await;
    let conversation = world.greeted("ann").await;
    let thread = new_id();
    world
        .exec(&format!(
            "INSERT INTO conversations.conversations
                    (id, scope_id, account_id, external_id, contact_id, last_message_at, status, unread_count)
             SELECT gen_random_uuid(), '{scope}', '{account}', 'c' || i, gen_random_uuid(),
                    now() - i * interval '1 minute', CASE WHEN i % 100 = 0 THEN 'closed' ELSE 'open' END,
                    CASE WHEN i % 100 = 0 THEN 1 ELSE 0 END
               FROM generate_series(1, 6000) i;
             INSERT INTO conversations.messages
                    (id, scope_id, conversation_id, direction, author, status, sent_at)
             SELECT gen_random_uuid(), '{scope}', '{conversation}', 'in', 'contact', 'sent',
                    now() - i * interval '1 minute'
               FROM generate_series(1, 6000) i;
             INSERT INTO conversations.comments
                    (id, scope_id, account_id, external_id, external_post_id, contact_id, direction, text, hidden,
                     replied_at, commented_at)
             SELECT CASE i WHEN 6000 THEN '{thread}' ELSE gen_random_uuid() END, '{scope}', '{account}', 'c' || i, 'p',
                    gen_random_uuid(), 'in', 'x', i % 100 = 1, CASE WHEN i % 100 > 2 THEN now() END,
                    now() - i * interval '1 minute'
               FROM generate_series(0, 6000) i;
             INSERT INTO conversations.comments
                    (id, scope_id, account_id, external_id, external_post_id, contact_id, direction, text,
                     thread_id, parent_external_id, commented_at)
             SELECT gen_random_uuid(), '{scope}', '{account}', 'r' || i, 'p', gen_random_uuid(), 'in', 'x',
                    '{thread}', 'c6000', now() - i * interval '1 minute'
               FROM generate_series(1, 3000) i;
             INSERT INTO conversations.comments
                    (id, scope_id, account_id, external_id, external_post_id, contact_id, direction, text,
                     thread_id, parent_external_id, commented_at)
             SELECT gen_random_uuid(), '{scope}', '{account}', 'a' || external_id, 'p', contact_id, 'out', 'x',
                    id, external_id, now()
               FROM conversations.comments WHERE thread_id IS NULL;
             ANALYZE",
            scope = world.scope.as_uuid(),
            account = world.account,
        ))
        .await;
    (world, conversation, thread)
}

#[tokio::test]
async fn pages_read_no_more_than_they_show() {
    let (world, conversation, thread) = filled().await;
    let (app, scope) = (&world.app, world.scope);
    let any = ConversationFilter::default;
    let filters = [
        any(),
        ConversationFilter {
            statuses: vec![ConversationStatus::Closed],
            ..any()
        },
        ConversationFilter {
            unread: true,
            ..any()
        },
        ConversationFilter {
            contact: Some(world.conversation(conversation).await.contact_id),
            ..any()
        },
        ConversationFilter {
            assigned: vec![Assignee::Person(Uuid::from_u128(1))],
            contact: Some(Uuid::nil()),
            ..any()
        },
    ];
    for mode in ["force_custom_plan", "force_generic_plan"] {
        let mut tx = world.pool().begin().await.unwrap();
        let set = format!("SET LOCAL plan_cache_mode = {mode}");
        sqlx::raw_sql(AssertSqlSafe(set))
            .execute(&mut *tx)
            .await
            .unwrap();
        let mut before = reads(&mut tx).await;
        let mut read = async |tx: &mut PgConnection, what: String| {
            let after = reads(tx).await;
            let rows = after - before;
            assert!(rows <= 100, "{mode}, {what}: {rows} rows");
            before = after;
        };
        for filter in &filters {
            for ordering in [Ordering::Recent, Ordering::Priority] {
                // No index has the urgency together with another condition.
                if ordering == Ordering::Priority && (filter.unread || !filter.statuses.is_empty())
                {
                    continue;
                }
                let mut cursor = None;
                for page in 0..2 {
                    let list = app.list_conversations(
                        &mut tx,
                        scope,
                        filter,
                        ordering,
                        cursor.as_ref(),
                        10,
                    );
                    cursor = list.await.unwrap().next;
                    read(&mut tx, format!("{ordering:?} {page} {filter:?}")).await;
                    if cursor.is_none() {
                        break;
                    }
                }
            }
        }
        let mut cursor = None;
        for page in 0..2 {
            let list = app.list_messages(&mut tx, scope, conversation, cursor.as_ref(), 10);
            cursor = list.await.unwrap().next;
            assert!(cursor.is_some());
            read(&mut tx, format!("messages {page}")).await;
        }
        for filter in [
            CommentFilter::All,
            CommentFilter::NeedsReply,
            CommentFilter::Hidden,
        ] {
            let mut cursor = None;
            for page in 0..2 {
                let list = app.list_comments(&mut tx, scope, filter, cursor.as_ref(), 10);
                cursor = list.await.unwrap().next;
                assert!(cursor.is_some());
                read(&mut tx, format!("{filter:?} {page}")).await;
            }
        }
        let list = app.comment_thread(&mut tx, scope, thread, None, 10);
        assert_eq!(list.await.unwrap().root.replies, 1000);
        // The count of the first comment, and at most one for each that is shown.
        let rows = reads(&mut tx).await - before;
        assert!(rows <= 1100, "{mode}, thread: {rows} rows");
    }
}
