#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! Invitations from being sent to being used.

mod common;

use common::{World, address, mail, refusal};
use kit_db::{Batches, Uuid, new_id};
use mod_tenancy::{
    Accepted, Acceptor, Delivery, MemberPatch, NewInvitation, ScopeId, TenancyError,
    WorkspacePolicy, prune_invitations,
};
use std::time::Duration;

async fn accept(w: &World, token: &str, acceptor: Acceptor) -> Result<Accepted, TenancyError> {
    let mut tx = w.begin().await;
    let done = w
        .tenancy
        .accept_invitation(&mut tx, token, acceptor)
        .await?;
    tx.commit().await.unwrap();
    Ok(done)
}

/// The token of an invitation that the owner sends.
async fn token(w: &World, shop: ScopeId, owner: Uuid, new: NewInvitation) -> String {
    let made = w.invite(shop, owner, new).await.unwrap();
    made.token.expose().to_owned()
}

#[tokio::test]
async fn who_may_invite_whom() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let admin = w.member(shop, "admin", "admin", &[]).await;
    let agent = w.member(shop, "agent", "agent", &[]).await;
    let link = |role| NewInvitation {
        delivery: Delivery::Link,
        ..mail("new", role, &[])
    };
    for (actor, new, expected) in [
        (agent, mail("new", "agent", &[]), "forbidden"),
        (admin, mail("new", "owner", &[]), "cannot_grant"),
        (ann, mail("new", "captain", &[]), "cannot_grant"),
        (ann, mail("new", "custom", &["keys"]), "cannot_grant"),
        (ann, mail("new", "agent", &["read"]), "only_custom_has_list"),
        (ann, link("owner"), "email_required"),
        (ann, mail("agent", "agent", &[]), "already_member"),
        (ann, mail("Loud", "agent", &[]), "invalid_email"),
        (admin, link("agent"), "accepted"),
        (ann, mail("new", "agent", &[]), "invitation_open"),
    ] {
        let label = format!("{new:?}");
        assert_eq!(
            refusal(w.invite(shop, actor, new).await),
            expected,
            "{label}"
        );
    }
    w.suspend(shop).await;
    let late = w.invite(shop, ann, mail("late", "agent", &[])).await;
    assert_eq!(refusal(late), "workspace_suspended");
}

#[tokio::test]
async fn a_new_account_joins_and_the_link_works_once() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let made = w
        .invite(shop, ann, mail("eve", "custom", &["write", "read"]))
        .await
        .unwrap();
    let token = made.token.expose().to_owned();
    assert_eq!(token.len(), 64);
    let shown = format!("{made:?}");
    assert!(
        !shown.contains(&token) && !shown.contains("eve@"),
        "{shown}"
    );
    let stored = format!(
        "SELECT count(*) FROM tenancy.invitations WHERE to_jsonb(invitations)::text LIKE '%{token}%'"
    );
    assert_eq!(w.count(&stored).await, 0);

    let mut conn = w.conn().await;
    let preview = w
        .tenancy
        .preview_invitation(&mut conn, &token)
        .await
        .unwrap();
    assert_eq!((preview.workspace, preview.email), (shop, address("eve")));
    assert_eq!(preview.permissions, ["read", "write"]);
    drop(conn);
    w.events().await;

    let eve = w.person("eve").await;
    let done = accept(&w, &token, Acceptor::New(eve)).await.unwrap();
    assert!(done.joined && done.confirms_address);
    assert_eq!(done.role, "custom");
    assert_eq!(w.role(shop, eve).await.as_deref(), Some("custom"));
    assert_eq!(w.events().await, ["tenancy.member_added"]);
    assert_eq!(
        refusal(accept(&w, &token, Acceptor::Existing(eve)).await),
        "invitation_invalid"
    );
}

#[tokio::test]
async fn a_rollback_leaves_the_invitation_open() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let token = token(&w, shop, ann, mail("eve", "agent", &[])).await;
    let eve = w.person("eve").await;
    let mut tx = w.begin().await;
    w.tenancy
        .accept_invitation(&mut tx, &token, Acceptor::New(eve))
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(accept(&w, &token, Acceptor::New(eve)).await.is_ok());
}

#[tokio::test]
async fn only_the_invited_person_accepts() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let link = NewInvitation {
        delivery: Delivery::Link,
        ..mail("eve", "agent", &[])
    };
    let token = token(&w, shop, ann, link).await;
    let (eve, mallory) = (w.person("eve").await, w.person("mallory").await);
    let silent = w.person("silent").await;
    w.exec(&format!(
        "UPDATE people SET email = NULL WHERE id = '{silent}'"
    ))
    .await;
    let blocked = w.person("blocked").await;
    w.exec(&format!(
        "UPDATE people SET status = 'blocked' WHERE id = '{blocked}'"
    ))
    .await;
    for (acceptor, expected) in [
        (Acceptor::Existing(mallory), "invitation_email_mismatch"),
        // The address is confirmed for eve already.
        (Acceptor::New(mallory), "invitation_email_mismatch"),
        (Acceptor::Existing(silent), "identity_unconfirmed"),
        (Acceptor::Existing(blocked), "account_inactive"),
        (Acceptor::Existing(new_id()), "account_inactive"),
    ] {
        assert_eq!(refusal(accept(&w, &token, acceptor).await), expected);
    }
    let done = accept(&w, &token, Acceptor::Existing(eve)).await.unwrap();
    assert!(done.joined && !done.confirms_address);
}

#[tokio::test]
async fn links_that_do_not_work_all_answer_alike() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let admin = w.member(shop, "admin", "admin", &[]).await;
    let eve = w.person("eve").await;
    let invalid = async |token: &str| {
        let mut conn = w.conn().await;
        let shown = w.tenancy.preview_invitation(&mut conn, token).await;
        assert_eq!(refusal(shown), "invitation_invalid");
        let used = accept(&w, token, Acceptor::Existing(eve)).await;
        assert_eq!(refusal(used), "invitation_invalid");
    };
    invalid("").await;
    invalid(&"0".repeat(64)).await;

    let made = w
        .invite(shop, ann, mail("eve", "agent", &[]))
        .await
        .unwrap();
    let mut conn = w.conn().await;
    w.tenancy
        .revoke_invitation(&mut conn, shop, admin, made.invitation.id)
        .await
        .unwrap();
    invalid(made.token.expose()).await;
    let again = w
        .tenancy
        .revoke_invitation(&mut conn, shop, ann, made.invitation.id)
        .await;
    assert_eq!(refusal(again), "invitation_not_found");

    let expired = token(&w, shop, ann, mail("eve", "agent", &[])).await;
    w.exec("UPDATE tenancy.invitations SET expires_at = now()")
        .await;
    invalid(&expired).await;

    // Rights that went another way than through the service, such as a preset that shrank.
    let orphaned = token(&w, shop, admin, mail("eve", "agent", &[])).await;
    w.exec(&format!(
        "UPDATE tenancy.members SET role = 'agent' WHERE user_id = '{admin}'"
    ))
    .await;
    invalid(&orphaned).await;
}

#[tokio::test]
async fn sending_again_replaces_the_link_and_who_answers_for_it() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let admin = w.member(shop, "admin", "admin", &[]).await;
    let lead = w.member(shop, "lead", "custom", &["read", "team"]).await;
    let eve = w.person("eve").await;
    let first = w
        .invite(shop, admin, mail("eve", "admin", &[]))
        .await
        .unwrap();
    let id = first.invitation.id;
    w.exec("UPDATE tenancy.invitations SET expires_at = now()")
        .await;
    let mut conn = w.conn().await;
    let refused = w
        .tenancy
        .resend_invitation(&mut conn, shop, lead, id, Delivery::Email)
        .await;
    assert_eq!(refusal(refused), "cannot_grant");
    let refused = w.tenancy.revoke_invitation(&mut conn, shop, lead, id).await;
    assert_eq!(refusal(refused), "cannot_grant");
    let second = w
        .tenancy
        .resend_invitation(&mut conn, shop, ann, id, Delivery::Link)
        .await
        .unwrap();
    assert_eq!(
        (second.invitation.id, second.invitation.invited_by),
        (id, ann)
    );
    // The first sender goes; the invitation stays.
    w.tenancy
        .remove_member(&mut conn, shop, ann, admin)
        .await
        .unwrap();
    let old = accept(&w, first.token.expose(), Acceptor::Existing(eve)).await;
    assert_eq!(refusal(old), "invitation_invalid");
    let done = accept(&w, second.token.expose(), Acceptor::Existing(eve))
        .await
        .unwrap();
    assert!(!done.confirms_address);
}

#[tokio::test]
async fn a_member_keeps_the_role_they_have() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let token = token(&w, shop, ann, mail("eve", "admin", &[])).await;
    let eve = w.member(shop, "eve", "agent", &[]).await;
    let done = accept(&w, &token, Acceptor::Existing(eve)).await.unwrap();
    assert_eq!((done.joined, done.role.as_str()), (false, "agent"));
    assert_eq!(w.role(shop, eve).await.as_deref(), Some("agent"));
}

#[tokio::test]
async fn an_invited_owner_takes_over() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let offer = NewInvitation {
        keep_previous_owner: true,
        ..mail("eve", "owner", &[])
    };
    let token = token(&w, shop, ann, offer).await;
    let eve = w.person("eve").await;
    let done = accept(&w, &token, Acceptor::New(eve)).await.unwrap();
    assert_eq!(
        (done.role.as_str(), done.handover.changed),
        ("owner", vec![ann, eve])
    );
    assert_eq!(w.owner(shop).await, eve);
    assert_eq!(w.role(shop, ann).await.as_deref(), Some("admin"));

    // Without the wish to stay the owner is out.
    let offer = w
        .invite(shop, eve, mail("fay", "owner", &[]))
        .await
        .unwrap();
    let fay = w.person("fay").await;
    let done = accept(&w, offer.token.expose(), Acceptor::New(fay))
        .await
        .unwrap();
    assert_eq!(
        (done.handover.changed, done.handover.released),
        (vec![eve, fay], vec![eve])
    );
    assert_eq!(w.role(shop, eve).await, None);
}

#[tokio::test]
async fn a_suspended_workspace_takes_nobody_in() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let made = w
        .invite(shop, ann, mail("eve", "agent", &[]))
        .await
        .unwrap();
    let eve = w.person("eve").await;
    w.suspend(shop).await;
    let used = accept(&w, made.token.expose(), Acceptor::Existing(eve)).await;
    assert_eq!(refusal(used), "workspace_suspended");
    let mut conn = w.conn().await;
    let shown = w
        .tenancy
        .preview_invitation(&mut conn, made.token.expose())
        .await;
    assert_eq!(refusal(shown), "workspace_suspended");
    w.tenancy
        .revoke_invitation(&mut conn, shop, ann, made.invitation.id)
        .await
        .unwrap();
}

#[tokio::test]
async fn open_invitations_are_limited() {
    let policy = WorkspacePolicy {
        max_open_invitations: 1,
        ..WorkspacePolicy::default()
    };
    let w = World::with_policy(policy).await;
    let (ann, shop) = w.workspace("ann").await;
    let first = w
        .invite(shop, ann, mail("one", "agent", &[]))
        .await
        .unwrap();
    let full = w.invite(shop, ann, mail("two", "agent", &[])).await;
    assert_eq!(refusal(full), "invitation_limit");
    // Its own place does not count against it; an expired one takes none.
    let id = first.invitation.id;
    let mut conn = w.conn().await;
    w.tenancy
        .resend_invitation(&mut conn, shop, ann, id, Delivery::Email)
        .await
        .unwrap();
    w.exec("UPDATE tenancy.invitations SET expires_at = now()")
        .await;
    w.invite(shop, ann, mail("two", "agent", &[]))
        .await
        .unwrap();
    let full = w
        .tenancy
        .resend_invitation(&mut conn, shop, ann, id, Delivery::Email)
        .await;
    assert_eq!(refusal(full), "invitation_limit");
}

#[tokio::test]
async fn a_link_is_used_by_one_of_two_at_once() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let token = token(&w, shop, ann, mail("eve", "agent", &[])).await;
    let eve = w.person("eve").await;
    let mut first = w.begin().await;
    w.tenancy
        .accept_invitation(&mut first, &token, Acceptor::Existing(eve))
        .await
        .unwrap();
    let mut second = w.begin().await;
    let (late, ()) = tokio::join!(
        w.tenancy
            .accept_invitation(&mut second, &token, Acceptor::Existing(eve)),
        async {
            w.test.wait_for_locks(1).await;
            first.commit().await.unwrap();
        }
    );
    assert_eq!(refusal(late), "invitation_invalid");
}

#[tokio::test]
async fn whoever_loses_their_rights_meanwhile_lets_nobody_in() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let admin = w.member(shop, "admin", "admin", &[]).await;
    let token = token(&w, shop, admin, mail("eve", "agent", &[])).await;
    let eve = w.person("eve").await;
    let mut first = w.begin().await;
    let demote = MemberPatch {
        role: Some("agent".to_owned()),
        permissions: None,
    };
    w.tenancy
        .update_member(&mut first, shop, ann, admin, demote)
        .await
        .unwrap();
    let mut second = w.begin().await;
    let (late, ()) = tokio::join!(
        w.tenancy
            .accept_invitation(&mut second, &token, Acceptor::Existing(eve)),
        async {
            w.test.wait_for_locks(1).await;
            first.commit().await.unwrap();
        }
    );
    assert_eq!(refusal(late), "invitation_invalid");
}

#[tokio::test]
async fn old_invitations_are_pruned() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    w.invite(shop, ann, mail("old", "agent", &[]))
        .await
        .unwrap();
    w.exec("UPDATE tenancy.invitations SET expires_at = now() - interval '31 days'")
        .await;
    w.invite(shop, ann, mail("new", "agent", &[]))
        .await
        .unwrap();
    let month = Duration::from_secs(30 * 86_400);
    prune_invitations(w.test.db().pool(), month, Batches::new(100, 10))
        .await
        .unwrap();
    assert_eq!(w.count("SELECT count(*) FROM tenancy.invitations").await, 1);
}

#[tokio::test]
async fn an_invitation_rests_while_its_sender_is_blocked() {
    let w = World::new().await;
    let (_, shop) = w.workspace("ann").await;
    let admin = w.member(shop, "admin", "admin", &[]).await;
    let token = token(&w, shop, admin, mail("eve", "admin", &[])).await;
    let eve = w.person("eve").await;
    w.set_status(admin, "blocked").await;
    let mut conn = w.conn().await;
    let shown = w.tenancy.preview_invitation(&mut conn, &token).await;
    assert_eq!(refusal(shown), "invitation_invalid");
    let used = accept(&w, &token, Acceptor::Existing(eve)).await;
    assert_eq!(refusal(used), "invitation_invalid");
    w.set_status(admin, "active").await;
    assert!(accept(&w, &token, Acceptor::Existing(eve)).await.is_ok());
}

#[tokio::test]
async fn an_account_with_another_address_is_not_new() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let token = token(&w, shop, ann, mail("eve", "agent", &[])).await;
    // Nobody has the invited address yet.
    let mallory = w.person("mallory").await;
    let used = accept(&w, &token, Acceptor::New(mallory)).await;
    assert_eq!(refusal(used), "invitation_email_mismatch");
    w.exec(&format!(
        "UPDATE people SET email = NULL WHERE id = '{mallory}'"
    ))
    .await;
    assert!(accept(&w, &token, Acceptor::New(mallory)).await.is_ok());
}

#[tokio::test]
async fn an_invitation_works_for_the_days_of_the_policy() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    for (days, expected) in [(0, 1), (7, 7), (200, 90)] {
        let tenancy = w.limited(WorkspacePolicy {
            invitation_days: days,
            ..WorkspacePolicy::default()
        });
        let mut tx = w.begin().await;
        let made = tenancy
            .invite(&mut tx, shop, ann, mail("eve", "agent", &[]))
            .await
            .unwrap()
            .invitation;
        assert_eq!((made.expires_at - made.created_at).num_days(), expected);
    }
}

#[tokio::test]
async fn two_invitations_at_the_limit_do_not_both_pass() {
    let policy = WorkspacePolicy {
        max_open_invitations: 1,
        ..WorkspacePolicy::default()
    };
    let w = World::with_policy(policy).await;
    let (ann, shop) = w.workspace("ann").await;
    let mut first = w.begin().await;
    w.tenancy
        .invite(&mut first, shop, ann, mail("one", "agent", &[]))
        .await
        .unwrap();
    let mut second = w.begin().await;
    let (late, ()) = tokio::join!(
        w.tenancy
            .invite(&mut second, shop, ann, mail("two", "agent", &[])),
        async {
            w.test.wait_for_locks(1).await;
            first.commit().await.unwrap();
        }
    );
    assert_eq!(refusal(late), "invitation_limit");
}

#[tokio::test]
async fn an_error_of_the_database_shows_no_address() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    w.exec("ALTER TABLE tenancy.invitations ADD CHECK (email <> 'eve@example.test')")
        .await;
    let failed = w.invite(shop, ann, mail("eve", "agent", &[])).await;
    let error = failed.unwrap_err();
    assert!(matches!(error, TenancyError::Db(_)));
    let shown = format!("{error} {error:?}");
    assert!(!shown.contains("eve@"), "{shown}");
    assert!(std::error::Error::source(&error).is_none());
}
