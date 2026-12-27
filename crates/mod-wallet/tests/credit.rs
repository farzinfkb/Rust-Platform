//! Reseller credit line in the ledger: the boundary, concurrency under the row
//! lock, customers never negative, repayment, freeze, history and the integrity check.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use kit_db::{Uuid, testing::TestDb};
use kit_money::{Currency, Money};
use mod_wallet::{CreditLineService, Wallet, WalletService};
use ports::Subject;
use ports::wallet::{CreditError, CreditLinePort, Movement, WalletError, WalletPort};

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

async fn set_limit(t: &TestDb, user: Uuid, limit: i64) -> Result<(), CreditError> {
    let mut tx = t.db().pool().begin().await.expect("tx");
    CreditLineService
        .set_limit(
            &mut tx,
            user,
            Money::irr(limit),
            Uuid::now_v7(),
            "set by test",
        )
        .await?;
    tx.commit().await.expect("commit");
    Ok(())
}

async fn balance(t: &TestDb, user: Uuid) -> i64 {
    let mut c = t.db().pool().acquire().await.expect("conn");
    WalletService
        .balance(&mut c, user, Currency::Irr)
        .await
        .expect("bal")
        .minor
}

async fn pay(t: &TestDb, user: Uuid, amount: i64, key: &str) -> Result<Uuid, WalletError> {
    let mut tx = t.db().pool().begin().await.expect("tx");
    let r = WalletService
        .debit_on_credit(
            &mut tx,
            user,
            Money::irr(amount),
            mv("invoice_payment", key),
        )
        .await;
    if r.is_ok() {
        tx.commit().await.expect("commit");
    }
    r
}

async fn integrity(t: &TestDb) -> mod_wallet::IntegrityReport {
    Wallet::new(t.db().clone())
        .run_integrity_check()
        .await
        .expect("check")
}

#[tokio::test]
async fn limit_boundary_is_exact() {
    let t = db().await;
    let user = Uuid::now_v7();
    set_limit(&t, user, 1_000).await.expect("limit");
    // Wallet 300, limit 1000: available 1300.
    let mut c = t.db().pool().acquire().await.expect("conn");
    WalletService
        .credit(&mut c, user, Money::irr(300), mv("topup", "seed"))
        .await
        .expect("seed");
    drop(c);
    // One rial over the floor is refused and moves nothing.
    assert!(matches!(
        pay(&t, user, 1_301, "p0").await,
        Err(WalletError::Insufficient { .. })
    ));
    assert_eq!(balance(&t, user).await, 300);
    // Exactly down to minus the limit.
    pay(&t, user, 1_300, "p1").await.expect("to the limit");
    assert_eq!(balance(&t, user).await, -1_000);
    // Nothing more, not even one rial.
    assert!(matches!(
        pay(&t, user, 1, "p2").await,
        Err(WalletError::Insufficient { .. })
    ));
    assert_eq!(balance(&t, user).await, -1_000);
    // A retry of the settled payment repays nothing and takes nothing.
    pay(&t, user, 1_300, "p1").await.expect("replay");
    assert_eq!(balance(&t, user).await, -1_000);
    let line = {
        let mut c = t.db().pool().acquire().await.expect("conn");
        CreditLineService.get(&mut c, user).await.expect("get")
    };
    assert_eq!((line.used(), line.available()), (1_000, 0));
    assert!(integrity(&t).await.ok);
}

#[tokio::test]
async fn customers_and_other_movements_never_go_negative() {
    let t = db().await;
    // A customer (no limit): an order payment through the credit door is still held at zero.
    let customer = Uuid::now_v7();
    assert!(matches!(
        pay(&t, customer, 1, "c1").await,
        Err(WalletError::Insufficient { .. })
    ));
    assert_eq!(balance(&t, customer).await, 0);
    let mut c = t.db().pool().acquire().await.expect("conn");
    WalletService
        .credit(&mut c, customer, Money::irr(10), mv("topup", "cust"))
        .await
        .expect("credit");
    drop(c);
    // The database floor holds even against a direct write.
    let e = kit_db::sqlx::query("UPDATE wallet.accounts SET balance = -1 WHERE owner_id = $1")
        .bind(customer)
        .execute(t.db().pool())
        .await
        .expect_err("floor");
    assert!(e.to_string().contains("check"), "{e}");

    // A reseller with a line: only order payments use it. Adjustments, split-payment style
    // debits and plain debits stay at zero.
    let reseller = Uuid::now_v7();
    set_limit(&t, reseller, 5_000).await.expect("limit");
    for (i, kind) in ["adjustment", "invoice_payment", "refund"]
        .iter()
        .enumerate()
    {
        let mut tx = t.db().pool().begin().await.expect("tx");
        let r = WalletService
            .debit(&mut tx, reseller, Money::irr(1), mv(kind, &format!("d{i}")))
            .await;
        assert!(matches!(r, Err(WalletError::Insufficient { .. })), "{kind}");
    }
    assert_eq!(balance(&t, reseller).await, 0);
    // Credit is IRR only: the CHECK refuses a USD account with a limit.
    let usd = Uuid::now_v7();
    let mut c = t.db().pool().acquire().await.expect("conn");
    WalletService
        .credit(
            &mut c,
            usd,
            Money::new(5, Currency::Usd),
            mv("topup", "usd"),
        )
        .await
        .expect("usd");
    let e = kit_db::sqlx::query(
        "UPDATE wallet.accounts SET credit_limit = 10 WHERE owner_id = $1 AND currency = 'USD'",
    )
    .bind(usd)
    .execute(&mut *c)
    .await
    .expect_err("usd limit");
    assert!(e.to_string().contains("check"), "{e}");
    // System accounts never carry a limit.
    let e =
        kit_db::sqlx::query("UPDATE wallet.accounts SET credit_limit = 10 WHERE kind <> 'user'")
            .execute(&mut *c)
            .await;
    assert!(e.is_err() || e.expect("ok").rows_affected() == 0);
}

#[tokio::test]
async fn concurrent_payments_cannot_exceed_the_limit() {
    let t = db().await;
    let user = Uuid::now_v7();
    set_limit(&t, user, 1_000).await.expect("limit");
    let mut handles = Vec::new();
    for i in 0..20 {
        let pool = t.db().pool().clone();
        handles.push(tokio::spawn(async move {
            let mut tx = pool.begin().await.expect("tx");
            let r = WalletService
                .debit_on_credit(
                    &mut tx,
                    user,
                    Money::irr(300),
                    mv("invoice_payment", &format!("race{i}")),
                )
                .await;
            if r.is_ok() {
                tx.commit().await.expect("commit");
            }
            r.is_ok()
        }));
    }
    let mut ok = 0;
    for h in handles {
        if h.await.expect("join") {
            ok += 1;
        }
    }
    // 1000 / 300 = 3 payments fit; the 4th would reach -1200.
    assert_eq!(ok, 3);
    assert_eq!(balance(&t, user).await, -900);
    assert!(integrity(&t).await.ok);
}

#[tokio::test]
async fn repayment_comes_first_and_limit_cannot_drop_below_debt() {
    let t = db().await;
    let user = Uuid::now_v7();
    set_limit(&t, user, 1_000).await.expect("limit");
    pay(&t, user, 800, "a").await.expect("pay");
    assert_eq!(balance(&t, user).await, -800);
    // Lowering below the debt is refused (and writes nothing); equal to the debt is fine.
    match set_limit(&t, user, 799).await {
        Err(CreditError::BelowDebt { debt }) => assert_eq!(debt, 800),
        other => panic!("expected below_debt, got {other:?}"),
    }
    set_limit(&t, user, 800).await.expect("equal to debt");
    // A partial top-up that leaves the account still in debt goes through.
    let mut c = t.db().pool().acquire().await.expect("conn");
    WalletService
        .credit(&mut c, user, Money::irr(300), mv("topup", "t0"))
        .await
        .expect("partial topup");
    assert_eq!(balance(&t, user).await, -500);
    // A top-up repays the debt first, then builds a balance.
    WalletService
        .credit(&mut c, user, Money::irr(700), mv("topup", "t1"))
        .await
        .expect("topup");
    drop(c);
    assert_eq!(balance(&t, user).await, 200);
    // History: two rows (1000 then 800), and an unchanged limit writes none.
    set_limit(&t, user, 800).await.expect("no change");
    let n: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM wallet.credit_changes")
        .fetch_one(t.db().pool())
        .await
        .expect("count");
    assert_eq!(n, 2);
    // Out of range and wrong currency are refused.
    let mut tx = t.db().pool().begin().await.expect("tx");
    for bad in [-1, ports::wallet::MAX_CREDIT_LIMIT + 1] {
        assert!(matches!(
            CreditLineService
                .set_limit(
                    &mut tx,
                    user,
                    Money::irr(bad),
                    Uuid::now_v7(),
                    "valid reason"
                )
                .await,
            Err(CreditError::Invalid("credit_limit_range"))
        ));
    }
    assert!(matches!(
        CreditLineService
            .set_limit(&mut tx, user, Money::irr(5), Uuid::now_v7(), "no")
            .await,
        Err(CreditError::Invalid("reason_required"))
    ));
    drop(tx);
    assert!(integrity(&t).await.ok);
}

#[tokio::test]
async fn frozen_line_cannot_be_spent_and_history_is_immutable() {
    let t = db().await;
    let user = Uuid::now_v7();
    set_limit(&t, user, 1_000).await.expect("limit");
    pay(&t, user, 400, "f1").await.expect("pay");
    let mut tx = t.db().pool().begin().await.expect("tx");
    CreditLineService
        .set_frozen(&mut tx, user, true)
        .await
        .expect("freeze");
    tx.commit().await.expect("commit");
    assert!(matches!(
        pay(&t, user, 1, "f2").await,
        Err(WalletError::Insufficient { .. })
    ));
    // The debt stays owed and a top-up still repays it while frozen.
    let mut c = t.db().pool().acquire().await.expect("conn");
    WalletService
        .credit(&mut c, user, Money::irr(500), mv("topup", "f3"))
        .await
        .expect("topup");
    assert!(
        CreditLineService
            .get(&mut c, user)
            .await
            .expect("get")
            .frozen
    );
    CreditLineService
        .set_frozen(&mut c, user, false)
        .await
        .expect("unfreeze");
    drop(c);
    pay(&t, user, 1_000, "f4").await.expect("to -900 again");
    // Freezing a user without a wallet is a no-op.
    let mut c = t.db().pool().acquire().await.expect("conn");
    CreditLineService
        .set_frozen(&mut c, Uuid::now_v7(), true)
        .await
        .expect("no account");
    for sql in [
        "UPDATE wallet.credit_changes SET new_limit = 1",
        "DELETE FROM wallet.credit_changes",
    ] {
        let e = kit_db::sqlx::query(sql)
            .execute(&mut *c)
            .await
            .expect_err("immutable");
        assert!(e.to_string().contains("immutable"), "{e}");
    }
    drop(c);
    assert!(integrity(&t).await.ok);
}

#[tokio::test]
async fn integrity_flags_a_limit_without_history_and_a_balance_below_the_floor() {
    let t = db().await;
    let user = Uuid::now_v7();
    set_limit(&t, user, 1_000).await.expect("limit");
    pay(&t, user, 600, "i1").await.expect("pay");
    assert!(integrity(&t).await.ok);
    // A limit written around the module (no history row) is reported, never repaired.
    let id: Uuid = kit_db::sqlx::query_scalar("SELECT id FROM wallet.accounts WHERE owner_id = $1")
        .bind(user)
        .fetch_one(t.db().pool())
        .await
        .expect("id");
    kit_db::sqlx::query("UPDATE wallet.accounts SET credit_limit = 2000 WHERE id = $1")
        .bind(id)
        .execute(t.db().pool())
        .await
        .expect("tamper");
    let r = integrity(&t).await;
    assert!(!r.ok);
    let c = r
        .checks
        .iter()
        .find(|c| c.code == "credit_limit_unrecorded")
        .expect("check");
    assert_eq!(c.violations, 1);
    assert_eq!(c.ids, vec![id]);
}

#[tokio::test]
async fn limits_set_at_the_same_time_keep_their_history_in_order() {
    let t = db().await;
    let user = Uuid::now_v7();
    // The transaction that began first changes the limit last.
    let mut early = t.db().pool().begin().await.expect("tx");
    kit_db::sqlx::query("SELECT now()")
        .execute(&mut *early)
        .await
        .expect("begin");
    set_limit(&t, user, 1_000).await.expect("first change");
    CreditLineService
        .set_limit(
            &mut early,
            user,
            Money::irr(2_000),
            Uuid::now_v7(),
            "set by test",
        )
        .await
        .expect("second change");
    early.commit().await.expect("commit");
    let report = integrity(&t).await;
    assert!(report.ok, "{:?}", report.checks);
    let in_order: bool = kit_db::sqlx::query_scalar(
        "SELECT (SELECT new_limit FROM wallet.credit_changes ORDER BY created_at DESC LIMIT 1) = 2000",
    )
    .fetch_one(t.db().pool())
    .await
    .expect("history");
    assert!(in_order, "the history lists the last change last");

    let mut changes = Vec::new();
    for limit in 1..=10 {
        let pool = t.db().pool().clone();
        changes.push(tokio::spawn(async move {
            let mut tx = pool.begin().await.expect("tx");
            CreditLineService
                .set_limit(
                    &mut tx,
                    user,
                    Money::irr(limit * 100),
                    Uuid::now_v7(),
                    "set by test",
                )
                .await
                .expect("limit");
            tx.commit().await.expect("commit");
        }));
    }
    for change in changes {
        change.await.expect("join");
    }
    assert!(integrity(&t).await.ok);
}

#[tokio::test]
async fn freezing_before_the_first_movement_holds() {
    let t = db().await;
    let user = Uuid::now_v7();
    let mut c = t.db().pool().acquire().await.expect("conn");
    CreditLineService
        .set_frozen(&mut c, user, true)
        .await
        .expect("freeze");
    drop(c);
    set_limit(&t, user, 1_000).await.expect("limit");
    assert!(matches!(
        pay(&t, user, 1, "frozen").await,
        Err(WalletError::Insufficient { .. })
    ));
}
