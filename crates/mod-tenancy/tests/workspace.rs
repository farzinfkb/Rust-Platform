#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! Workspaces, the memberships of a person, and the guard.

mod common;

use common::{World, refusal};
use kit_db::sqlx::{self, Connection as _};
use kit_db::{Uuid, new_id};
use mod_tenancy::{
    ScopeGuard, ScopeId, TenancyError, WorkspaceAccessPort, WorkspacePolicy, WorkspaceReadPort,
    WorkspaceStatus,
};

const OPEN: WorkspacePolicy = WorkspacePolicy {
    max_total: None,
    max_per_creator: None,
    creator_must_own_active: false,
    max_open_invitations: 100,
    invitation_days: 7,
};

#[tokio::test]
async fn the_creator_owns_the_workspace_and_works_in_it() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let mut conn = w.conn().await;
    let found = w.tenancy.workspace(&mut conn, shop).await.unwrap().unwrap();
    assert_eq!(
        (found.name.as_str(), found.created_by),
        ("Corner shop", ann)
    );
    assert_eq!(found.ownership_changed_at, None);
    let me = w.tenancy.me(&mut conn, ann, None).await.unwrap();
    assert!(me.can_create_workspace);
    let [only] = me.memberships.as_slice() else {
        panic!("{me:?}")
    };
    assert_eq!((only.workspace, only.role.as_str()), (shop, "owner"));
    assert_eq!(only.permissions, ["read", "write", "team", "keys"]);
    assert_eq!(w.events().await, ["tenancy.workspace_created"]);
}

#[tokio::test]
async fn the_policy_limits_who_makes_another_one() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let bob = w.person("bob").await;
    let mut tx = w.begin().await;
    let create = async |tenancy: &mod_tenancy::Tenancy, tx: &mut sqlx::PgConnection, who| {
        let mut inner = tx.begin().await.unwrap();
        let made = tenancy.create_workspace(&mut inner, who, " Second ").await;
        inner.rollback().await.unwrap();
        refusal(made)
    };
    assert_eq!(create(&w.tenancy, &mut tx, ann).await, "accepted");
    assert_eq!(create(&w.tenancy, &mut tx, bob).await, "owner_required");
    assert_eq!(
        create(&w.tenancy, &mut tx, new_id()).await,
        "account_inactive"
    );
    assert_eq!(create(&w.limited(OPEN), &mut tx, bob).await, "accepted");

    let one_each = w.limited(WorkspacePolicy {
        max_per_creator: Some(1),
        ..OPEN
    });
    assert_eq!(create(&one_each, &mut tx, ann).await, "workspace_limit");
    assert_eq!(create(&one_each, &mut tx, bob).await, "accepted");
    assert!(
        !one_each
            .me(&mut tx, ann, None)
            .await
            .unwrap()
            .can_create_workspace
    );
    let one = w.limited(WorkspacePolicy {
        max_total: Some(1),
        ..OPEN
    });
    assert_eq!(create(&one, &mut tx, bob).await, "workspace_limit");
    tx.rollback().await.unwrap();

    // An owner of a suspended one does not start afresh.
    w.suspend(shop).await;
    let mut tx = w.begin().await;
    assert_eq!(create(&w.tenancy, &mut tx, ann).await, "owner_required");
    let empty = w.tenancy.found_workspace(&mut tx, ann, "  ").await;
    assert_eq!(refusal(empty), "invalid_name");
}

#[tokio::test]
async fn a_hand_over_gives_no_allowance_back() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let bob = w.member(shop, "bob", "agent", &[]).await;
    let mut tx = w.begin().await;
    w.tenancy
        .transfer_ownership(&mut tx, shop, ann, bob, false)
        .await
        .unwrap();
    let one_each = w.limited(WorkspacePolicy {
        max_per_creator: Some(1),
        ..OPEN
    });
    let again = one_each.create_workspace(&mut tx, ann, "Second").await;
    assert_eq!(refusal(again), "workspace_limit");
}

#[tokio::test]
async fn two_at_the_limit_do_not_both_pass() {
    let w = World::with_policy(WorkspacePolicy {
        max_total: Some(1),
        ..OPEN
    })
    .await;
    let (ann, bob) = (w.person("ann").await, w.person("bob").await);
    let mut first = w.begin().await;
    w.tenancy
        .create_workspace(&mut first, ann, "A")
        .await
        .unwrap();
    let mut second = w.begin().await;
    let (late, ()) = tokio::join!(w.tenancy.create_workspace(&mut second, bob, "B"), async {
        w.test.wait_for_locks(1).await;
        first.commit().await.unwrap();
    });
    assert_eq!(refusal(late), "workspace_limit");
}

#[tokio::test]
async fn only_one_sets_the_server_up() {
    let w = World::new().await;
    let ann = w.person("ann").await;
    let mut first = w.begin().await;
    assert!(w.tenancy.claim_setup(&mut first).await.unwrap());
    let mut second = w.begin().await;
    let (late, ()) = tokio::join!(w.tenancy.claim_setup(&mut second), async {
        w.test.wait_for_locks(1).await;
        w.tenancy
            .found_workspace(&mut first, ann, "A")
            .await
            .unwrap();
        first.commit().await.unwrap();
    });
    assert!(!late.unwrap());
}

#[tokio::test]
async fn a_session_falls_back_to_the_workspace_used_last() {
    let w = World::new().await;
    let (_, first) = w.workspace("ann").await;
    let (_, second) = w.workspace("bob").await;
    let (_, third) = w.workspace("cat").await;
    let user = w.member(first, "dan", "agent", &[]).await;
    w.put(second, user, "agent", &[]).await;
    let mut conn = w.conn().await;
    let mut active = async |current| {
        let found = w.tenancy.active(&mut conn, user, current).await.unwrap();
        found.unwrap().workspace
    };
    // Never chosen: the oldest membership. A chosen one wins, a foreign one counts as none.
    assert_eq!(active(None).await, first);
    assert_eq!(active(Some(second)).await, second);
    assert_eq!(active(Some(third)).await, first);
    let mut other = w.conn().await;
    assert!(
        w.tenancy
            .set_active(&mut other, user, second)
            .await
            .unwrap()
    );
    assert!(!w.tenancy.set_active(&mut other, user, third).await.unwrap());
    assert_eq!(active(None).await, second);
    assert_eq!(active(Some(first)).await, first);
    let me = w.tenancy.me(&mut other, user, Some(first)).await.unwrap();
    let order: Vec<_> = me.memberships.iter().map(|m| m.workspace).collect();
    assert_eq!(order, [first, second]);
}

#[tokio::test]
async fn the_guard_refuses_in_a_fixed_order() {
    let w = World::new().await;
    let (_, shop) = w.workspace("ann").await;
    let (_, closed) = w.workspace("bob").await;
    let user = w.member(shop, "dan", "agent", &[]).await;
    w.put(closed, user, "agent", &[]).await;
    w.suspend(closed).await;
    let guard = ScopeGuard::new(w.tenancy.clone());
    let mut conn = w.conn().await;
    let mut enter = async |user, current, shown| guard.enter(&mut conn, user, current, shown).await;

    let entered = enter(user, Some(shop), Some(shop)).await.unwrap();
    assert_eq!(entered.grant.scope(), shop);
    assert!(!entered.moved);
    assert!(entered.require("read").is_ok());
    assert!(matches!(
        entered.require("write"),
        Err(TenancyError::Forbidden)
    ));
    assert!(entered.require("unknown").is_err());

    // Taken out of the workspace of the session: into another one, but not without a word.
    let foreign = ScopeId::from_uuid(new_id());
    let elsewhere = enter(user, Some(foreign), None).await.unwrap();
    assert!(elsewhere.moved && elsewhere.membership.workspace == shop);

    assert_eq!(refusal(enter(new_id(), None, None).await), "no_workspace");
    assert_eq!(
        refusal(enter(user, Some(shop), Some(closed)).await),
        "workspace_changed"
    );
    assert_eq!(
        refusal(enter(user, Some(closed), Some(shop)).await),
        "workspace_changed"
    );
    assert_eq!(
        refusal(enter(user, Some(closed), Some(closed)).await),
        "workspace_suspended"
    );
}

#[tokio::test]
async fn status_name_and_listing() {
    let w = World::new().await;
    let (_, first) = w.workspace("ann").await;
    let (_, second) = w.workspace("bob").await;
    let (_, third) = w.workspace("cat").await;
    w.suspend(second).await;
    w.events().await;
    let mut conn = w.conn().await;
    let page = w
        .tenancy
        .active_workspaces(&mut conn, None, 1)
        .await
        .unwrap();
    assert_eq!(page, [first]);
    let page = w
        .tenancy
        .active_workspaces(&mut conn, Some(first), 10)
        .await
        .unwrap();
    assert_eq!(page, [third]);

    let suspended = WorkspaceStatus::Suspended;
    assert!(
        !w.tenancy
            .set_status(&mut conn, second, suspended)
            .await
            .unwrap()
    );
    assert!(w.events().await.is_empty());
    let renamed = w.tenancy.rename(&mut conn, first, " کافه ").await.unwrap();
    assert_eq!(renamed.name, "کافه");
    let nowhere = ScopeId::from_uuid(new_id());
    assert_eq!(
        refusal(w.tenancy.rename(&mut conn, nowhere, "x").await),
        "workspace_not_found"
    );
    let status = w.tenancy.set_status(&mut conn, nowhere, suspended).await;
    assert_eq!(refusal(status), "workspace_not_found");

    let port: &dyn WorkspaceReadPort = &w.tenancy;
    assert_eq!(
        port.status(&mut conn, second).await.unwrap(),
        Some(suspended)
    );
    assert_eq!(port.status(&mut conn, nowhere).await.unwrap(), None);
    let owner = w.owner(second).await;
    let role = port.role_of(&mut conn, second, owner).await.unwrap();
    assert_eq!(role.as_deref(), Some("owner"));
    assert_eq!(port.role_of(&mut conn, first, owner).await.unwrap(), None);
}

#[tokio::test]
async fn a_deleted_workspace_leaves_nothing() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let dan = w.member(shop, "dan", "agent", &[]).await;
    w.invite(shop, ann, common::mail("eve", "agent", &[]))
        .await
        .unwrap();
    w.events().await;
    let mut tx = w.begin().await;
    let mut members = w.tenancy.delete_workspace(&mut tx, shop).await.unwrap();
    tx.commit().await.unwrap();
    members.sort_unstable();
    let mut expected: Vec<Uuid> = vec![ann, dan];
    expected.sort_unstable();
    assert_eq!(members, expected);
    for table in ["workspaces", "members", "invitations"] {
        assert_eq!(
            w.count(&format!("SELECT count(*) FROM tenancy.{table}"))
                .await,
            0
        );
    }
    assert_eq!(w.events().await, ["tenancy.workspace_deleted"]);
}

#[tokio::test]
async fn modules_that_act_for_members_ask_what_they_may_do() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let bob = w.member(shop, "bob", "agent", &[]).await;
    let eve = w.member(shop, "eve", "agent", &[]).await;
    let (stranger, _) = w.workspace("joe").await;
    w.set_status(eve, "blocked").await;
    let mut conn = w.conn().await;
    let everyone = [ann, bob, eve, stranger, new_id()];
    let found = w.tenancy.holders(&mut conn, shop, &everyone).await.unwrap();
    assert_eq!(found.len(), 2, "{found:?}");
    let permissions = |who: Uuid| found[&who].permissions.iter().collect::<Vec<_>>();
    assert_eq!(permissions(ann), ["keys", "read", "team", "write"]);
    assert_eq!(permissions(bob), ["read"]);
    assert_eq!(found[&bob].status, WorkspaceStatus::Active);
    let nowhere = ScopeId::from_uuid(new_id());
    let none = w.tenancy.holders(&mut conn, nowhere, &everyone).await;
    assert!(none.unwrap().is_empty());

    w.suspend(shop).await;
    let mut tx = w.begin().await;
    for (workspace, who, known) in [
        (shop, bob, true),
        (shop, eve, false),
        (shop, stranger, false),
        (nowhere, bob, false),
    ] {
        let held = w.tenancy.lock_holder(&mut tx, workspace, who).await;
        let status = held.unwrap().map(|holder| holder.status);
        assert_eq!(status, known.then_some(WorkspaceStatus::Suspended));
    }

    // Until this transaction ends nobody else gets the workspace.
    let mut other = w.begin().await;
    sqlx::query("SET LOCAL lock_timeout = '200ms'")
        .execute(&mut *other)
        .await
        .unwrap();
    let waits = w.tenancy.lock_holder(&mut other, shop, ann).await;
    assert!(waits.is_err(), "{waits:?}");
}
