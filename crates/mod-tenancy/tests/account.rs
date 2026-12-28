#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

//! Deletion and export of an account, and the tables seen from a tenant transaction.

mod common;

use common::{CATALOG, People, World, mail, refusal};
use kit_db::sqlx;
use kit_tenant::{TableRegistry, Tenant};
use mod_tenancy::{Acceptor, ScopeGuard, TABLES, Tenancy, WorkspacePolicy, events};
use ports::account::{AccountDataPort, DeletionBlocker};
use std::sync::Arc;

#[tokio::test]
async fn an_owner_is_not_deleted() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let bob = w.member(shop, "bob", "agent", &[]).await;
    let mut conn = w.conn().await;
    let blocker = w.tenancy.deletion_blocker(&mut conn, ann).await.unwrap();
    assert_eq!(blocker, Some(DeletionBlocker::OwnsWorkspace));
    assert_eq!(
        w.tenancy.deletion_blocker(&mut conn, bob).await.unwrap(),
        None
    );
    assert!(w.tenancy.anonymise(&mut conn, ann).await.is_err());
    assert_eq!(w.owner(shop).await, ann);
}

#[tokio::test]
async fn a_deleted_account_leaves_every_workspace() {
    let w = World::new().await;
    let (ann, one) = w.workspace("ann").await;
    let (_, two) = w.workspace("bob").await;
    let sent = w.invite(one, ann, mail("eve", "admin", &[])).await.unwrap();
    let eve = w.person("eve").await;
    let mut tx = w.begin().await;
    w.tenancy
        .accept_invitation(&mut tx, sent.token.expose(), Acceptor::New(eve))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    w.put(two, eve, "agent", &[]).await;
    let theirs = w.invite(one, eve, mail("fay", "agent", &[])).await.unwrap();

    let mut conn = w.conn().await;
    let sections = w.tenancy.export(&mut conn, eve).await.unwrap();
    assert_eq!(sections[0].key, "workspaces");
    assert_eq!(sections[0].data["rows"].as_array().unwrap().len(), 2);
    assert_eq!(sections[0].data["rows"][0]["role"], "admin");
    // Twice: a repeated deletion does no harm.
    for _ in 0..2 {
        let mut tx = w.begin().await;
        w.tenancy.anonymise(&mut tx, eve).await.unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(
        (w.role(one, eve).await, w.role(two, eve).await),
        (None, None)
    );
    let mut both = vec![one, two];
    both.sort_unstable();
    assert_eq!(*w.hooks.left.lock().unwrap(), [(eve, both)]);
    let dead = w
        .tenancy
        .preview_invitation(&mut conn, theirs.token.expose())
        .await;
    assert_eq!(refusal(dead), "invitation_invalid");
    let held = "SELECT count(*) FROM tenancy.invitations WHERE email = 'eve@example.test'";
    assert_eq!(w.count(held).await, 0);
}

#[tokio::test]
async fn events_wait_until_they_are_asked_for() {
    let w = World::new().await;
    let ann = w.person("ann").await;
    let quiet = Tenancy::new(CATALOG, WorkspacePolicy::default(), Arc::new(People)).unwrap();
    let mut conn = w.conn().await;
    quiet
        .found_workspace(&mut conn, ann, "Quiet")
        .await
        .unwrap();
    assert!(w.events().await.is_empty());
    let mut kinds = events::ALL.to_vec();
    kinds.sort_unstable();
    kinds.dedup();
    assert!(kinds.len() == 8 && kinds.iter().all(|kind| kind.starts_with("tenancy.")));
}

#[tokio::test]
async fn whoever_was_removed_meanwhile_does_not_leave_twice() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let bob = w.member(shop, "bob", "agent", &[]).await;
    let mut first = w.begin().await;
    w.tenancy
        .remove_member(&mut first, shop, ann, bob)
        .await
        .unwrap();
    let mut second = w.begin().await;
    let (late, ()) = tokio::join!(w.tenancy.anonymise(&mut second, bob), async {
        w.test.wait_for_locks(1).await;
        first.commit().await.unwrap();
    });
    late.unwrap();
    second.commit().await.unwrap();
    assert_eq!(*w.hooks.left.lock().unwrap(), [(bob, vec![shop])]);
}

#[tokio::test]
async fn nobody_joins_or_inherits_while_their_account_is_deleted() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let bob = w.member(shop, "bob", "agent", &[]).await;
    let sent = w
        .invite(shop, ann, mail("eve", "agent", &[]))
        .await
        .unwrap();
    let eve = w.person("eve").await;
    for (user, joins) in [(eve, true), (bob, false)] {
        let mut deletion = w.begin().await;
        w.lock_person(&mut deletion, user).await;
        let mut other = w.begin().await;
        let late = async {
            if joins {
                let who = Acceptor::Existing(user);
                let done = w
                    .tenancy
                    .accept_invitation(&mut other, sent.token.expose(), who);
                refusal(done.await)
            } else {
                let done = w
                    .tenancy
                    .transfer_ownership(&mut other, shop, ann, user, true);
                refusal(done.await)
            }
        };
        let (late, ()) = tokio::join!(late, async {
            w.test.wait_for_locks(1).await;
            w.tenancy.anonymise(&mut deletion, user).await.unwrap();
            sqlx::query("UPDATE people SET status = 'deleted' WHERE id = $1")
                .bind(user)
                .execute(&mut *deletion)
                .await
                .unwrap();
            deletion.commit().await.unwrap();
        });
        let expected = if joins {
            "account_inactive"
        } else {
            // They are no member any more either, and that is told first.
            "member_not_found"
        };
        assert_eq!(late, expected);
        assert_eq!(w.role(shop, user).await, None);
    }
    assert_eq!(w.owner(shop).await, ann);
}

/// Drops the role after the database that grants to it.
struct Role(String, sqlx::postgres::PgConnectOptions);

impl Role {
    async fn drop(self) {
        use sqlx::Connection as _;
        let mut conn = sqlx::PgConnection::connect_with(&self.1).await.unwrap();
        let sql = format!("DROP ROLE IF EXISTS \"{}\"", self.0);
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut conn)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_tenant_transaction_reads_none_of_the_tables() {
    let w = World::new().await;
    let (ann, shop) = w.workspace("ann").await;
    let admin: sqlx::postgres::PgConnectOptions =
        kit_db::database_url(true).unwrap().parse().unwrap();
    let role = Role(format!("mt_{}", kit_db::new_id().simple()), admin);
    let tenant = Tenant::install_with_role(w.test.db(), &role.0)
        .await
        .unwrap();
    let registry = TableRegistry::new(&[TABLES]).unwrap();
    let problems = tenant
        .check_registry(&registry, &["tenancy"])
        .await
        .unwrap();
    assert!(problems.is_empty(), "{problems:#?}");

    let guard = ScopeGuard::new(w.tenancy.clone());
    let mut conn = w.conn().await;
    let entered = guard.enter(&mut conn, ann, None, None).await.unwrap();
    let mut tx = tenant.begin(&entered.grant).await.unwrap();
    let scope: kit_db::Uuid = sqlx::query_scalar("SELECT kit.current_scope()")
        .fetch_one(tx.conn())
        .await
        .unwrap();
    assert_eq!(scope, shop.as_uuid());
    let read = sqlx::query("SELECT 1 FROM tenancy.members")
        .execute(tx.conn())
        .await;
    assert!(read.is_err());
    drop((tx, conn));
    w.test.cleanup().await;
    role.drop().await;
}
