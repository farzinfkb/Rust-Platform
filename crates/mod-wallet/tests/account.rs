//! What the wallet says when an account is deleted or exported, and the entries it hands to a host's
//! own monitoring.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::time::Duration;

use chrono::Utc;
use kit_db::{Uuid, sqlx, testing::TestDb};
use kit_money::{Currency, Money};
use mod_wallet::health::large_entries;
use mod_wallet::{AccountDataService, CreditLineService, WalletService};
use ports::Subject;
use ports::account::{AccountDataPort, DeletionBlocker};
use ports::wallet::{CreditLinePort, Movement, WalletPort};

fn mv(kind: &'static str, key: &str) -> Movement {
    Movement {
        kind,
        subject: Subject::new("invoice", Uuid::nil()),
        actor: None,
        reason: None,
        idempotency_key: key.into(),
    }
}

async fn db() -> TestDb {
    TestDb::new(&[&mod_wallet::MIGRATIONS]).await
}

async fn credit(t: &TestDb, user: Uuid, amount: Money, key: &str) {
    let mut tx = t.db().pool().begin().await.expect("tx");
    WalletService
        .credit(&mut tx, user, amount, mv("topup", key))
        .await
        .expect("credit");
    tx.commit().await.expect("commit");
}

async fn blocker(t: &TestDb, user: Uuid) -> Option<DeletionBlocker> {
    let mut tx = t.db().pool().begin().await.expect("tx");
    let found = AccountDataService
        .deletion_blocker(&mut tx, user)
        .await
        .expect("blocker");
    tx.commit().await.expect("commit");
    found
}

#[tokio::test]
async fn money_on_either_side_blocks_a_deletion() {
    let t = db().await;
    assert!(blocker(&t, Uuid::now_v7()).await.is_none());

    let saver = Uuid::now_v7();
    credit(&t, saver, Money::new(5, Currency::Usd), "saver").await;
    assert!(matches!(
        blocker(&t, saver).await,
        Some(DeletionBlocker::WalletBalance)
    ));

    // Debt in one currency wins over a balance in the other.
    let debtor = Uuid::now_v7();
    credit(&t, debtor, Money::new(5, Currency::Usd), "debtor").await;
    let mut tx = t.db().pool().begin().await.expect("tx");
    CreditLineService
        .set_limit(&mut tx, debtor, Money::irr(100), Uuid::now_v7(), "test")
        .await
        .expect("limit");
    WalletService
        .debit_on_credit(
            &mut tx,
            debtor,
            Money::irr(40),
            mv("invoice_payment", "debt"),
        )
        .await
        .expect("debit");
    tx.commit().await.expect("commit");
    assert!(matches!(
        blocker(&t, debtor).await,
        Some(DeletionBlocker::ResellerDebt)
    ));
}

#[tokio::test]
async fn a_deletion_waits_for_the_very_first_top_up() {
    let t = db().await;
    let user = Uuid::now_v7();
    let mut top_up = t.db().pool().begin().await.expect("tx");
    WalletService
        .credit(&mut top_up, user, Money::irr(100), mv("topup", "first"))
        .await
        .expect("credit");
    // The account row is not committed yet: the check must wait for it, not see "no wallet".
    let (found, ()) = tokio::join!(blocker(&t, user), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        top_up.commit().await.expect("commit");
    });
    assert!(matches!(found, Some(DeletionBlocker::WalletBalance)));
}

#[tokio::test]
async fn the_data_export_carries_balances_and_own_movements_only() {
    let t = db().await;
    let (user, other) = (Uuid::now_v7(), Uuid::now_v7());
    credit(&t, user, Money::irr(100), "one").await;
    credit(&t, user, Money::irr(50), "two").await;
    credit(&t, other, Money::irr(7), "other").await;
    let mut c = t.db().pool().acquire().await.expect("conn");
    let sections = AccountDataService
        .export(&mut c, user)
        .await
        .expect("export");
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].key, "wallet");
    let data = &sections[0].data;
    assert_eq!(
        data["balances"],
        serde_json::json!([{"currency": "IRR", "balance": 150}])
    );
    let text = data.to_string();
    assert!(text.contains("\"amount\":50") && text.contains("\"amount\":100"));
    assert!(!text.contains("\"amount\":7"), "{text}");
}

#[tokio::test]
async fn large_entries_follow_the_threshold_of_their_currency() {
    let t = db().await;
    let user = Uuid::now_v7();
    let start = Utc::now() - chrono::Duration::minutes(1);
    credit(&t, user, Money::irr(999), "small").await;
    credit(&t, user, Money::irr(1_000), "large").await;
    credit(&t, user, Money::new(1_000, Currency::Usd), "dollars").await;
    let mut tx = t.db().pool().begin().await.expect("tx");
    WalletService
        .debit(
            &mut tx,
            user,
            Money::irr(1_500),
            mv("invoice_payment", "out"),
        )
        .await
        .expect("debit");
    tx.commit().await.expect("commit");

    let mut c = t.db().pool().acquire().await.expect("conn");
    let found = large_entries(&mut c, start, &[("IRR", 1_000)], 10)
        .await
        .expect("entries");
    let amounts: Vec<i64> = found.iter().map(|e| e.amount).collect();
    assert_eq!(amounts, [1_000, -1_500], "oldest first, either direction");
    assert!(found.iter().all(|e| e.user_id == user));
    let next = large_entries(&mut c, found[0].created_at, &[("IRR", 1_000)], 10)
        .await
        .expect("entries");
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].entry_id, found[1].entry_id);
}

#[tokio::test]
async fn an_entry_is_booked_when_it_is_made_not_when_its_transaction_began() {
    let t = db().await;
    let user = Uuid::now_v7();
    let mut early = t.db().pool().begin().await.expect("tx");
    sqlx::query("SELECT now()")
        .execute(&mut *early)
        .await
        .expect("begin");
    credit(&t, user, Money::irr(1), "first").await;
    WalletService
        .credit(&mut early, user, Money::irr(2), mv("topup", "second"))
        .await
        .expect("credit");
    early.commit().await.expect("commit");
    let balances: Vec<i64> = sqlx::query_scalar(
        "SELECT balance_after FROM wallet.entries WHERE balance_after IS NOT NULL ORDER BY created_at",
    )
    .fetch_all(t.db().pool())
    .await
    .expect("entries");
    assert_eq!(balances, [1, 3]);
}
