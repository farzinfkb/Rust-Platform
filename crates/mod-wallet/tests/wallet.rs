//! The customer and staff wallet routes and the ports: balances, movements, adjustments, replays.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::{collections::BTreeSet, sync::Arc};

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{StatusCode, header},
    middleware::{self, Next},
    response::Response,
};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::{Uuid, testing::TestDb};
use kit_money::{Currency, Money};
use mod_wallet::{Wallet, WalletService};
use ports::users::{StaffMember, UserDirectoryPort, UserSummary};
use ports::wallet::{Movement, WalletError, WalletPort};
use ports::{PgConnection, PortError, Subject};
use serde_json::{Value, json};
use tower::ServiceExt;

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

#[tokio::test]
async fn credit_debit_and_insufficient() {
    let t = db().await;
    let w = WalletService;
    let user = kit_db::new_id();
    let mut tx = t.db().pool().begin().await.expect("tx");
    w.credit(&mut tx, user, Money::irr(1_000_000), mv("topup", "k1"))
        .await
        .expect("credit");
    w.debit(
        &mut tx,
        user,
        Money::irr(400_000),
        mv("invoice_payment", "k2"),
    )
    .await
    .expect("debit");
    match w
        .debit(
            &mut tx,
            user,
            Money::irr(700_000),
            mv("invoice_payment", "k3"),
        )
        .await
    {
        Err(WalletError::Insufficient { balance }) => assert_eq!(balance, Money::irr(600_000)),
        other => panic!("expected insufficient, got {other:?}"),
    }
    assert_eq!(
        w.balance(&mut tx, user, Currency::Irr).await.expect("bal"),
        Money::irr(600_000)
    );
    tx.commit().await.expect("commit");

    // The ledger balances: sum of all entries per currency is zero.
    let sum: i64 =
        kit_db::sqlx::query_scalar("SELECT coalesce(sum(amount), 0)::bigint FROM wallet.entries")
            .fetch_one(t.db().pool())
            .await
            .expect("sum");
    assert_eq!(sum, 0);
}

#[tokio::test]
async fn idempotent_and_conflicting_keys() {
    let t = db().await;
    let w = WalletService;
    let user = kit_db::new_id();
    let mut c = t.db().pool().acquire().await.expect("conn");
    let a = w
        .credit(&mut c, user, Money::irr(500_000), mv("refund", "refund:1"))
        .await
        .expect("first");
    let b = w
        .credit(&mut c, user, Money::irr(500_000), mv("refund", "refund:1"))
        .await
        .expect("replay");
    assert_eq!(a, b);
    assert_eq!(
        w.balance(&mut c, user, Currency::Irr).await.expect("bal"),
        Money::irr(500_000)
    );
    let conflict = w
        .credit(&mut c, user, Money::irr(1), mv("refund", "refund:1"))
        .await;
    assert!(matches!(
        conflict,
        Err(WalletError::Invalid("idempotency_mismatch"))
    ));
    let other_user = w
        .credit(
            &mut c,
            kit_db::new_id(),
            Money::irr(500_000),
            mv("refund", "refund:1"),
        )
        .await;
    assert!(matches!(
        other_user,
        Err(WalletError::Invalid("idempotency_mismatch"))
    ));
    assert!(matches!(
        w.debit(&mut c, user, Money::irr(-5), mv("x", "neg")).await,
        Err(WalletError::Invalid(_))
    ));
    assert!(matches!(
        w.credit(
            &mut c,
            user,
            Money::new(1, Currency::Usdt),
            mv("topup", "usdt")
        )
        .await,
        Err(WalletError::Invalid("currency_unsupported"))
    ));
}

#[tokio::test]
async fn ledger_rows_are_immutable_and_balance_never_negative() {
    let t = db().await;
    let user = kit_db::new_id();
    let mut c = t.db().pool().acquire().await.expect("conn");
    WalletService
        .credit(&mut c, user, Money::irr(10), mv("topup", "imm"))
        .await
        .expect("credit");
    for sql in [
        "UPDATE wallet.entries SET amount = amount * 2",
        "DELETE FROM wallet.transactions",
    ] {
        let e = kit_db::sqlx::query(sql)
            .execute(&mut *c)
            .await
            .expect_err("must fail");
        assert!(e.to_string().contains("immutable"), "{e}");
    }
    let e = kit_db::sqlx::query("UPDATE wallet.accounts SET balance = -1 WHERE kind = 'user'")
        .execute(&mut *c)
        .await
        .expect_err("check");
    assert!(e.to_string().contains("check"), "{e}");
}

#[tokio::test]
async fn concurrent_debits_never_overdraw() {
    let t = db().await;
    let user = kit_db::new_id();
    {
        let mut c = t.db().pool().acquire().await.expect("conn");
        WalletService
            .credit(&mut c, user, Money::irr(1_000), mv("topup", "seed"))
            .await
            .expect("seed");
    }
    let mut handles = Vec::new();
    for i in 0..20 {
        let pool = t.db().pool().clone();
        handles.push(tokio::spawn(async move {
            let mut tx = pool.begin().await.expect("tx");
            let r = WalletService
                .debit(
                    &mut tx,
                    user,
                    Money::irr(100),
                    mv("invoice_payment", &format!("c{i}")),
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
    assert_eq!(ok, 10);
    let mut c = t.db().pool().acquire().await.expect("conn");
    assert_eq!(
        WalletService
            .balance(&mut c, user, Currency::Irr)
            .await
            .expect("bal"),
        Money::irr(0)
    );
}

#[tokio::test]
async fn one_key_retried_at_the_same_time_moves_money_once() {
    let t = db().await;
    let user = kit_db::new_id();
    let mut retries = Vec::new();
    for _ in 0..10 {
        let pool = t.db().pool().clone();
        retries.push(tokio::spawn(async move {
            let mut tx = pool.begin().await.expect("tx");
            let id = WalletService
                .credit(&mut tx, user, Money::irr(500), mv("topup", "same"))
                .await
                .expect("credit");
            tx.commit().await.expect("commit");
            id
        }));
    }
    let mut ids = std::collections::BTreeSet::new();
    for retry in retries {
        ids.insert(retry.await.expect("join"));
    }
    assert_eq!(ids.len(), 1, "every retry gets the first transaction");
    let mut c = t.db().pool().acquire().await.expect("conn");
    let balance = WalletService
        .balance(&mut c, user, Currency::Irr)
        .await
        .expect("balance");
    assert_eq!(balance, Money::irr(500));
}

#[tokio::test]
async fn staff_views_need_their_permission() {
    let t = db().await;
    let user = kit_db::new_id();
    let app = app(&t, kit_db::new_id(), &["wallet.adjust", "wallet.export"]);
    for path in [
        "/api/v1/admin/wallet/liability".to_owned(),
        format!("/api/v1/admin/wallets/{user}/transactions"),
        format!("/api/v1/admin/wallets/{user}"),
    ] {
        let (status, _) = call(&app, "GET", &path, None, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
}

/// A user directory that knows everybody but `unknown`.
#[derive(Default)]
struct Directory {
    unknown: Vec<Uuid>,
}

#[async_trait::async_trait]
impl UserDirectoryPort for Directory {
    async fn summaries(
        &self,
        _conn: &mut PgConnection,
        _ids: &[Uuid],
    ) -> Result<Vec<UserSummary>, PortError> {
        Ok(Vec::new())
    }

    async fn lock_status(
        &self,
        _conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Option<String>, PortError> {
        Ok((!self.unknown.contains(&user)).then(|| "active".to_owned()))
    }

    async fn staff_with_permission(
        &self,
        _conn: &mut PgConnection,
        _permission: &str,
    ) -> Result<Vec<StaffMember>, PortError> {
        Ok(Vec::new())
    }
}

fn app(t: &TestDb, user: Uuid, perms: &[&str]) -> Router {
    let wallet = Wallet::new(t.db().clone()).with_user_directory(Arc::new(Directory::default()));
    app_on(wallet, user, perms)
}

fn app_on(wallet: Wallet, user: Uuid, perms: &[&str]) -> Router {
    let principal = Principal {
        user_id: Some(user.to_string()),
        permissions: perms
            .iter()
            .map(|s| (*s).to_string())
            .collect::<BTreeSet<_>>(),
        ..Default::default()
    };
    Api::<Wallet>::new()
        .module(mod_wallet::routes())
        .router()
        .layer(middleware::from_fn(move |mut req: Request, next: Next| {
            let p = principal.clone();
            async move {
                req.extensions_mut().insert(p);
                Ok::<Response, std::convert::Infallible>(next.run(req).await)
            }
        }))
        .with_state(wallet)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    key: Option<&str>,
) -> (StatusCode, Value) {
    let mut b = axum::http::Request::builder().method(method).uri(uri);
    if let Some(k) = key {
        b = b.header("idempotency-key", k);
    }
    let req = match body {
        Some(v) => b
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .expect("req");
    let resp = app.clone().oneshot(req).await.expect("resp");
    let st = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    (
        st,
        if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        },
    )
}

#[tokio::test]
async fn http_adjust_and_views() {
    let t = db().await;
    let staff = kit_db::new_id();
    let customer = kit_db::new_id();
    let admin = app(&t, staff, &["wallet.view", "wallet.adjust"]);
    let viewer = app(&t, staff, &["wallet.view"]);
    let me = app(&t, customer, &[]);

    let path = format!("/api/v1/admin/wallets/{customer}/adjustments");
    let (st, _) = call(
        &viewer,
        "POST",
        &path,
        Some(json!({"amount": {"amount": "1000", "currency": "IRR"}, "reason": "gift"})),
        Some("adj-1"),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, v) = call(
        &admin,
        "POST",
        &path,
        Some(json!({"amount": {"amount": "1000", "currency": "IRR"}, "reason": " "})),
        Some("adj-2"),
    )
    .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("reason_required"))
    );
    let body = json!({"amount": {"amount": "250000", "currency": "IRR"}, "reason": "compensation for delay"});
    let (st, v) = call(&admin, "POST", &path, Some(body.clone()), Some("click-1")).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["balance"]["amount"], "250000");
    let (_, v) = call(&admin, "POST", &path, Some(body), Some("click-1")).await;
    assert_eq!(
        v["balance"]["amount"], "250000",
        "retried click applies once"
    );
    let (st, v) = call(
        &admin,
        "POST",
        &path,
        Some(json!({"amount": {"amount": "-300000", "currency": "IRR"}, "reason": "correction"})),
        Some("adj-3"),
    )
    .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("insufficient_balance")
        )
    );

    let (st, v) = call(&me, "GET", "/api/v1/wallet", None, None).await;
    assert_eq!(
        (st, v["balance"]["amount"].as_str()),
        (StatusCode::OK, Some("250000"))
    );
    let (_, v) = call(&me, "GET", "/api/v1/wallet/transactions", None, None).await;
    assert_eq!(v["count"], 1);
    assert_eq!(v["results"][0]["kind"], "adjustment");
    assert_eq!(v["results"][0]["reason"], "compensation for delay");
    let (st, _) = call(&me, "GET", "/api/v1/wallet/transactions?page=2", None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = call(
        &me,
        "GET",
        &format!("/api/v1/admin/wallets/{customer}"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (_, v) = call(&viewer, "GET", "/api/v1/admin/wallet/liability", None, None).await;
    assert_eq!(
        v,
        json!([{"total": {"amount": "250000", "currency": "IRR"}, "wallets": 1, "receivable": {"amount": "0", "currency": "IRR"}}])
    );
}

#[tokio::test]
async fn views_show_the_credit_line_and_staff_cannot_debit_into_it() {
    use mod_wallet::CreditLineService;
    use ports::wallet::CreditLinePort;
    let t = db().await;
    let staff = kit_db::new_id();
    let reseller = kit_db::new_id();
    let admin = app(&t, staff, &["wallet.view", "wallet.adjust"]);
    let me = app(&t, reseller, &[]);
    {
        let mut tx = t.db().pool().begin().await.expect("tx");
        CreditLineService
            .set_limit(
                &mut tx,
                reseller,
                Money::irr(1_000_000),
                staff,
                "line for test",
            )
            .await
            .expect("limit");
        WalletService
            .debit_on_credit(
                &mut tx,
                reseller,
                Money::irr(300_000),
                mv("invoice_payment", "credit-pay"),
            )
            .await
            .expect("pay on credit");
        tx.commit().await.expect("commit");
    }
    let (st, v) = call(&me, "GET", "/api/v1/wallet", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["balance"]["amount"], "-300000");
    assert_eq!(v["credit_limit"]["amount"], "1000000");
    assert_eq!(v["available"]["amount"], "700000");
    // A staff debit never uses the line: it needs a covered balance.
    let path = format!("/api/v1/admin/wallets/{reseller}/adjustments");
    let (st, v) = call(
        &admin,
        "POST",
        &path,
        Some(json!({"amount": {"amount": "-1", "currency": "IRR"}, "reason": "clawback"})),
        Some("adj-4"),
    )
    .await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("insufficient_balance")
        )
    );
    // Liability counts what is owed to customers; the debt shows as receivable.
    let (_, l) = call(&admin, "GET", "/api/v1/admin/wallet/liability", None, None).await;
    assert_eq!(l[0]["total"]["amount"], "0");
    assert_eq!(l[0]["receivable"]["amount"], "300000");
    // A customer's view has no credit fields.
    let other = kit_db::new_id();
    let (_, v) = call(&app(&t, other, &[]), "GET", "/api/v1/wallet", None, None).await;
    assert!(
        v.get("credit_limit").is_none() && v.get("available").is_none(),
        "{v}"
    );
}

#[tokio::test]
async fn adjusting_usd_answers_with_the_usd_wallet() {
    let t = db().await;
    let staff = kit_db::new_id();
    let customer = kit_db::new_id();
    let admin = app(&t, staff, &["wallet.view", "wallet.adjust"]);
    let path = format!("/api/v1/admin/wallets/{customer}/adjustments");
    let (st, v) = call(
        &admin,
        "POST",
        &path,
        Some(json!({"amount": {"amount": "12.50", "currency": "USD"}, "reason": "goodwill"})),
        Some("adj-5"),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["balance"]["currency"], "USD");
    assert_eq!(v["balance"]["amount"], "12.50");
    assert!(v.get("credit_limit").is_none(), "no credit line in USD");
    // An IRR adjustment still answers with the IRR wallet, untouched by the USD one.
    let (_, v) = call(
        &admin,
        "POST",
        &path,
        Some(json!({"amount": {"amount": "1000", "currency": "IRR"}, "reason": "goodwill"})),
        Some("adj-6"),
    )
    .await;
    assert_eq!(v["balance"]["currency"], "IRR");
    assert_eq!(v["balance"]["amount"], "1000");
}

#[tokio::test]
async fn the_most_negative_amount_is_refused_not_a_panic() {
    let t = db().await;
    let w = WalletService;
    let user = kit_db::new_id();
    let mut c = t.db().pool().acquire().await.expect("conn");
    let r = w
        .debit(&mut c, user, Money::irr(i64::MIN), mv("x", "min"))
        .await;
    assert!(matches!(r, Err(WalletError::Invalid(_))), "{r:?}");
    let r = mod_wallet::ledger::post(
        &mut c,
        user,
        Money::irr(i64::MIN),
        &mv("adjustment", "min2"),
    )
    .await;
    assert!(matches!(r, Err(WalletError::Invalid("overflow"))), "{r:?}");
}

#[tokio::test]
async fn one_key_used_by_two_users_at_once_is_a_domain_error_not_a_500() {
    let t = db().await;
    let (a, b) = (kit_db::new_id(), kit_db::new_id());
    let pool = t.db().pool().clone();
    let run = |user: Uuid| {
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await.expect("tx");
            let r = mod_wallet::ledger::post(
                &mut tx,
                user,
                Money::irr(1_000),
                &mv("refund", "shared-key"),
            )
            .await;
            // Hold the transaction open a moment so the other one really races the insert.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if r.is_ok() {
                tx.commit().await.expect("commit");
            }
            r
        }
    };
    let (ra, rb) = tokio::join!(run(a), run(b));
    let (ok, err) = match (&ra, &rb) {
        (Ok(_), Err(e)) | (Err(e), Ok(_)) => (true, e),
        other => panic!("exactly one must win: {other:?}"),
    };
    assert!(ok);
    assert!(
        matches!(err, WalletError::Invalid("idempotency_mismatch")),
        "{err:?}"
    );
    let n: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM wallet.transactions WHERE idempotency_key = 'shared-key'",
    )
    .fetch_one(t.db().pool())
    .await
    .expect("count");
    assert_eq!(n, 1);
}

/// A malformed `Idempotency-Key` is refused instead of being ignored (shared platform parser).
#[tokio::test]
async fn adjust_refuses_a_malformed_idempotency_key() {
    let t = db().await;
    let (staff, customer) = (kit_db::new_id(), kit_db::new_id());
    let admin = app(&t, staff, &["wallet.view", "wallet.adjust"]);
    let path = format!("/api/v1/admin/wallets/{customer}/adjustments");
    let body = json!({"amount": {"amount": "1000", "currency": "IRR"}, "reason": "gift card"});
    for bad in ["two words", "a\tb", &"k".repeat(129)] {
        let (st, v) = call(&admin, "POST", &path, Some(body.clone()), Some(bad)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
        assert!(v["error"]["fields"]["Idempotency-Key"].is_array(), "{v}");
    }
    let me = app(&t, customer, &[]);
    let (_, w) = call(&me, "GET", "/api/v1/wallet", None, None).await;
    assert_ne!(w["balance"]["amount"], "1000", "nothing was posted");
}

/// A few extra zeros are refused in both directions, and nothing is posted.
#[tokio::test]
async fn an_adjustment_above_the_maximum_is_refused() {
    let t = db().await;
    let (staff, customer) = (kit_db::new_id(), kit_db::new_id());
    let admin = app(&t, staff, &["wallet.view", "wallet.adjust"]);
    let path = format!("/api/v1/admin/wallets/{customer}/adjustments");
    let body = |amount: &str, currency: &str| json!({"amount": {"amount": amount, "currency": currency}, "reason": "correction"});
    let irr = mod_wallet::DEFAULT_MAX_ADJUSTMENT_IRR;
    for (i, (amount, currency, max)) in [
        ((irr + 1).to_string(), "IRR", irr.to_string()),
        ((-irr - 1).to_string(), "IRR", irr.to_string()),
        (i64::MAX.to_string(), "IRR", irr.to_string()),
        (i64::MIN.to_string(), "IRR", irr.to_string()),
        ("100000.01".to_owned(), "USD", "100000.00".to_owned()),
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("max-{i}");
        let (st, v) = call(
            &admin,
            "POST",
            &path,
            Some(body(&amount, currency)),
            Some(&key),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{amount}: {v}");
        assert_eq!(v["error"]["code"], "adjustment_above_max", "{v}");
        assert!(v["error"]["fields"]["amount"].is_array(), "{v}");
        assert_eq!(v["error"]["fields"]["max"], json!([max]), "{v}");
    }
    let posted: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM wallet.transactions")
        .fetch_one(t.db().pool())
        .await
        .unwrap();
    assert_eq!(posted, 0);
    // The maximum itself passes.
    let (st, v) = call(
        &admin,
        "POST",
        &path,
        Some(body(&irr.to_string(), "IRR")),
        Some("ok"),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
}

/// What the audit log shows of an adjustment: who, for whom, how much and when, never the reason.
#[tokio::test]
async fn staff_adjustments_are_in_the_audit_log() {
    use ports::audit::{AuditFilter, AuditSource};
    let t = db().await;
    let (staff, customer) = (kit_db::new_id(), kit_db::new_id());
    let admin = app(&t, staff, &["wallet.view", "wallet.adjust"]);
    let path = format!("/api/v1/admin/wallets/{customer}/adjustments");
    for (key, amount, currency) in [
        ("a", "2500000000", "IRR"),
        ("b", "-300", "IRR"),
        ("c", "12.50", "USD"),
    ] {
        let body = json!({"amount": {"amount": amount, "currency": currency}, "reason": "Sara called about it"});
        let (st, v) = call(&admin, "POST", &path, Some(body), Some(key)).await;
        assert_eq!(st, StatusCode::CREATED, "{v}");
    }
    // Other movements are not a staff member's act.
    let mut tx = t.db().pool().begin().await.unwrap();
    WalletService
        .credit(&mut tx, customer, Money::irr(1_000), mv("topup", "t"))
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut conn = t.db().pool().acquire().await.unwrap();
    let mine = AuditFilter {
        actor: Some(staff),
        object_id: Some(customer),
        ..AuditFilter::default()
    };
    for filter in [AuditFilter::default(), mine] {
        let rows = mod_wallet::AuditService
            .entries(&mut conn, &filter, None, 10)
            .await
            .unwrap();
        let summaries: Vec<&str> = rows.iter().map(|r| r.summary.as_str()).collect();
        assert_eq!(
            summaries,
            [
                "amount_minor=1250 currency=USD",
                "amount_minor=-300 currency=IRR",
                "amount_minor=2500000000 currency=IRR"
            ]
        );
        assert!(rows.iter().all(|r| r.action == "wallet.adjustment"
            && r.object_kind == "user"
            && r.object_id == Some(customer)
            && r.actor_id == Some(staff)));
    }
    let actors = mod_wallet::AuditService
        .actors(&mut conn, 10)
        .await
        .unwrap();
    assert_eq!(actors, [staff]);
}

/// Posting an adjustment without `Idempotency-Key` is refused (the key is required).
#[tokio::test]
async fn adjust_requires_an_idempotency_key() {
    let t = db().await;
    let (staff, customer) = (kit_db::new_id(), kit_db::new_id());
    let admin = app(&t, staff, &["wallet.view", "wallet.adjust"]);
    let path = format!("/api/v1/admin/wallets/{customer}/adjustments");
    let body = json!({"amount": {"amount": "1000", "currency": "IRR"}, "reason": "gift card"});
    let (st, v) = call(&admin, "POST", &path, Some(body.clone()), None).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["error"]["code"], "validation_failed", "{v}");
    assert_eq!(
        v["error"]["fields"]["Idempotency-Key"],
        json!([fa("field_required")]),
        "{v}"
    );
    let me = app(&t, customer, &[]);
    let (_, w) = call(&me, "GET", "/api/v1/wallet", None, None).await;
    assert_ne!(w["balance"]["amount"], "1000", "nothing was posted");
    let (st, v) = call(&admin, "POST", &path, Some(body), Some("adj-ok")).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
}

/// Every wallet route answers malformed input with the standard error body: a bad path id is 404
/// `not_found`, a query that does not parse is 422 `validation_failed` on `query`.
#[tokio::test]
async fn malformed_ids_and_queries_use_the_standard_error_body() {
    let t = db().await;
    let user = kit_db::new_id();
    let staff = app(
        &t,
        user,
        &[
            "wallet.view",
            "wallet.adjust",
            "wallet.integrity",
            "wallet.export",
            "reports.view",
            "reseller.access",
        ],
    );
    const ADMIN: &str = "/api/v1/admin/wallets";
    for uri in [
        "/api/v1/wallet/transactions?page=abc".to_owned(),
        format!("{ADMIN}/{user}/transactions?page=abc"),
        "/api/v1/admin/wallet/integrity?fresh=abc".to_owned(),
        // These have text fields only: a repeated field is what does not parse.
        "/api/v1/reseller/wallet/transactions/export?from=a&from=b".to_owned(),
        format!("{ADMIN}/{user}/transactions/export?from=a&from=b"),
        "/api/v1/admin/wallet/transactions/export?from=a&from=b".to_owned(),
        "/api/v1/admin/reports/wallet?from=a&from=b".to_owned(),
        "/api/v1/admin/reports/wallet/export?from=a&from=b".to_owned(),
    ] {
        let (st, v) = call(&staff, "GET", &uri, None, None).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {v}");
        assert_eq!(v["error"]["code"], "validation_failed", "{uri}: {v}");
        assert_eq!(
            v["error"]["fields"]["query"],
            json!([fa("field_invalid")]),
            "{uri}: {v}"
        );
    }
    let body = json!({"amount": {"amount": "1000", "currency": "IRR"}, "reason": "gift card"});
    for (method, uri, body) in [
        ("GET", format!("{ADMIN}/not-a-uuid"), None),
        ("GET", format!("{ADMIN}/not-a-uuid/transactions"), None),
        (
            "GET",
            format!("{ADMIN}/not-a-uuid/transactions/export"),
            None,
        ),
        (
            "POST",
            format!("{ADMIN}/not-a-uuid/adjustments"),
            Some(body),
        ),
    ] {
        let (st, v) = call(&staff, method, &uri, body, Some("bad-id")).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{uri}: {v}");
        assert_eq!(v["error"]["code"], "not_found", "{uri}: {v}");
    }
}

/// Rows an adjustment could leave: accounts, transactions (they carry the idempotency key) and
/// entries.
async fn ledger_rows(t: &TestDb) -> i64 {
    kit_db::sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM wallet.accounts) + (SELECT count(*) FROM wallet.transactions)
              + (SELECT count(*) FROM wallet.entries)",
    )
    .fetch_one(t.db().pool())
    .await
    .expect("rows")
}

/// A mistyped user id funds nobody: 404, and no account, ledger row or idempotency key stays
/// behind, so the same key still works for the right user.
#[tokio::test]
async fn adjusting_an_unknown_user_is_404_and_leaves_nothing() {
    let t = db().await;
    let (staff, customer, typo) = (kit_db::new_id(), kit_db::new_id(), kit_db::new_id());
    let directory = Directory {
        unknown: vec![typo],
    };
    let admin = app_on(
        Wallet::new(t.db().clone()).with_user_directory(Arc::new(directory)),
        staff,
        &["wallet.adjust"],
    );
    let body = json!({"amount": {"amount": "1000", "currency": "IRR"}, "reason": "gift card"});
    let path = |user: Uuid| format!("/api/v1/admin/wallets/{user}/adjustments");
    for _ in 0..2 {
        let (st, v) = call(
            &admin,
            "POST",
            &path(typo),
            Some(body.clone()),
            Some("typo-1"),
        )
        .await;
        assert_eq!(
            (st, v["error"]["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found")),
            "{v}"
        );
        assert_eq!(ledger_rows(&t).await, 0);
    }
    let (st, v) = call(
        &admin,
        "POST",
        &path(customer),
        Some(body.clone()),
        Some("typo-1"),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");

    // Without a directory nobody can be checked: refused, nothing posted.
    let before = ledger_rows(&t).await;
    let blind = app_on(Wallet::new(t.db().clone()), staff, &["wallet.adjust"]);
    let (st, v) = call(&blind, "POST", &path(customer), Some(body), Some("blind-1")).await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("customer_lookup_unavailable")
        ),
        "{v}"
    );
    assert_eq!(ledger_rows(&t).await, before);
}

/// The reason is 3 to 500 characters, counted in characters (Persian letters are two bytes).
#[tokio::test]
async fn an_adjustment_reason_is_at_most_500_characters() {
    let t = db().await;
    let (staff, customer) = (kit_db::new_id(), kit_db::new_id());
    let admin = app(&t, staff, &["wallet.adjust"]);
    let path = format!("/api/v1/admin/wallets/{customer}/adjustments");
    let body =
        |reason: String| json!({"amount": {"amount": "1000", "currency": "IRR"}, "reason": reason});
    let (st, v) = call(
        &admin,
        "POST",
        &path,
        Some(body("\u{645}".repeat(501))),
        Some("long-1"),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["error"]["code"], "validation_failed", "{v}");
    assert_eq!(
        v["error"]["fields"]["reason"],
        json!([fa("field_too_long")]),
        "{v}"
    );
    assert_eq!(ledger_rows(&t).await, 0);
    let (st, v) = call(
        &admin,
        "POST",
        &path,
        Some(body(format!(" {} ", "\u{645}".repeat(500)))),
        Some("long-2"),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
}

#[tokio::test]
async fn staff_cannot_adjust_their_own_wallet() {
    let t = db().await;
    let staff = kit_db::new_id();
    let admin = app(&t, staff, &["wallet.view", "wallet.adjust"]);
    for amount in ["1000", "-1000"] {
        let (st, v) = call(
            &admin,
            "POST",
            &format!("/api/v1/admin/wallets/{staff}/adjustments"),
            Some(json!({"amount": {"amount": amount, "currency": "IRR"}, "reason": "for me"})),
            Some("own-1"),
        )
        .await;
        assert_eq!(
            (st, v["error"]["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("own_wallet"))
        );
    }
    let posted: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM wallet.transactions")
        .fetch_one(t.db().pool())
        .await
        .expect("count");
    assert_eq!(posted, 0);
}

/// The Persian text the API puts in `error.fields` for a field code (the platform translates the
/// common codes, so a client never sees the bare code).
fn fa(code: &str) -> &'static str {
    kit_http::i18n::lookup(code, kit_http::i18n::Locale::Fa).unwrap_or("untranslated field code")
}
