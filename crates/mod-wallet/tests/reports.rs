//! Admin wallet report (`reports.view`): flows by ledger transaction kind and Tehran-midnight
//! range edges (UTC+3:30 on these dates), plus current liability.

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
use mod_wallet::Wallet;
use serde_json::Value;
use tower::ServiceExt;

fn app(t: &TestDb, perms: &[&str]) -> Router {
    app_as(t, Uuid::now_v7(), perms)
}

fn app_as(t: &TestDb, user: Uuid, perms: &[&str]) -> Router {
    let principal = Principal {
        user_id: Some(user.to_string()),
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

/// A customer account with a balance, and the system counter-account of a currency.
async fn account(
    t: &TestDb,
    owner: Option<Uuid>,
    kind: &str,
    currency: &str,
    balance: i64,
) -> Uuid {
    let id = Uuid::now_v7();
    let existing: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM wallet.accounts WHERE kind = $1 AND currency = $2 AND owner_id IS NOT DISTINCT FROM $3")
            .bind(kind)
            .bind(currency)
            .bind(owner)
            .fetch_optional(t.db().pool())
            .await
            .expect("lookup");
    if let Some(e) = existing {
        return e;
    }
    sqlx::query("INSERT INTO wallet.accounts (id, owner_id, kind, currency, balance) VALUES ($1, $2, $3, $4, $5)")
        .bind(id)
        .bind(owner)
        .bind(kind)
        .bind(currency)
        .bind(balance)
        .execute(t.db().pool())
        .await
        .expect("account");
    id
}

/// One balanced ledger transaction at `at`: `amount` into (or, if negative, out of) the customer
/// account against a system account.
async fn movement(t: &TestDb, user: Uuid, kind: &str, currency: &str, amount: i64, at: &str) {
    movement_with(t, user, kind, currency, amount, at, None).await;
}

async fn movement_with(
    t: &TestDb,
    user: Uuid,
    kind: &str,
    currency: &str,
    amount: i64,
    at: &str,
    reason: Option<&str>,
) {
    let customer = account(t, Some(user), "user", currency, 0).await;
    let system = account(t, None, &format!("system:{kind}"), currency, 0).await;
    let tx = Uuid::now_v7();
    let mut c = t.db().pool().begin().await.expect("tx");
    sqlx::query(
        "INSERT INTO wallet.transactions (id, kind, subject_kind, subject_id, idempotency_key, created_at, reason)
         VALUES ($1, $2, 'test', $3, $4, $5::timestamptz, $6)",
    )
    .bind(tx)
    .bind(kind)
    .bind(Uuid::now_v7())
    .bind(tx.to_string())
    .bind(at)
    .bind(reason)
    .execute(&mut *c)
    .await
    .expect("transaction");
    for (acc, amt) in [(customer, amount), (system, -amount)] {
        sqlx::query(
            "INSERT INTO wallet.entries (id, transaction_id, account_id, amount, currency, created_at)
             VALUES ($1, $2, $3, $4, $5, $6::timestamptz)",
        )
        .bind(Uuid::now_v7())
        .bind(tx)
        .bind(acc)
        .bind(amt)
        .bind(currency)
        .bind(at)
        .execute(&mut *c)
        .await
        .expect("entry");
    }
    sqlx::query("UPDATE wallet.accounts SET balance = balance + $2 WHERE id = $1")
        .bind(customer)
        .bind(amount)
        .execute(&mut *c)
        .await
        .expect("balance");
    c.commit().await.expect("commit");
}

fn amount(v: &Value) -> i64 {
    v["amount"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn flows_by_kind_range_edges_and_liability() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let a = app(&t, &["reports.view"]);
    let (u1, u2) = (Uuid::now_v7(), Uuid::now_v7());
    // Range: Tehran Dec 14 = 2026-12-13T20:30:00Z (in) .. 2026-12-14T20:30:00Z (out).
    movement(&t, u1, "topup", "IRR", 5_000_000, "2026-12-13T20:30:00Z").await;
    movement(&t, u2, "topup", "IRR", 1_000_000, "2026-12-14T09:00:00Z").await;
    movement(
        &t,
        u1,
        "invoice_payment",
        "IRR",
        -2_000_000,
        "2026-12-14T10:00:00Z",
    )
    .await;
    movement(
        &t,
        u2,
        "invoice_payment",
        "IRR",
        -300_000,
        "2026-12-14T10:30:00Z",
    )
    .await;
    movement(&t, u1, "refund", "IRR", 400_000, "2026-12-14T11:00:00Z").await;
    movement(&t, u1, "adjustment", "IRR", 700_000, "2026-12-14T12:00:00Z").await;
    movement(
        &t,
        u2,
        "adjustment",
        "IRR",
        -100_000,
        "2026-12-14T12:30:00Z",
    )
    .await;
    movement(
        &t,
        u2,
        "referral_reward",
        "IRR",
        50_000,
        "2026-12-14T13:00:00Z",
    )
    .await;
    movement(&t, u1, "topup", "USD", 2_500, "2026-12-14T14:00:00Z").await;
    // Outside: one second before the range, and exactly at its end.
    movement(&t, u1, "topup", "IRR", 9_000_000, "2026-12-13T20:29:59Z").await;
    movement(&t, u1, "topup", "IRR", 8_000_000, "2026-12-14T20:30:00Z").await;

    let (s, r) = get(
        &a,
        "/api/v1/admin/reports/wallet?from=2026-12-14&to=2026-12-15",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["from"], "2026-12-13T20:30:00Z");
    let flows = r["flows"].as_array().unwrap();
    assert_eq!(flows.len(), 2);
    let irr = flows.iter().find(|f| f["currency"] == "IRR").unwrap();
    assert_eq!(amount(&irr["topups"]), 6_000_000);
    assert_eq!(amount(&irr["spends"]), 2_300_000);
    assert_eq!(amount(&irr["refunds"]), 400_000);
    assert_eq!(amount(&irr["adjustment_credits"]), 700_000);
    assert_eq!(amount(&irr["adjustment_debits"]), 100_000);
    assert_eq!(amount(&irr["rewards"]), 50_000);
    let usd = flows.iter().find(|f| f["currency"] == "USD").unwrap();
    assert_eq!(usd["topups"]["amount"], "25.00");
    assert_eq!(usd["topups"]["currency"], "USD");
    assert_eq!(usd["spends"]["amount"], "0.00");

    // Liability is the current total (all time), identical to the dedicated endpoint and to what
    // another module reads in Rust.
    let (s, l) = get(&app(&t, &["wallet.view"]), "/api/v1/admin/wallet/liability").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(r["liability"], l);
    let irr_l = r["liability"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["total"]["currency"] == "IRR")
        .unwrap();
    let owed = Wallet::new(t.db().clone())
        .customer_liability(kit_money::Currency::Irr)
        .await
        .unwrap();
    assert_eq!(owed.minor, amount(&irr_l["total"]));
    assert_eq!(
        amount(&irr_l["total"]),
        5_000_000 + 1_000_000 - 2_000_000 - 300_000 + 400_000 + 700_000 - 100_000
            + 50_000
            + 9_000_000
            + 8_000_000
    );
}

#[tokio::test]
async fn every_movement_is_in_one_flow() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let u = Uuid::now_v7();
    let at = "2026-12-14T10:00:00Z";
    for (kind, amount) in [
        ("opening_balance", 5_000),
        ("topup", 40_000),
        ("referral_reward", 900),
        ("referral_reversal", -300),
        ("gift", 70),
        ("invoice_payment", -20_000),
        ("refund", 6_000),
        ("adjustment", 11),
        ("adjustment", -2),
        // A kind nobody listed, and a known one in the unusual direction.
        ("cashback", 1_000_000),
        ("cashback", -200_000),
        ("gift", -30_000),
    ] {
        movement(&t, u, kind, "IRR", amount, at).await;
    }
    let (s, r) = get(
        &app(&t, &["reports.view"]),
        "/api/v1/admin/reports/wallet?from=2026-12-14&to=2026-12-15",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let flow = |name: &str| amount(&r["flows"][0][name]);
    assert_eq!(flow("rewards"), 900);
    assert_eq!(flow("reward_reversals"), 300);
    assert_eq!(flow("gifts"), 70);
    assert_eq!(flow("other_credits"), 1_005_000);
    assert_eq!(flow("other_debits"), 230_000);
    let sum = |names: &[&str]| names.iter().map(|n| flow(n)).sum::<i64>();
    let into = sum(&[
        "topups",
        "refunds",
        "adjustment_credits",
        "rewards",
        "gifts",
        "other_credits",
    ]);
    let out_of = sum(&[
        "spends",
        "adjustment_debits",
        "reward_reversals",
        "other_debits",
    ]);
    // Everything happened in the range, so the flows are the whole balance.
    assert_eq!(into - out_of, amount(&r["liability"][0]["total"]));
}

#[tokio::test]
async fn empty_range_validation_and_permission() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let a = app(&t, &["reports.view"]);
    let (s, r) = get(
        &a,
        "/api/v1/admin/reports/wallet?from=2026-01-01&to=2026-01-02",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(r["flows"].as_array().unwrap().is_empty());
    assert!(r["liability"].as_array().unwrap().is_empty());
    let (s, _) = get(&a, "/api/v1/admin/reports/wallet").await;
    assert_eq!(s, StatusCode::OK);

    for q in [
        "from=2026-12-05&to=2026-12-01",
        "to=oops",
        "from=2025-01-01&to=2026-02-06",
    ] {
        let (s, _) = get(&a, &format!("/api/v1/admin/reports/wallet?{q}")).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{q}");
    }
    let (s, _) = get(
        &a,
        "/api/v1/admin/reports/wallet?from=2025-01-01&to=2026-02-05",
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let denied = app(&t, &["wallet.view", "wallet.adjust"]);
    let (s, _) = get(&denied, "/api/v1/admin/reports/wallet").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

/// A raw answer: status, headers and body text.
async fn raw(app: &Router, path: &str) -> (StatusCode, axum::http::HeaderMap, String) {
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
    let (parts, body) = resp.into_parts();
    let bytes = body.collect().await.expect("body").to_bytes();
    (
        parts.status,
        parts.headers,
        String::from_utf8(bytes.to_vec()).expect("utf-8"),
    )
}

fn csv_lines(text: &str) -> Vec<&str> {
    text.trim_start_matches('\u{feff}')
        .split("\r\n")
        .filter(|l| !l.is_empty())
        .collect()
}

#[tokio::test]
async fn wallet_report_exports_as_csv_with_the_same_filters_and_permission() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let a = app(&t, &["reports.view"]);
    let u = Uuid::now_v7();
    movement(&t, u, "topup", "IRR", 5_000_000, "2026-12-14T09:00:00Z").await;
    movement(
        &t,
        u,
        "invoice_payment",
        "IRR",
        -2_000_000,
        "2026-12-14T10:00:00Z",
    )
    .await;
    movement(&t, u, "topup", "IRR", 9_000_000, "2026-12-01T10:00:00Z").await;
    // A reseller who spent 4,000,000 of credit: shows as receivable, not as liability.
    let debtor = Uuid::now_v7();
    let acc = account(&t, Some(debtor), "user", "IRR", 0).await;
    sqlx::query("UPDATE wallet.accounts SET credit_limit = 10000000 WHERE id = $1")
        .bind(acc)
        .execute(t.db().pool())
        .await
        .expect("credit line");
    movement(
        &t,
        debtor,
        "invoice_payment",
        "IRR",
        -4_000_000,
        "2026-12-01T11:00:00Z",
    )
    .await;

    let (s, h, body) = raw(
        &a,
        "/api/v1/admin/reports/wallet/export?from=2026-12-14&to=2026-12-15",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(h["content-type"], "text/csv; charset=utf-8");
    assert_eq!(h["cache-control"], "no-store");
    assert!(body.starts_with('\u{feff}'));
    assert_eq!(
        csv_lines(&body),
        [
            "row,currency,topups,spends,refunds,adjustment_credits,adjustment_debits,rewards,liability,wallets,receivable,reward_reversals,gifts,other_credits,other_debits",
            "flows,IRR,5000000,2000000,0,0,0,0,,,,0,0,0,0",
            "liability,IRR,,,,,,,12000000,2,4000000,,,,",
        ]
    );
    let (s, _, _) = raw(&a, "/api/v1/admin/reports/wallet/export?to=oops").await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let denied = app(&t, &["wallet.view"]);
    let (s, _, _) = raw(&denied, "/api/v1/admin/reports/wallet/export").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn reseller_ledger_export_is_own_only_ranged_and_formula_safe() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let (me, other) = (Uuid::now_v7(), Uuid::now_v7());
    movement(&t, me, "topup", "IRR", 5_000_000, "2026-12-10T09:00:00Z").await;
    movement(
        &t,
        me,
        "invoice_payment",
        "IRR",
        -2_000_000,
        "2026-12-14T10:00:00Z",
    )
    .await;
    movement(&t, me, "topup", "IRR", 1_000_000, "2026-12-20T10:00:00Z").await;
    movement(&t, other, "topup", "IRR", 7_777_000, "2026-12-14T10:00:00Z").await;
    // A staff adjustment whose reason is a spreadsheet formula.
    movement_with(
        &t,
        me,
        "adjustment",
        "IRR",
        -300_000,
        "2026-12-14T11:00:00Z",
        Some("=HYPERLINK(\"http://x\"), fee"),
    )
    .await;

    let reseller = app_as(&t, me, &["reseller.access"]);
    let path = "/api/v1/reseller/wallet/transactions/export";
    let (s, h, body) = raw(&reseller, &format!("{path}?from=2026-12-14&to=2026-12-15")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(h["content-type"], "text/csv; charset=utf-8");
    assert_eq!(h["cache-control"], "no-store");
    assert!(
        h["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment; filename=\"wallet-ledger-")
    );
    assert!(body.starts_with('\u{feff}'));
    let l = csv_lines(&body);
    assert_eq!(
        l[0],
        "id,created_at,kind,amount,currency,balance_after,subject_kind,subject_id,reason"
    );
    // Only my two entries inside the range, newest first; others' money and my other days are absent.
    assert_eq!(l.len(), 3, "{body}");
    assert!(
        l[1].contains(",2026-12-14T11:00:00Z,adjustment,-300000,IRR,"),
        "{}",
        l[1]
    );
    assert!(
        l[2].contains(",2026-12-14T10:00:00Z,invoice_payment,-2000000,IRR,"),
        "{}",
        l[2]
    );
    assert!(!body.contains("7777000"));
    // Negative amounts stay numbers; the text reason is neutralised and quoted.
    assert!(
        l[1].ends_with(",\"'=HYPERLINK(\"\"http://x\"\"), fee\""),
        "{}",
        l[1]
    );

    // The default range is the last 30 days from today; far past ranges are empty but valid.
    let (s, _, body) = raw(&reseller, &format!("{path}?from=2026-01-01&to=2026-01-02")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(csv_lines(&body).len(), 1, "header only");
    for q in [
        "from=2026-12-05&to=2026-12-01",
        "from=2024-01-01&to=2026-01-01",
        "to=oops",
    ] {
        let (s, _, _) = raw(&reseller, &format!("{path}?{q}")).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{q}");
    }
    // Needs the reseller permission; staff reports permission or a plain customer are refused.
    for perms in [&["reports.view"][..], &["wallet.view"], &[]] {
        let (s, _, _) = raw(&app_as(&t, me, perms), path).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{perms:?}");
    }
    // The other reseller only ever sees their own wallet (there is no user parameter).
    let (s, _, body) = raw(
        &app_as(&t, other, &["reseller.access"]),
        &format!("{path}?from=2026-12-14&to=2026-12-15&user_id={me}"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let l = csv_lines(&body);
    assert_eq!(l.len(), 2, "{body}");
    assert!(l[1].contains(",topup,7777000,"), "{}", l[1]);
}
