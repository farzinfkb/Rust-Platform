//! The queries read about as many rows as they return, however much is there.

mod common;

use common::{PERSON, World, with_phone};
use kit_db::Uuid;
use kit_db::sqlx::{self, AssertSqlSafe, PgConnection};
use mod_contacts::ContactFilter;
use mod_contacts::core::Strength;
use ports::account::AccountDataPort;
use ports::contacts::{ContactHint, ContactsPort};

/// Rows that this transaction read from the tables of the module.
async fn reads(conn: &mut PgConnection) -> i64 {
    sqlx::query_scalar(
        "SELECT sum(seq_tup_read + COALESCE(idx_tup_fetch, 0))::bigint FROM pg_stat_xact_user_tables
          WHERE schemaname = 'contacts'",
    )
    .fetch_one(conn)
    .await
    .unwrap()
}

/// 6000 contacts; Ann has 6000 notes, entries and suggestions; every thousandth contact has the tag.
async fn filled() -> (World, Uuid, Uuid) {
    let world = World::new().await;
    let ann = world.make(&with_phone("Ann Smith", "+989120001122")).await;
    let tag = world
        .tx(async |conn| world.app.create_tag(conn, world.scope, "vip", "red").await)
        .await
        .unwrap()
        .id;
    world
        .exec(&format!(
            "INSERT INTO contacts.contacts (id, scope_id, display_name, name_key, phone, phone_digits, email, email_key,
                                            last_activity_at)
             SELECT gen_random_uuid(), '{scope}', 'Contact ' || i, 'contact ' || i, '+4477' || 1000000 + i,
                    '4477' || 1000000 + i, i || '@example.com', i || '@example.com', now() - i * interval '1 minute'
               FROM generate_series(1, 6000) i;
             INSERT INTO contacts.contact_tags (scope_id, contact_id, tag_id)
             SELECT scope_id, id, '{tag}' FROM contacts.contacts WHERE name_key LIKE 'contact %000';
             INSERT INTO contacts.notes (id, scope_id, contact_id, user_id, body, created_at)
             SELECT gen_random_uuid(), '{scope}', '{ann}', gen_random_uuid(), 'x', now() - i * interval '1 minute'
               FROM generate_series(1, 6000) i;
             INSERT INTO contacts.suggestions (id, scope_id, contact_a_id, contact_b_id, strength, reasons, updated_at)
             SELECT gen_random_uuid(), '{scope}', LEAST(id, '{ann}'), GREATEST(id, '{ann}'),
                    CASE WHEN name_key LIKE '%00' THEN 'strong' ELSE 'weak' END,
                    jsonb_build_array(jsonb_build_object('kind', 'x', 'at', now(), 'userId', gen_random_uuid())),
                    created_at
               FROM contacts.contacts WHERE id <> '{ann}';
             INSERT INTO contacts.events (id, scope_id, kind, actor_kind, actor_user_id, contact_id, contact_name,
                                          other_contact_id, other_contact_name, snapshot, created_at)
             SELECT gen_random_uuid(), '{scope}', 'merged', 'user', gen_random_uuid(),
                    CASE i % 2 WHEN 0 THEN '{ann}' ELSE gen_random_uuid() END, 'Ann',
                    CASE i % 2 WHEN 1 THEN '{ann}' ELSE gen_random_uuid() END, 'Bob', '{{}}',
                    now() - i * interval '1 minute'
               FROM generate_series(1, 6000) i;
             ANALYZE contacts.contacts, contacts.contact_tags, contacts.notes, contacts.suggestions, contacts.events",
            scope = world.scope.as_uuid(),
        ))
        .await;
    (world, ann, tag)
}

#[tokio::test]
async fn pages_read_no_more_than_they_show() {
    let (world, ann, tag) = filled().await;
    let (app, scope) = (&world.app, world.scope);
    for mode in ["force_custom_plan", "force_generic_plan"] {
        let mut tx = world.pool().begin().await.unwrap();
        let set = format!("SET LOCAL plan_cache_mode = {mode}");
        sqlx::raw_sql(AssertSqlSafe(set))
            .execute(&mut *tx)
            .await
            .unwrap();
        let mut before = reads(&mut tx).await;
        let mut most = async |tx: &mut PgConnection, what: &str, most: i64| {
            let after = reads(tx).await;
            let rows = after - before;
            assert!(rows <= most, "{mode}, {what}: {rows} rows");
            before = after;
        };
        let any = ContactFilter::default();
        let mut cursor = None;
        for _ in 0..2 {
            let page = app.list(&mut tx, scope, &any, cursor.as_ref(), 10).await;
            cursor = page.unwrap().next;
            most(&mut tx, "contacts", 30).await;
        }
        let tagged = ContactFilter {
            tag: Some(tag),
            ..ContactFilter::default()
        };
        // So few contacts are quicker to read whole than by an index. With many, those with a rare tag are found by the
        // tag, and those with a common one among the latest contacts.
        for (seqscan, list) in [("off", true), ("on", false)] {
            let set = format!("SET LOCAL enable_seqscan = {seqscan}");
            sqlx::raw_sql(AssertSqlSafe(set))
                .execute(&mut *tx)
                .await
                .unwrap();
            if list {
                app.list(&mut tx, scope, &tagged, None, 10).await.unwrap();
            }
        }
        most(&mut tx, "contacts with a rare tag", 50).await;
        let mut cursor = None;
        for _ in 0..2 {
            let page = app.notes(&mut tx, scope, ann, cursor.as_ref(), 10).await;
            cursor = page.unwrap().next;
            most(&mut tx, "notes", 30).await;
        }
        let mut cursor = None;
        for _ in 0..2 {
            let page = app.history(&mut tx, scope, ann, cursor.as_ref(), 10);
            cursor = page.await.unwrap().next;
            most(&mut tx, "history", 50).await;
        }
        for strength in [None, Some(Strength::Strong)] {
            let page = app.suggestions(&mut tx, scope, strength, None, 10);
            assert!(page.await.unwrap().next.is_some());
            most(&mut tx, "suggestions", 30).await;
        }
        let mut hint = ContactHint::new(ann, "phone", "989120001122");
        hint.phone = Some("+989120001122".to_owned());
        app.resolve_for_identity(&mut tx, scope, &hint)
            .await
            .unwrap();
        most(&mut tx, "the contact with a number", 10).await;
        app.export(&mut tx, PERSON).await.unwrap();
        most(&mut tx, "export", 10).await;
        // Once in the life of an account, so never with a plan that is kept for all values.
        if mode == "force_custom_plan" {
            app.anonymise(&mut tx, PERSON).await.unwrap();
            most(&mut tx, "anonymise", 10).await;
        }
    }
}
