#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! Members, who may change them, and hand-overs.

mod common;

use common::{World, mail, refusal};
use kit_db::{Uuid, sqlx};
use mod_tenancy::{MemberPatch, ScopeId, TenancyError};

fn role(role: &str) -> MemberPatch {
    MemberPatch {
        role: Some(role.to_owned()),
        permissions: None,
    }
}

fn list(role: Option<&str>, keys: &[&str]) -> MemberPatch {
    MemberPatch {
        role: role.map(str::to_owned),
        permissions: Some(keys.iter().map(|&key| key.to_owned()).collect()),
    }
}

async fn update(
    w: &World,
    shop: ScopeId,
    actor: Uuid,
    target: Uuid,
    patch: MemberPatch,
) -> Result<mod_tenancy::Member, TenancyError> {
    let mut tx = w.begin().await;
    let done = w
        .tenancy
        .update_member(&mut tx, shop, actor, target, patch)
        .await?;
    tx.commit().await.unwrap();
    Ok(done)
}

async fn remove(
    w: &World,
    shop: ScopeId,
    actor: Uuid,
    target: Uuid,
) -> Result<Vec<Uuid>, TenancyError> {
    let mut tx = w.begin().await;
    let done = w
        .tenancy
        .remove_member(&mut tx, shop, actor, target)
        .await?;
    tx.commit().await.unwrap();
    Ok(done)
}

#[tokio::test]
async fn members_change_only_what_they_hold_themselves() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let (bob, _) = w.workspace("bob").await;
    let admin = w.member(shop, "admin", "admin", &[]).await;
    let lead = w.member(shop, "lead", "custom", &["read", "team"]).await;
    let agent = w.member(shop, "agent", "agent", &[]).await;
    for (actor, target, patch, expected) in [
        (agent, lead, role("agent"), "forbidden"),
        // Judged before anything about the target, for somebody from elsewhere too.
        (agent, bob, role("agent"), "forbidden"),
        (bob, agent, role("agent"), "forbidden"),
        (admin, admin, role("agent"), "cannot_change_self"),
        (ann, ann, role("admin"), "cannot_change_self"),
        (admin, bob, role("agent"), "member_not_found"),
        (admin, ann, role("agent"), "cannot_change_owner"),
        (ann, admin, role("owner"), "cannot_change_owner"),
        (lead, admin, role("agent"), "cannot_manage_member"),
        (lead, agent, role("admin"), "cannot_grant"),
        (
            lead,
            agent,
            list(Some("custom"), &["read", "write"]),
            "cannot_grant",
        ),
        (ann, agent, list(Some("custom"), &["keys"]), "cannot_grant"),
        (ann, agent, role("captain"), "cannot_grant"),
        (ann, agent, list(None, &["read"]), "only_custom_has_list"),
        (
            ann,
            lead,
            list(Some("agent"), &["read"]),
            "only_custom_has_list",
        ),
    ] {
        let label = format!("{patch:?}");
        assert_eq!(
            refusal(update(&w, shop, actor, target, patch).await),
            expected,
            "{label}"
        );
    }
    assert_eq!(w.events().await, ["tenancy.workspace_created"; 2]);
}

#[tokio::test]
async fn a_change_is_stored_in_the_order_of_the_catalog_and_told_once() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let dan = w.member(shop, "dan", "agent", &[]).await;
    w.events().await;
    let patch = list(Some("custom"), &["team", "read", "team"]);
    let member = update(&w, shop, ann, dan, patch.clone()).await.unwrap();
    assert_eq!(
        (member.role.as_str(), member.permissions),
        ("custom", vec!["read", "team"])
    );
    assert_eq!(w.events().await, ["tenancy.member_changed"]);
    // The same again, an empty patch, and the role alone change nothing.
    for patch in [patch, MemberPatch::default(), role("custom")] {
        let member = update(&w, shop, ann, dan, patch).await.unwrap();
        assert_eq!(member.permissions, ["read", "team"]);
    }
    assert!(w.events().await.is_empty());
    let member = update(&w, shop, ann, dan, role("admin")).await.unwrap();
    assert_eq!(member.permissions, ["read", "write", "team", "keys"]);
    let member = update(&w, shop, ann, dan, role("custom")).await.unwrap();
    assert!(member.permissions.is_empty());
}

#[tokio::test]
async fn people_leave_and_are_removed() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let admin = w.member(shop, "admin", "admin", &[]).await;
    let lead = w.member(shop, "lead", "custom", &["team"]).await;
    let agent = w.member(shop, "agent", "agent", &[]).await;
    assert_eq!(
        refusal(remove(&w, shop, ann, ann).await),
        "owner_must_transfer"
    );
    assert_eq!(
        refusal(remove(&w, shop, admin, ann).await),
        "cannot_change_owner"
    );
    assert_eq!(refusal(remove(&w, shop, agent, lead).await), "forbidden");
    assert_eq!(
        refusal(remove(&w, shop, lead, agent).await),
        "cannot_manage_member"
    );
    w.events().await;
    // Both ways out work in a suspended workspace, a change does not.
    w.suspend(shop).await;
    assert_eq!(
        refusal(update(&w, shop, ann, lead, role("agent")).await),
        "workspace_suspended"
    );
    assert_eq!(remove(&w, shop, agent, agent).await.unwrap(), [agent]);
    assert_eq!(
        refusal(remove(&w, shop, agent, agent).await),
        "member_not_found"
    );
    assert_eq!(remove(&w, shop, admin, lead).await.unwrap(), [lead]);
    assert_eq!(
        w.events().await,
        [
            "tenancy.workspace_status_changed",
            "tenancy.member_removed",
            "tenancy.member_removed"
        ]
    );
    assert_eq!(
        *w.hooks.left.lock().unwrap(),
        [(agent, vec![shop]), (lead, vec![shop])]
    );
}

#[tokio::test]
async fn invitations_end_with_the_rights_of_who_sent_them() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let admin = w.member(shop, "admin", "admin", &[]).await;
    w.invite(shop, admin, mail("one", "admin", &[]))
        .await
        .unwrap();
    w.invite(shop, admin, mail("two", "agent", &[]))
        .await
        .unwrap();
    w.invite(shop, ann, mail("three", "admin", &[]))
        .await
        .unwrap();
    let open = async || {
        let mut conn = w.conn().await;
        let found = w
            .tenancy
            .list_invitations(&mut conn, shop, None, 10)
            .await
            .unwrap();
        found.into_iter().map(|i| i.email).collect::<Vec<_>>()
    };
    let name = common::address;
    assert_eq!(open().await, [name("one"), name("two"), name("three")]);
    update(
        &w,
        shop,
        ann,
        admin,
        list(Some("custom"), &["read", "team"]),
    )
    .await
    .unwrap();
    assert_eq!(open().await, [name("two"), name("three")]);
    remove(&w, shop, ann, admin).await.unwrap();
    assert_eq!(open().await, [name("three")]);
}

#[tokio::test]
async fn two_who_demote_each_other_do_not_both_succeed() {
    let w = World::new().await;
    let (_, shop) = w.workspace("ann").await;
    let one = w.member(shop, "one", "admin", &[]).await;
    let two = w.member(shop, "two", "admin", &[]).await;
    let mut first = w.begin().await;
    w.tenancy
        .update_member(&mut first, shop, one, two, role("agent"))
        .await
        .unwrap();
    let mut second = w.begin().await;
    let (late, ()) = tokio::join!(
        w.tenancy
            .update_member(&mut second, shop, two, one, role("agent")),
        async {
            w.test.wait_for_locks(1).await;
            first.commit().await.unwrap();
        }
    );
    assert_eq!(refusal(late), "forbidden");
}

#[tokio::test]
async fn a_hand_over_changes_the_owner_and_nothing_twice() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let bob = w.member(shop, "bob", "custom", &["read"]).await;
    let stranger = w.person("stranger").await;
    let silent = w.member(shop, "silent", "agent", &[]).await;
    w.exec(&format!(
        "UPDATE people SET email = NULL WHERE id = '{silent}'"
    ))
    .await;
    let blocked = w.member(shop, "blocked", "agent", &[]).await;
    w.exec(&format!(
        "UPDATE people SET status = 'blocked' WHERE id = '{blocked}'"
    ))
    .await;
    for (actor, heir, expected) in [
        (bob, silent, "forbidden"),
        (bob, bob, "forbidden"),
        (ann, ann, "cannot_change_owner"),
        (ann, stranger, "member_not_found"),
        (ann, silent, "identity_unconfirmed"),
        (ann, blocked, "account_inactive"),
    ] {
        let mut tx = w.begin().await;
        let done = w
            .tenancy
            .transfer_ownership(&mut tx, shop, actor, heir, true)
            .await;
        assert_eq!(refusal(done), expected);
    }
    w.invite(shop, ann, mail("heir", "owner", &[]))
        .await
        .unwrap();
    w.invite(shop, ann, mail("agent", "agent", &[]))
        .await
        .unwrap();
    w.events().await;

    let mut tx = w.begin().await;
    let done = w
        .tenancy
        .transfer_ownership(&mut tx, shop, ann, bob, true)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!((done.changed, done.released), (vec![ann, bob], vec![]));
    assert_eq!(w.owner(shop).await, bob);
    assert_eq!(w.role(shop, ann).await.as_deref(), Some("admin"));
    assert_eq!(w.events().await, ["tenancy.ownership_transferred"]);
    let mut conn = w.conn().await;
    let open = w
        .tenancy
        .list_invitations(&mut conn, shop, None, 10)
        .await
        .unwrap();
    assert_eq!(open.len(), 1, "the offer to own it is gone: {open:?}");
    let changed = w.tenancy.workspace(&mut conn, shop).await.unwrap().unwrap();
    assert!(changed.ownership_changed_at.is_some());
    drop(conn);

    // Back, and out.
    let mut tx = w.begin().await;
    let done = w
        .tenancy
        .transfer_ownership(&mut tx, shop, bob, ann, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!((done.changed, done.released), (vec![bob, ann], vec![bob]));
    assert_eq!(w.role(shop, bob).await, None);
    assert_eq!(
        *w.hooks.owners.lock().unwrap(),
        [(Some(ann), bob), (Some(bob), ann)]
    );
}

#[tokio::test]
async fn members_are_listed_in_pages() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let bob = w.member(shop, "bob", "agent", &[]).await;
    let mut conn = w.conn().await;
    let first = w
        .tenancy
        .list_members(&mut conn, shop, None, 1)
        .await
        .unwrap();
    let rest = w
        .tenancy
        .list_members(&mut conn, shop, Some(first[0].user_id), 9)
        .await
        .unwrap();
    let mut seen: Vec<_> = first.iter().chain(&rest).map(|m| m.user_id).collect();
    seen.sort_unstable();
    let mut expected = vec![ann, bob];
    expected.sort_unstable();
    assert_eq!((first.len(), seen), (1, expected));
}

#[tokio::test]
async fn a_stranger_does_not_learn_which_workspaces_there_are() {
    let w = World::new().await;
    let (ann, open) = w.workspace("ann").await;
    let (_, closed) = w.workspace("bob").await;
    w.suspend(closed).await;
    let nowhere = ScopeId::from_uuid(kit_db::new_id());
    let eve = w.person("eve").await;
    for shop in [open, closed, nowhere] {
        let done = update(&w, shop, eve, ann, role("agent")).await;
        assert_eq!(refusal(done), "forbidden");
        assert_eq!(refusal(remove(&w, shop, eve, ann).await), "forbidden");
        assert_eq!(
            refusal(remove(&w, shop, eve, eve).await),
            "member_not_found"
        );
        let invited = w.invite(shop, eve, mail("new", "agent", &[])).await;
        assert_eq!(refusal(invited), "forbidden");
        let mut tx = w.begin().await;
        let taken = w
            .tenancy
            .transfer_ownership(&mut tx, shop, eve, eve, true)
            .await;
        assert_eq!(refusal(taken), "forbidden");
    }
}

#[tokio::test]
async fn a_name_that_left_the_catalog_does_not_stand_in_the_way() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let bob = w
        .member(shop, "bob", "custom", &["gone", "keys", "read"])
        .await;
    let member = update(&w, shop, ann, bob, role("custom")).await.unwrap();
    assert_eq!(member.permissions, ["read"]);
    let stored =
        "SELECT cardinality(permissions)::bigint FROM tenancy.members WHERE role = 'custom'";
    assert_eq!(w.count(stored).await, 1);
    // A list that asks for it now is refused.
    let asked = update(&w, shop, ann, bob, list(None, &["gone"])).await;
    assert_eq!(refusal(asked), "cannot_grant");
}

#[tokio::test]
async fn a_hook_that_fails_ends_the_change() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let bob = w.member(shop, "bob", "agent", &[]).await;
    w.hooks
        .broken
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let failed = remove(&w, shop, ann, bob).await;
    assert!(matches!(failed, Err(TenancyError::Port(_))));
    assert_eq!(w.role(shop, bob).await.as_deref(), Some("agent"));
}

#[tokio::test]
async fn the_time_of_a_hand_over_is_when_it_got_the_lock() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let bob = w.member(shop, "bob", "agent", &[]).await;
    let mut tx = w.begin().await;
    let started: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT now()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    w.tenancy
        .transfer_ownership(&mut tx, shop, ann, bob, true)
        .await
        .unwrap();
    let found = w.tenancy.workspace(&mut tx, shop).await.unwrap().unwrap();
    assert!(found.ownership_changed_at.unwrap() > started);
}
