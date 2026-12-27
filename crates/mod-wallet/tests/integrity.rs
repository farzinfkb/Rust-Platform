//! Ledger integrity check: a healthy ledger passes, deliberately corrupted data is reported by
//! id (and never repaired), the result is stored, and the admin route needs its own permission.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::collections::BTreeSet;

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::{Uuid, sqlx, testing::TestDb};
use kit_money::Money;
use mod_wallet::{Wallet, WalletService};
use ports::Subject;
use ports::wallet::{Movement, WalletPort};
use serde_json::Value;
use tower::ServiceExt;

fn app(t: &TestDb, perms: &[&str]) -> Router {
    let principal = Principal {
        user_id: Some(Uuid::now_v7().to_string()),
        permissions: perms
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<BTreeSet<_>>(),
        ..Default::default()
    };
    kit_http::i18n::register(mod_wallet::MESSAGES);
    Api::<Wallet>::new()
        .module(mod_wallet::routes())
        .router()
        .layer(middleware::from_fn(kit_http::i18n::localize))
        .layer(middleware::from_fn(move |mut req: Request, next: Next| {
            let p = principal.clone();
            async move {
                req.extensions_mut().insert(p);
                Ok::<Response, std::convert::Infallible>(next.run(req).await)
            }
        }))
        .with_state(Wallet::new(t.db().clone()))
}

async fn get(app: &Router, path: &str) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(path)
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    let st = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn mv(kind: &'static str, key: &str) -> Movement {
    Movement {
        kind,
        subject: Subject::new("invoice", Uuid::nil()),
        actor: None,
        reason: None,
        idempotency_key: key.into(),
    }
}

/// A user with 1,000,000 rials after a top-up and a 300,000 spend; returns the wallet id.
async fn funded(t: &TestDb, tag: &str) -> Uuid {
    let user = kit_db::new_id();
    let mut tx = t.db().pool().begin().await.expect("tx");
    WalletService
        .credit(
            &mut tx,
            user,
            Money::irr(1_000_000),
            mv("topup", &format!("{tag}:up")),
        )
        .await
        .expect("credit");
    WalletService
        .debit(
            &mut tx,
            user,
            Money::irr(300_000),
            mv("invoice_payment", &format!("{tag}:spend")),
        )
        .await
        .expect("debit");
    tx.commit().await.expect("commit");
    sqlx::query_scalar("SELECT id FROM wallet.accounts WHERE owner_id = $1")
        .bind(user)
        .fetch_one(t.db().pool())
        .await
        .expect("wallet id")
}

fn check<'a>(report: &'a Value, code: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["code"] == code)
        .unwrap_or_else(|| panic!("check {code} present"))
}

fn ids(report: &Value, code: &str) -> Vec<String> {
    check(report, code)["ids"]
        .as_array()
        .expect("ids")
        .iter()
        .map(|v| v.as_str().expect("id").to_owned())
        .collect()
}

#[tokio::test]
async fn healthy_ledger_passes_and_is_stored() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    funded(&t, "a").await;
    funded(&t, "b").await;
    let w = Wallet::new(t.db().clone());
    assert!(w.last_integrity_report().await.expect("read").is_none());

    let report = w.run_integrity_check().await.expect("run");
    assert!(report.ok, "{report:?}");
    assert_eq!(report.wallets_checked, 2);
    assert_eq!(report.transactions_checked, 4);
    assert_eq!(report.entries_checked, 8);
    assert!(report.checks.iter().all(|c| c.violations == 0));

    let stored = w
        .last_integrity_report()
        .await
        .expect("read")
        .expect("stored");
    assert_eq!(stored.ran_at, report.ran_at);
    assert!(stored.ok);
}

#[tokio::test]
async fn corrupted_balance_is_reported_not_repaired() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let bad = funded(&t, "bad").await;
    let good = funded(&t, "good").await;
    // Someone edits the cached balance behind the ledger's back.
    sqlx::query("UPDATE wallet.accounts SET balance = balance + 5 WHERE id = $1")
        .bind(bad)
        .execute(t.db().pool())
        .await
        .expect("corrupt");

    let w = Wallet::new(t.db().clone());
    let report = w.run_integrity_check().await.expect("run");
    assert!(!report.ok);
    let json = serde_json::to_value(&report).expect("json");
    assert_eq!(check(&json, "balance_mismatch")["violations"], 1);
    assert_eq!(ids(&json, "balance_mismatch"), vec![bad.to_string()]);
    assert!(!ids(&json, "balance_mismatch").contains(&good.to_string()));
    // The other invariants still hold.
    assert_eq!(check(&json, "transaction_unbalanced")["violations"], 0);

    // Reporting only: the corrupted value is untouched.
    let balance: i64 = sqlx::query_scalar("SELECT balance FROM wallet.accounts WHERE id = $1")
        .bind(bad)
        .fetch_one(t.db().pool())
        .await
        .expect("balance");
    assert_eq!(balance, 700_005);

    // The stored last run shows it too.
    let stored = w.last_integrity_report().await.expect("read").expect("run");
    assert!(!stored.ok);
}

#[tokio::test]
async fn other_invariants_are_reported() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let wallet = funded(&t, "x").await;
    let pool = t.db().pool();

    // Negative balance (the CHECK is dropped to simulate a damaged database) and a broken chain.
    let dropped: Vec<String> = sqlx::query_scalar(
        "SELECT conname FROM pg_constraint WHERE conrelid = 'wallet.accounts'::regclass AND contype = 'c'",
    )
    .fetch_all(pool)
    .await
    .expect("constraints");
    for name in dropped {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE wallet.accounts DROP CONSTRAINT \"{name}\""
        )))
        .execute(pool)
        .await
        .expect("drop");
    }
    sqlx::query("UPDATE wallet.accounts SET balance = -1 WHERE id = $1")
        .bind(wallet)
        .execute(pool)
        .await
        .expect("negative");

    // An unbalanced transaction and an empty one, written with triggers off (superuser dev DB).
    let (unbalanced, empty) = (Uuid::now_v7(), Uuid::now_v7());
    let mut conn = pool.acquire().await.expect("conn");
    sqlx::query("SET session_replication_role = replica")
        .execute(&mut *conn)
        .await
        .expect("replica role");
    for (id, key) in [(unbalanced, "k-unbalanced"), (empty, "k-empty")] {
        sqlx::query(
            "INSERT INTO wallet.transactions (id, kind, subject_kind, subject_id, idempotency_key)
             VALUES ($1, 'adjustment', 'user', $2, $3)",
        )
        .bind(id)
        .bind(Uuid::nil())
        .bind(key)
        .execute(&mut *conn)
        .await
        .expect("tx");
    }
    sqlx::query(
        "INSERT INTO wallet.entries (id, transaction_id, account_id, amount, currency, balance_after)
         VALUES ($1, $2, $3, 100, 'IRR', -50)",
    )
    .bind(Uuid::now_v7())
    .bind(unbalanced)
    .bind(wallet)
    .execute(&mut *conn)
    .await
    .expect("entry");
    // A second currency out of balance in the same transaction does not count it twice.
    let euro = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wallet.accounts (id, owner_id, kind, currency) VALUES ($1, $2, 'user', 'EUR')",
    )
    .bind(euro)
    .bind(Uuid::now_v7())
    .execute(&mut *conn)
    .await
    .expect("account in another currency");
    sqlx::query(
        "INSERT INTO wallet.entries (id, transaction_id, account_id, amount, currency, balance_after)
         VALUES ($1, $2, $3, 5, 'USD', 5)",
    )
    .bind(Uuid::now_v7())
    .bind(unbalanced)
    .bind(euro)
    .execute(&mut *conn)
    .await
    .expect("entry in another currency than its account");
    let blank_key = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wallet.transactions (id, kind, subject_kind, subject_id, idempotency_key)
         VALUES ($1, 'adjustment', 'user', $2, '  ')",
    )
    .bind(blank_key)
    .bind(Uuid::nil())
    .execute(&mut *conn)
    .await
    .expect("blank key");
    drop(conn);

    let w = Wallet::new(t.db().clone());
    let json = serde_json::to_value(w.run_integrity_check().await.expect("run")).expect("json");
    assert_eq!(ids(&json, "negative_balance"), vec![wallet.to_string()]);
    assert_eq!(
        ids(&json, "balance_after_invalid"),
        vec![wallet.to_string()]
    );
    assert_eq!(ids(&json, "balance_chain_broken"), vec![wallet.to_string()]);
    assert_eq!(
        ids(&json, "transaction_unbalanced"),
        vec![unbalanced.to_string()]
    );
    assert!(ids(&json, "transaction_without_entries").contains(&empty.to_string()));
    assert_eq!(check(&json, "transaction_unbalanced")["violations"], 1);
    assert_eq!(check(&json, "balance_mismatch")["violations"], 2);
    assert_eq!(ids(&json, "currency_unsupported"), vec![euro.to_string()]);
    assert_eq!(
        ids(&json, "entry_currency_mismatch"),
        vec![unbalanced.to_string()]
    );
    // The entries were not written in one transaction with it.
    assert_eq!(
        ids(&json, "entry_time_mismatch"),
        vec![unbalanced.to_string()]
    );
    assert_eq!(
        ids(&json, "idempotency_key_invalid"),
        vec![blank_key.to_string()]
    );
}

#[tokio::test]
async fn an_older_run_never_replaces_a_newer_one() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let w = Wallet::new(t.db().clone());
    w.run_integrity_check().await.expect("run");
    sqlx::query("UPDATE wallet.integrity_runs SET ran_at = now() + interval '1 hour', ok = false")
        .execute(t.db().pool())
        .await
        .expect("a run that started later");
    w.run_integrity_check().await.expect("run");
    let ok: bool = sqlx::query_scalar("SELECT ok FROM wallet.integrity_runs")
        .fetch_one(t.db().pool())
        .await
        .expect("stored");
    assert!(!ok, "the later run stays");
    // A stored result nobody can read is an error, not "never ran".
    sqlx::query("UPDATE wallet.integrity_runs SET report = '{}'")
        .execute(t.db().pool())
        .await
        .expect("damage");
    w.last_integrity_report().await.expect_err("unreadable");
}

#[tokio::test]
async fn admin_route_needs_its_permission_and_shows_last_run() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let bad = funded(&t, "r").await;
    sqlx::query("UPDATE wallet.accounts SET balance = 1 WHERE id = $1")
        .bind(bad)
        .execute(t.db().pool())
        .await
        .expect("corrupt");

    // `wallet.view` and `reports.view` are not enough.
    let weak = app(&t, &["wallet.view", "reports.view", "wallet.adjust"]);
    let (st, _) = get(&weak, "/api/v1/admin/wallet/integrity").await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = get(&weak, "/api/v1/admin/wallet/integrity?fresh=true").await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let staff = app(&t, &["wallet.integrity"]);
    // Never ran: no report.
    let (st, body) = get(&staff, "/api/v1/admin/wallet/integrity").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["ran_now"], false);
    assert!(body["report"].is_null());

    // Fresh run reports the corruption by wallet id.
    let (st, body) = get(&staff, "/api/v1/admin/wallet/integrity?fresh=true").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["ran_now"], true);
    assert_eq!(body["report"]["ok"], false);
    assert_eq!(
        ids(&body["report"], "balance_mismatch"),
        vec![bad.to_string()]
    );

    // Without `fresh` the stored run comes back.
    let (st, body) = get(&staff, "/api/v1/admin/wallet/integrity").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["ran_now"], false);
    assert_eq!(body["report"]["ok"], false);
}

#[tokio::test]
async fn the_ledger_scans_have_their_indexes() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let defs: Vec<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE schemaname = 'wallet' AND tablename = 'entries'",
    )
    .fetch_all(t.db().pool())
    .await
    .expect("indexes");
    for want in ["(created_at, id)", "(account_id, balance_after)"] {
        assert!(
            defs.iter().any(|d| d.contains(want)),
            "{want} missing: {defs:?}"
        );
    }
}

#[tokio::test]
async fn the_ledger_cannot_be_truncated() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    for sql in [
        "TRUNCATE wallet.entries",
        "TRUNCATE wallet.transactions CASCADE",
        "TRUNCATE wallet.credit_changes",
    ] {
        let e = kit_db::sqlx::query(sql)
            .execute(t.db().pool())
            .await
            .expect_err("immutable");
        assert!(e.to_string().contains("immutable"), "{e}");
    }
}
