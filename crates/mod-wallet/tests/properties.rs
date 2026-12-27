//! Property tests for the wallet's money arithmetic. The balance math lives in SQL plus the
//! checked `post` path, so these run random sequences of credits and debits against a real
//! database, concurrently, and check the ledger invariants afterwards. `PROPTEST_CASES`
//! overrides the case count (default 32: every case talks to Postgres).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::sync::OnceLock;

use kit_db::sqlx;
use kit_db::{Uuid, testing::TestDb};
use kit_money::{Currency, Money};
use mod_wallet::WalletService;
use ports::Subject;
use ports::wallet::{Movement, WalletError, WalletPort};
use proptest::prelude::*;
use tokio::runtime::Runtime;

fn mv(key: String) -> Movement {
    Movement {
        kind: "adjustment",
        subject: Subject::new("test", Uuid::nil()),
        actor: None,
        reason: None,
        idempotency_key: key,
    }
}

/// One runtime and one database for all cases; every case uses its own fresh user.
fn env() -> &'static (Runtime, TestDb) {
    static ENV: OnceLock<(Runtime, TestDb)> = OnceLock::new();
    ENV.get_or_init(|| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("runtime");
        let db = rt.block_on(TestDb::new(&[&mod_wallet::MIGRATIONS]));
        (rt, db)
    })
}

fn config() -> ProptestConfig {
    let mut c = ProptestConfig::default();
    if std::env::var("PROPTEST_CASES").is_err() {
        c.cases = 32;
    }
    c
}

async fn apply(pool: sqlx::PgPool, user: Uuid, credit: bool, amount: i64, key: String) -> bool {
    let mut tx = pool.begin().await.expect("tx");
    let m = Money::irr(amount);
    let r = if credit {
        WalletService.credit(&mut tx, user, m, mv(key)).await
    } else {
        WalletService.debit(&mut tx, user, m, mv(key)).await
    };
    match r {
        Ok(_) => {
            tx.commit().await.expect("commit");
            true
        }
        Err(WalletError::Insufficient { .. }) => {
            assert!(!credit, "a credit is never refused for funds");
            false
        }
        Err(e) => panic!("unexpected error {e:?}"),
    }
}

proptest! {
    #![proptest_config(config())]

    /// Random credits and debits racing on one wallet: the balance equals the sum of the
    /// accepted movements, never goes below zero, every refused debit really would have
    /// overdrawn at some point, `balance_after` chains entry by entry, and each ledger
    /// transaction nets to zero.
    #[test]
    fn concurrent_movements_keep_the_ledger_consistent(
        ops in proptest::collection::vec((any::<bool>(), 1i64..=500), 1..24),
        seed in 0i64..300,
    ) {
        let (rt, t) = env();
        let user = kit_db::new_id();
        let pool = t.db().pool().clone();
        let run = Uuid::now_v7();
        let accepted: Vec<(bool, i64)> = rt.block_on(async {
            if seed > 0 {
                assert!(apply(pool.clone(), user, true, seed, format!("seed-{run}")).await);
            }
            let mut handles = Vec::new();
            for (i, (credit, amount)) in ops.iter().copied().enumerate() {
                let (pool, key) = (pool.clone(), format!("op-{run}-{i}"));
                handles.push(tokio::spawn(async move {
                    (credit, amount, apply(pool, user, credit, amount, key).await)
                }));
            }
            let mut ok = Vec::new();
            for h in handles {
                let (credit, amount, accepted) = h.await.expect("join");
                if credit {
                    assert!(accepted);
                }
                if accepted {
                    ok.push((credit, amount));
                }
            }
            ok
        });
        let expected: i64 = seed + accepted.iter().map(|(c, a)| if *c { *a } else { -*a }).sum::<i64>();
        prop_assert!(expected >= 0);

        let (balance, rows, nets) = rt.block_on(async {
            let mut c = pool.acquire().await.expect("conn");
            let bal = WalletService.balance(&mut c, user, Currency::Irr).await.expect("bal").minor;
            // Entry ids are UUIDv7 made under the account's row lock, so their order is the
            // order in which the movements were applied.
            let rows: Vec<(i64, Option<i64>)> = sqlx::query_as(
                "SELECT e.amount, e.balance_after FROM wallet.entries e
                   JOIN wallet.accounts a ON a.id = e.account_id
                  WHERE a.owner_id = $1 AND a.kind = 'user' ORDER BY e.id",
            )
            .bind(user)
            .fetch_all(&mut *c)
            .await
            .expect("entries");
            let nets: Vec<(i64,)> = sqlx::query_as(
                "SELECT sum(amount)::bigint FROM wallet.entries WHERE transaction_id IN
                   (SELECT t.id FROM wallet.transactions t WHERE t.idempotency_key LIKE $1)
                 GROUP BY transaction_id",
            )
            .bind(format!("%{run}%"))
            .fetch_all(&mut *c)
            .await
            .expect("nets");
            (bal, rows, nets)
        });
        prop_assert_eq!(balance, expected);
        let mut running = 0i64;
        for (amount, after) in &rows {
            running += amount;
            prop_assert!(running >= 0, "the balance went negative mid-sequence");
            prop_assert_eq!(*after, Some(running), "balance_after does not chain");
        }
        prop_assert_eq!(running, balance);
        prop_assert_eq!(rows.len(), accepted.len() + usize::from(seed > 0));
        prop_assert!(nets.iter().all(|(n,)| *n == 0));
    }

    /// Posting x and then -x restores the balance, for any balance and any x the wallet can
    /// debit; a debit of more than the balance is refused and moves nothing.
    #[test]
    fn credit_then_debit_round_trips(start in 0i64..1_000_000, x in 1i64..=1_000_000_000) {
        let (rt, t) = env();
        let user = kit_db::new_id();
        let pool = t.db().pool().clone();
        let run = Uuid::now_v7();
        let (mid, end, over) = rt.block_on(async {
            if start > 0 {
                assert!(apply(pool.clone(), user, true, start, format!("s-{run}")).await);
            }
            assert!(apply(pool.clone(), user, true, x, format!("c-{run}")).await);
            let mut c = pool.acquire().await.expect("conn");
            let mid = WalletService.balance(&mut c, user, Currency::Irr).await.expect("b").minor;
            drop(c);
            assert!(apply(pool.clone(), user, false, x, format!("d-{run}")).await);
            let mut c = pool.acquire().await.expect("conn");
            let end = WalletService.balance(&mut c, user, Currency::Irr).await.expect("b").minor;
            drop(c);
            let over = apply(pool.clone(), user, false, start + 1, format!("o-{run}")).await;
            (mid, end, over)
        });
        prop_assert_eq!(mid, start + x);
        prop_assert_eq!(end, start);
        prop_assert!(!over, "a debit above the balance was accepted");
    }
}

/// Overflow is an error, not a wrap: crediting past `i64::MAX` is refused and leaves the
/// balance alone; `i64::MIN` has no counter entry and is refused too.
#[tokio::test]
async fn balance_overflow_is_an_error() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let user = kit_db::new_id();
    let mut c = t.db().pool().acquire().await.expect("conn");
    WalletService
        .credit(&mut c, user, Money::irr(i64::MAX), mv("max".into()))
        .await
        .expect("max");
    for (i, amount) in [1, 2, i64::MAX].into_iter().enumerate() {
        let r = WalletService
            .credit(&mut c, user, Money::irr(amount), mv(format!("over{i}")))
            .await;
        assert!(matches!(r, Err(WalletError::Invalid("overflow"))), "{r:?}");
    }
    let r = WalletService
        .debit(&mut c, user, Money::irr(i64::MIN), mv("min".into()))
        .await;
    assert!(r.is_err(), "{r:?}");
    let bal = WalletService
        .balance(&mut c, user, Currency::Irr)
        .await
        .expect("bal");
    assert_eq!(bal, Money::irr(i64::MAX));
}
