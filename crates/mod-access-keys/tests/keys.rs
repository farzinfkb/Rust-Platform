#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! Making, listing and ending keys, and what is left of them after people, workspaces and time.

mod common;

use std::sync::Arc;

use common::{World, format, new_key, refusal};
use kit_db::{Batches, Uuid, new_id};
use mod_access_keys::{
    AccessKeys, KeyPolicy, KeyStatus, NewKey, PolicyError, RETENTION_DAYS, Surface, sweep,
};
use ports::account::AccountDataPort;
use ports::audit::{AuditFilter, AuditSource as _};
use serde_json::json;

#[tokio::test]
async fn a_new_key_shows_its_token_once() {
    let w = World::new().await;
    let (ann, shop) = w.workspace().await;
    let both = NewKey {
        surfaces: vec![Surface::Mcp, Surface::Api, Surface::Mcp],
        ..new_key(&["write", "read", "write"])
    };
    let made = w.create(shop, ann, both).await.unwrap();
    let (key, token) = (made.key, made.token.expose().to_owned());
    assert!(
        token.starts_with(&format!("acme_{}_", key.prefix)),
        "{token}"
    );
    assert!(token.ends_with(&key.last4));
    assert_eq!((key.name.as_str(), key.created_by), ("Till", ann));
    assert_eq!(key.permissions, ["read", "write"]);
    assert_eq!(key.surfaces, [Surface::Api, Surface::Mcp]);
    assert_eq!((key.expires_at - key.created_at).num_days(), 90);
    assert_eq!(format!("{:?}", made.token), "KeyToken(..)");

    // The database has the hash and nothing that leads back to the token.
    let hash = format().hash(&token).unwrap();
    let stored: (Vec<u8>, String) =
        kit_db::sqlx::query_as("SELECT token_hash, to_jsonb(k)::text FROM access_keys.keys k")
            .fetch_one(w.test.db().pool())
            .await
            .unwrap();
    assert_eq!(stored.0, hash);
    assert!(!stored.1.contains(&token[14..]), "{}", stored.1);
}

#[tokio::test]
async fn only_whoever_manages_keys_makes_one_with_what_they_hold() {
    let w = World::new().await;
    let (ann, shop) = w.workspace().await;
    let clerk = w.member(shop, &["read", "write"]).await;
    let lead = w.member(shop, &["read", "keys"]).await;
    let (_, elsewhere) = w.workspace().await;
    let ask = async |workspace, who, new| refusal(w.create(workspace, who, new).await);

    assert_eq!(ask(shop, clerk, new_key(&["read"])).await, "forbidden");
    assert_eq!(ask(elsewhere, ann, new_key(&["read"])).await, "forbidden");
    assert_eq!(ask(shop, new_id(), new_key(&["read"])).await, "forbidden");
    assert_eq!(ask(shop, lead, new_key(&["read"])).await, "accepted");
    let more = new_key(&["read", "write"]);
    assert_eq!(ask(shop, lead, more).await, "cannot_grant");
    // The owner holds it, but no key can have it.
    assert_eq!(ask(shop, ann, new_key(&["keys"])).await, "cannot_grant");
    assert_eq!(ask(shop, ann, new_key(&["none"])).await, "cannot_grant");

    let with = |change: fn(&mut NewKey)| {
        let mut new = new_key(&["read"]);
        change(&mut new);
        new
    };
    let cases = [
        (with(|new| new.name = "  ".into()), "invalid_name"),
        (with(|new| new.name = "x".repeat(61)), "invalid_name"),
        (with(|new| new.name = "a\nb".into()), "invalid_name"),
        (with(|new| new.days = 31), "invalid_lifetime"),
        (with(|new| new.permissions.clear()), "key_needs_permission"),
        (with(|new| new.surfaces.clear()), "key_needs_surface"),
    ];
    for (new, code) in cases {
        assert_eq!(ask(shop, ann, new).await, code);
    }

    w.exec(&format!(
        "UPDATE people SET status = 'blocked' WHERE id = '{lead}'"
    ))
    .await;
    assert_eq!(ask(shop, lead, new_key(&["read"])).await, "forbidden");
    w.suspend(shop).await;
    let suspended = ask(shop, ann, new_key(&["read"])).await;
    assert_eq!(suspended, "workspace_suspended");
}

#[tokio::test]
async fn a_workspace_has_so_many_working_keys_and_no_more() {
    let w = World::new().await;
    let (ann, shop) = w.workspace().await;
    let tries = (0..6).map(|_| w.create(shop, ann, new_key(&["read"])));
    let mut made = Vec::new();
    for result in futures_util::future::join_all(tries).await {
        match result {
            Ok(created) => made.push(created.key.id),
            Err(error) => assert_eq!(error.code().1, "key_limit"),
        }
    }
    assert_eq!(made.len(), 3);
    let again = async || refusal(w.create(shop, ann, new_key(&["read"])).await);

    // An ended key leaves its place; one that its creator cannot use at present does not.
    let mut conn = w.conn().await;
    assert!(w.keys.revoke(&mut conn, shop, made[0], ann).await.unwrap());
    assert_eq!(again().await, "accepted");
    assert_eq!(again().await, "key_limit");
    w.exec(&format!(
        "UPDATE access_keys.keys SET expires_at = now() WHERE id = '{}'",
        made[1]
    ))
    .await;
    assert_eq!(again().await, "accepted");
    let (bob, other) = w.workspace().await;
    let elsewhere = w.create(other, bob, new_key(&["read"])).await;
    assert_eq!(refusal(elsewhere), "accepted");
}

#[tokio::test]
async fn a_list_tells_which_keys_work() {
    let w = World::new().await;
    let (ann, shop) = w.workspace().await;
    let lead = w.member(shop, &["read", "keys"]).await;
    let mut ids = Vec::new();
    for who in [ann, ann, lead] {
        ids.push(
            w.create(shop, who, new_key(&["read"]))
                .await
                .unwrap()
                .key
                .id,
        );
    }
    let (_, other) = w.workspace().await;
    w.exec(&format!(
        "UPDATE access_keys.keys SET expires_at = now() WHERE id = '{}'",
        ids[1]
    ))
    .await;
    let mut conn = w.conn().await;
    let mut states = async |before, limit| {
        let page = w.keys.list(&mut conn, shop, before, limit).await.unwrap();
        page.into_iter()
            .map(|(key, status)| (key.id, status))
            .collect::<Vec<_>>()
    };
    let (active, expired) = (KeyStatus::Active, KeyStatus::Expired);
    let all = [(ids[2], active), (ids[1], expired), (ids[0], active)];
    assert_eq!(states(None, 100).await, all);
    assert_eq!(states(None, 2).await, all[..2]);
    assert_eq!(states(Some(ids[1]), 2).await, all[2..]);

    let demote = "UPDATE tenancy.members SET permissions = '{read}' WHERE user_id";
    w.exec(&format!("{demote} = '{lead}'")).await;
    assert_eq!(states(None, 1).await, [(ids[2], KeyStatus::Orphaned)]);
    w.keys
        .revoke(&mut *w.conn().await, shop, ids[2], ann)
        .await
        .unwrap();
    assert_eq!(states(None, 1).await, [(ids[2], KeyStatus::Revoked)]);
    let foreign = w.keys.list(&mut *w.conn().await, other, None, 100).await;
    assert!(foreign.unwrap().is_empty());
}

#[tokio::test]
async fn a_key_is_renamed_and_ended_in_its_workspace_only() {
    let w = World::new().await;
    let (ann, shop) = w.workspace().await;
    let (bob, other) = w.workspace().await;
    let id = w
        .create(shop, ann, new_key(&["read"]))
        .await
        .unwrap()
        .key
        .id;
    let mut conn = w.conn().await;
    let renamed = w.keys.rename(&mut conn, shop, id, " Shelf ").await.unwrap();
    assert_eq!(renamed.name, "Shelf");
    let bad = w.keys.rename(&mut conn, shop, id, "").await;
    assert_eq!(refusal(bad), "invalid_name");
    let foreign = w.keys.rename(&mut conn, other, id, "Mine").await;
    assert_eq!(refusal(foreign), "key_not_found");
    let foreign = w.keys.revoke(&mut conn, other, id, bob).await;
    assert_eq!(refusal(foreign), "key_not_found");
    assert!(w.keys.revoke(&mut conn, shop, id, ann).await.unwrap());
    assert!(!w.keys.revoke(&mut conn, shop, id, bob).await.unwrap());
    let by = format!("SELECT count(*) FROM access_keys.keys WHERE revoked_by = '{ann}'");
    assert_eq!(w.count(&by).await, 1);
}

#[tokio::test]
async fn who_leaves_takes_their_keys_along() {
    let w = World::new().await;
    let (ann, shop) = w.workspace().await;
    let (_, other) = w.workspace().await;
    let lead = w.member(shop, &["read", "keys"]).await;
    for who in [ann, lead] {
        w.create(shop, who, new_key(&["read"])).await.unwrap();
    }
    let mut conn = w.conn().await;
    assert_eq!(
        w.keys.revoke_of(&mut conn, lead, &[other]).await.unwrap(),
        0
    );
    let both = [other, shop];
    assert_eq!(w.keys.revoke_of(&mut conn, lead, &both).await.unwrap(), 1);
    let list = w.keys.list(&mut conn, shop, None, 10).await.unwrap();
    let states: Vec<_> = list.iter().map(|(_, status)| *status).collect();
    assert_eq!(states, [KeyStatus::Revoked, KeyStatus::Active]);
}

/// A line of a key, so many days old.
async fn line(w: &World, key: Uuid, actor: Uuid, days: u16) {
    w.exec(&format!(
        "INSERT INTO access_keys.calls
                (id, workspace_id, key_id, actor_id, surface, action, outcome, duration_ms, ip, at)
         SELECT '{}', workspace_id, id, '{actor}', 'api', 'GET /', 'ok', 1, '192.0.2.1', now() - interval '{days} days'
           FROM access_keys.keys WHERE id = '{key}'",
        new_id()
    ))
    .await;
}

#[tokio::test]
async fn old_lines_go_first_and_then_the_keys_they_were_of() {
    let w = World::new().await;
    let (ann, shop) = w.workspace().await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(
            w.create(shop, ann, new_key(&["read"]))
                .await
                .unwrap()
                .key
                .id,
        );
    }
    let old = RETENTION_DAYS + 1;
    for (id, days) in [(ids[0], old), (ids[1], old), (ids[1], 1), (ids[2], old)] {
        line(&w, id, ann, days).await;
    }
    // Two ended long ago, one of them with a line that stays; the third still works.
    for (column, id) in [("expires_at", ids[0]), ("revoked_at", ids[1])] {
        w.exec(&format!(
            "UPDATE access_keys.keys SET {column} = now() - interval '{old} days' WHERE id = '{id}'"
        ))
        .await;
    }
    let swept = sweep(w.test.db().pool(), Batches::new(5000, 200))
        .await
        .unwrap();
    assert_eq!((swept.calls.rows, swept.keys.rows), (3, 1));
    let left = "SELECT count(*) FROM access_keys.keys";
    assert_eq!(w.count(left).await, 2);
    assert_eq!(w.count("SELECT count(*) FROM access_keys.calls").await, 1);
}

#[tokio::test]
async fn a_workspace_goes_with_its_keys_and_a_target_with_its_details() {
    let w = World::new().await;
    let (ann, shop) = w.workspace().await;
    let (bob, other) = w.workspace().await;
    let mut ids = Vec::new();
    for (workspace, who) in [(shop, ann), (other, bob)] {
        let made = w.create(workspace, who, new_key(&["read"])).await.unwrap();
        ids.push(made.key.id);
        line(&w, made.key.id, who, 0).await;
    }
    w.exec(
        r#"UPDATE access_keys.calls SET target_id = 'c1', args = '{"a": 1}', before = '{"b": 1}'"#,
    )
    .await;
    let mut conn = w.conn().await;
    let erased = w.keys.erase_target(&mut conn, shop, "c1").await.unwrap();
    assert_eq!(erased, 1);
    let mine = w.calls(shop, ids[0]).await;
    assert_eq!((&mine[0].args, &mine[0].before), (&None, &None));
    assert_eq!(w.calls(other, ids[1]).await[0].args, Some(json!({"a": 1})));

    w.keys.delete_workspace(&mut conn, shop).await.unwrap();
    for table in ["keys", "calls"] {
        let rows = w
            .count(&format!("SELECT count(*) FROM access_keys.{table}"))
            .await;
        assert_eq!(rows, 1, "{table}");
    }
}

#[tokio::test]
async fn an_account_takes_its_keys_and_addresses_along() {
    let w = World::new().await;
    let (ann, shop) = w.workspace().await;
    let made = w.create(shop, ann, new_key(&["read"])).await.unwrap();
    line(&w, made.key.id, ann, 0).await;
    let mut conn = w.conn().await;
    let [section] = &w.keys.export(&mut conn, ann).await.unwrap()[..] else {
        panic!("one section")
    };
    assert_eq!(section.key, "access_keys");
    let text = section.data.to_string();
    assert!(text.contains("Till") && !text.contains("hash"), "{text}");
    assert!(!text.contains(&made.token.expose()[14..]), "{text}");

    w.keys.anonymise(&mut conn, ann).await.unwrap();
    let left = "SELECT count(*) FROM access_keys.keys
                 WHERE revoked_at IS NULL OR name = 'Till' OR last_used_ip IS NOT NULL";
    assert_eq!(w.count(left).await, 0);
    let calls = w.calls(shop, made.key.id).await;
    assert_eq!((calls.len(), calls[0].ip.as_deref()), (1, None));
}

#[tokio::test]
async fn a_policy_is_checked() {
    let w = World::new().await;
    let with = |permissions| {
        let policy = KeyPolicy {
            permissions,
            ..*w.keys.policy()
        };
        AccessKeys::new(policy, Arc::new(w.tenancy.clone())).map(|_| ())
    };
    assert_eq!(with(&[]), Err(PolicyError::NoPermission));
    assert_eq!(with(&["read", "keys"]), Err(PolicyError::ManagesKeys));
    assert_eq!(with(&["read"]), Ok(()));
}

#[tokio::test]
async fn staff_see_calls_in_the_audit_trail() {
    let w = World::new().await;
    let (ann, shop) = w.workspace().await;
    let made = w.create(shop, ann, new_key(&["read"])).await.unwrap();
    line(&w, made.key.id, ann, 0).await;
    let mut conn = w.conn().await;
    let filter = AuditFilter::default();
    let found = w.keys.entries(&mut conn, &filter, None, 10).await.unwrap();
    let [entry] = &found[..] else {
        panic!("{} entries", found.len())
    };
    assert_eq!(
        (entry.actor_id, entry.action.as_str()),
        (Some(ann), "access_keys.api")
    );
    assert_eq!(entry.object_id, Some(made.key.id));
    assert!(entry.summary.contains("ok"), "{}", entry.summary);
}
