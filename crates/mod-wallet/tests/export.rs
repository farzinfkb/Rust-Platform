//! Staff-side ledger CSV export: `wallet.export`, one wallet or all, the
//! formula-safe cells, the range and row caps, and that reading never writes.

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
    movement_by(t, user, kind, currency, amount, at, reason, None).await;
}

#[allow(clippy::too_many_arguments, reason = "one row of the fixture")]
async fn movement_by(
    t: &TestDb,
    user: Uuid,
    kind: &str,
    currency: &str,
    amount: i64,
    at: &str,
    reason: Option<&str>,
    actor: Option<Uuid>,
) {
    let customer = account(t, Some(user), "user", currency, 0).await;
    let system = account(t, None, &format!("system:{kind}"), currency, 0).await;
    let tx = Uuid::now_v7();
    let mut c = t.db().pool().begin().await.expect("tx");
    sqlx::query(
        "INSERT INTO wallet.transactions (id, kind, subject_kind, subject_id, idempotency_key, created_at, reason, actor)
         VALUES ($1, $2, 'test', $3, $4, $5::timestamptz, $6, $7)",
    )
    .bind(tx)
    .bind(kind)
    .bind(Uuid::now_v7())
    .bind(tx.to_string())
    .bind(at)
    .bind(reason)
    .bind(actor)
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

const ONE: &str = "/api/v1/admin/wallets";
const ALL: &str = "/api/v1/admin/wallet/transactions/export";
const HEADER: &str = "id,created_at,user_id,kind,amount,currency,balance_after,subject_kind,subject_id,actor_id,reason";

fn one(user: Uuid) -> String {
    format!("{ONE}/{user}/transactions/export")
}

/// Every account balance plus the row counts of the ledger tables.
async fn snapshot(t: &TestDb) -> (Vec<(Uuid, i64)>, i64, i64) {
    let balances = sqlx::query_as("SELECT id, balance FROM wallet.accounts ORDER BY id")
        .fetch_all(t.db().pool())
        .await
        .expect("balances");
    let entries = sqlx::query_scalar("SELECT count(*) FROM wallet.entries")
        .fetch_one(t.db().pool())
        .await
        .expect("entries");
    let txs = sqlx::query_scalar("SELECT count(*) FROM wallet.transactions")
        .fetch_one(t.db().pool())
        .await
        .expect("transactions");
    (balances, entries, txs)
}

#[tokio::test]
async fn export_needs_its_own_permission_and_is_seeded_to_nobody() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let u = Uuid::now_v7();
    movement(&t, u, "topup", "IRR", 1_000, "2026-12-14T09:00:00Z").await;
    assert!(mod_wallet::PERMISSIONS.contains(&"wallet.export"));
    for perms in [
        &[][..],
        &["wallet.view"],
        &["wallet.adjust"],
        &["wallet.integrity"],
        &["reports.view"],
        &["reseller.access"],
    ] {
        for path in [one(u), ALL.to_owned()] {
            let (s, _, _) = raw(&app(&t, perms), &path).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{perms:?} {path}");
        }
    }
    let ok = app(&t, &["wallet.export"]);
    for path in [one(u), ALL.to_owned()] {
        let (s, h, _) = raw(&ok, &path).await;
        assert_eq!(s, StatusCode::OK, "{path}");
        assert_eq!(h["content-type"], "text/csv; charset=utf-8");
        assert_eq!(h["cache-control"], "no-store");
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert!(
            h["content-disposition"]
                .to_str()
                .unwrap()
                .starts_with("attachment; filename=\"wallet-ledger")
        );
    }
}

#[tokio::test]
async fn export_carries_the_seeded_ledger_of_one_wallet_or_all() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let (a, b, staff) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    movement(&t, a, "topup", "IRR", 5_000_000, "2026-12-10T09:00:00Z").await;
    movement(
        &t,
        a,
        "invoice_payment",
        "IRR",
        -2_000_000,
        "2026-12-14T10:00:00Z",
    )
    .await;
    movement_by(
        &t,
        a,
        "adjustment",
        "IRR",
        -300_000,
        "2026-12-14T11:00:00Z",
        Some("Chargeback, case 7"),
        Some(staff),
    )
    .await;
    movement(&t, a, "topup", "IRR", 1_000_000, "2026-12-20T10:00:00Z").await; // outside
    movement(&t, a, "topup", "USD", 2500, "2026-12-14T12:00:00Z").await;
    movement(&t, b, "topup", "IRR", 7_777_000, "2026-12-14T10:30:00Z").await;
    let a_irr: String =
        sqlx::query_scalar("SELECT id::text FROM wallet.entries e WHERE e.amount = -2000000")
            .fetch_one(t.db().pool())
            .await
            .expect("entry id");

    let staff_app = app(&t, &["wallet.export"]);
    let q = "from=2026-12-14&to=2026-12-15";
    let (s, _, body) = raw(&staff_app, &format!("{}?{q}", one(a))).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(body.starts_with('\u{feff}'));
    let l = csv_lines(&body);
    assert_eq!(l[0], HEADER);
    // a's three entries of the day, newest first; the other days, the other user and the system
    // counter-entries are absent.
    assert_eq!(l.len(), 4, "{body}");
    assert!(
        l[1].contains(&format!(",2026-12-14T12:00:00Z,{a},topup,25.00,USD,")),
        "{}",
        l[1]
    );
    assert!(
        l[2].contains(&format!(
            ",2026-12-14T11:00:00Z,{a},adjustment,-300000,IRR,"
        )),
        "{}",
        l[2]
    );
    assert!(
        l[2].ends_with(&format!(",{staff},\"Chargeback, case 7\"")),
        "{}",
        l[2]
    );
    assert!(l[3].starts_with(&format!("{a_irr},")), "{}", l[3]);
    assert!(
        l[3].contains(&format!(",{a},invoice_payment,-2000000,IRR,")),
        "{}",
        l[3]
    );
    assert!(!body.contains("7777000"));
    // Fixed columns: no contact fields can appear.
    assert!(
        l.iter()
            .all(|r| !r.contains('@') || r.contains("Chargeback"))
    );

    // All wallets: both users' entries in the range (4 user entries), still no system rows.
    let (s, _, body) = raw(&staff_app, &format!("{ALL}?{q}")).await;
    assert_eq!(s, StatusCode::OK);
    let l = csv_lines(&body);
    assert_eq!(l[0], HEADER);
    assert_eq!(l.len(), 5, "{body}");
    assert!(
        l.iter()
            .any(|r| r.contains(&format!(",{b},topup,7777000,IRR,")))
    );
    assert!(l[1..].iter().all(|r| !r.contains("system:")));
    // Newest first across wallets.
    let times: Vec<&str> = l[1..]
        .iter()
        .map(|r| r.split(',').nth(1).unwrap())
        .collect();
    let mut sorted = times.clone();
    sorted.sort_unstable_by(|x, y| y.cmp(x));
    assert_eq!(times, sorted);

    // A wallet without entries, or an unknown user, gives a header only.
    let (s, _, body) = raw(&staff_app, &format!("{}?{q}", one(Uuid::now_v7()))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(csv_lines(&body), [HEADER]);
}

#[tokio::test]
async fn export_cells_are_formula_safe() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let u = Uuid::now_v7();
    movement(&t, u, "topup", "IRR", 10_000, "2026-12-01T09:00:00Z").await;
    let reasons = [
        "=HYPERLINK(\"http://x\")",
        "+1+1",
        "-2+3",
        "@SUM(A1)",
        "\tcmd",
        "fine, with comma",
        "line\nbreak",
    ];
    for (i, r) in reasons.iter().enumerate() {
        movement_with(
            &t,
            u,
            "adjustment",
            "IRR",
            -100 - i as i64,
            &format!("2026-12-14T1{i}:00:00Z"),
            Some(r),
        )
        .await;
    }
    let staff_app = app(&t, &["wallet.export"]);
    for path in [one(u), ALL.to_owned()] {
        let (s, _, body) = raw(&staff_app, &format!("{path}?from=2026-12-14&to=2026-12-15")).await;
        assert_eq!(s, StatusCode::OK);
        let text = body.trim_start_matches('\u{feff}');
        for needle in [
            ",\"'=HYPERLINK(\"\"http://x\"\")\"\r\n",
            ",'+1+1\r\n",
            ",'-2+3\r\n",
            ",'@SUM(A1)\r\n",
            ",'\tcmd\r\n",
            ",\"fine, with comma\"\r\n",
            ",\"line\nbreak\"\r\n",
        ] {
            assert!(
                text.contains(needle),
                "{path}: missing {needle:?} in {text:?}"
            );
        }
        // Negative amounts are numbers, never prefixed.
        assert!(text.contains(",adjustment,-100,IRR,"), "{text}");
        assert!(!text.contains(",'-100"), "{text}");
    }
}

#[tokio::test]
async fn export_range_and_row_caps_answer_422() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let u = Uuid::now_v7();
    movement(&t, u, "topup", "IRR", 1_000, "2026-12-14T09:00:00Z").await;
    let staff_app = app(&t, &["wallet.export"]);
    for path in [one(u), ALL.to_owned()] {
        for q in [
            "from=2026-12-05&to=2026-12-01", // reversed
            "from=2025-01-01&to=2026-12-01", // more than 400 days
            "from=oops",
            "to=2026-13-45",
        ] {
            let (s, _, body) = raw(&staff_app, &format!("{path}?{q}")).await;
            assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{path} {q}: {body}");
        }
        // Exactly the longest range is fine.
        let (s, _, _) = raw(&staff_app, &format!("{path}?from=2025-11-01&to=2026-12-06")).await;
        assert_eq!(s, StatusCode::OK, "{path}");
    }
    // A malformed user id cannot exist: the standard 404, not an export.
    let (s, _, body) = raw(&staff_app, &format!("{ONE}/not-a-uuid/transactions/export")).await;
    let v: serde_json::Value = serde_json::from_str(&body).expect("error envelope");
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("not_found")),
        "{body}"
    );

    // 50 001 customer entries in one day: refused before any byte is streamed, with the code.
    let heavy = Uuid::now_v7();
    let customer = account(&t, Some(heavy), "user", "IRR", 0).await;
    let system = account(&t, None, "system:topup", "IRR", 0).await;
    sqlx::query(
        "INSERT INTO wallet.transactions (id, kind, subject_kind, subject_id, idempotency_key, created_at)
         SELECT gen_random_uuid(), 'topup', 'test', gen_random_uuid(), 'bulk:' || g,
                '2026-11-01T10:00:00Z'::timestamptz + g * interval '1 second'
           FROM generate_series(1, 50001) g",
    )
    .execute(t.db().pool())
    .await
    .expect("bulk transactions");
    sqlx::query(
        "INSERT INTO wallet.entries (id, transaction_id, account_id, amount, currency, created_at)
         SELECT gen_random_uuid(), t.id, x.account, x.amount, 'IRR', t.created_at
           FROM wallet.transactions t
           CROSS JOIN (VALUES ($1::uuid, 1::bigint), ($2::uuid, -1::bigint)) AS x(account, amount)
          WHERE t.idempotency_key LIKE 'bulk:%'",
    )
    .bind(customer)
    .bind(system)
    .execute(t.db().pool())
    .await
    .expect("bulk entries");
    for path in [one(heavy), ALL.to_owned()] {
        let (s, h, body) = raw(&staff_app, &format!("{path}?from=2026-11-01&to=2026-11-03")).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert!(body.contains("export_too_large"), "{body}");
        assert_ne!(h["content-type"], "text/csv; charset=utf-8");
    }
    // A narrower range of the same history works.
    let (s, _, body) = raw(
        &staff_app,
        &format!(
            "{}?from=2026-11-01T10:00:00Z&to=2026-11-01T10:00:11Z",
            one(heavy)
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(csv_lines(&body).len(), 11, "header + 10 entries");
}

#[tokio::test]
async fn exporting_never_changes_the_ledger_or_a_balance() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
    movement(&t, a, "topup", "IRR", 5_000_000, "2026-12-14T09:00:00Z").await;
    movement(&t, b, "topup", "USD", 900, "2026-12-14T09:30:00Z").await;
    movement_with(
        &t,
        a,
        "adjustment",
        "IRR",
        -1,
        "2026-12-14T10:00:00Z",
        Some("=x"),
    )
    .await;
    let before = snapshot(&t).await;
    let staff_app = app(&t, &["wallet.export"]);
    for path in [one(a), one(b), ALL.to_owned()] {
        for q in ["", "?from=2026-12-14&to=2026-12-15", "?from=bad"] {
            let _ = raw(&staff_app, &format!("{path}{q}")).await;
        }
    }
    // Only GET exists on the routes: a write is refused.
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let resp = staff_app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(one(a))
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert!(
            resp.status().is_client_error(),
            "{method} -> {}",
            resp.status()
        );
    }
    assert_eq!(snapshot(&t).await, before);
}

#[tokio::test]
async fn the_reseller_export_refuses_a_range_over_the_row_cap_like_the_staff_one() {
    let t = TestDb::new(&[&mod_wallet::MIGRATIONS]).await;
    let me = Uuid::now_v7();
    let customer = account(&t, Some(me), "user", "IRR", 0).await;
    let system = account(&t, None, "system:topup", "IRR", 0).await;
    sqlx::query(
        "INSERT INTO wallet.transactions (id, kind, subject_kind, subject_id, idempotency_key, created_at)
         SELECT gen_random_uuid(), 'topup', 'test', gen_random_uuid(), 'bulk:' || g,
                '2026-11-01T10:00:00Z'::timestamptz + g * interval '1 second'
           FROM generate_series(1, 50001) g",
    )
    .execute(t.db().pool())
    .await
    .expect("bulk transactions");
    sqlx::query(
        "INSERT INTO wallet.entries (id, transaction_id, account_id, amount, currency, created_at)
         SELECT gen_random_uuid(), t.id, x.account, x.amount, 'IRR', t.created_at
           FROM wallet.transactions t
           CROSS JOIN (VALUES ($1::uuid, 1::bigint), ($2::uuid, -1::bigint)) AS x(account, amount)
          WHERE t.idempotency_key LIKE 'bulk:%'",
    )
    .bind(customer)
    .bind(system)
    .execute(t.db().pool())
    .await
    .expect("bulk entries");
    let reseller = app_as(&t, me, &["reseller.access"]);
    let path = "/api/v1/reseller/wallet/transactions/export";
    let (s, h, body) = raw(&reseller, &format!("{path}?from=2026-11-01&to=2026-11-03")).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("export_too_large"), "{body}");
    assert_ne!(h["content-type"], "text/csv; charset=utf-8");
    let (s, _, body) = raw(
        &reseller,
        &format!("{path}?from=2026-11-01T10:00:00Z&to=2026-11-01T10:00:11Z"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(csv_lines(&body).len(), 11, "header + 10 entries");

    // Downloads nobody reads keep their slot; the one too many is refused.
    let full = format!("{path}?from=2026-11-01T10:00:00Z&to=2026-11-01T10:59:00Z");
    let get = || {
        let request = Request::builder()
            .uri(&full)
            .body(Body::empty())
            .expect("request");
        reseller.clone().oneshot(request)
    };
    let mut unread = Vec::new();
    for _ in 0..3 {
        let response = get().await.expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        unread.push(response);
    }
    let refused = get().await.expect("response");
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(refused.headers().contains_key("retry-after"));
}
