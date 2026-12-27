//! Ledger integrity check: read-only verification of the wallet invariants.
//!
//! The check never fixes anything. It runs every query inside one `REPEATABLE READ READ ONLY`
//! transaction (a single snapshot, so a movement posted meanwhile cannot look like a mismatch),
//! then stores the result as the single row of `wallet.integrity_runs`. Violations are reported
//! as wallet (account) ids or ledger transaction ids only, capped at [`SAMPLE`] per check, and
//! logged at ERROR level with those ids and counts; nothing else (no amounts, no user ids).
//!
//! Invariants (see `migrations/0001_init.sql`):
//! * `balance_mismatch`: a customer wallet's cached balance equals the sum of its entries;
//! * `negative_balance`: customer wallets never go below minus their credit limit (zero without
//!   one; system accounts may);
//! * `balance_after_invalid`: every customer entry has a `balance_after` not below minus the
//!   largest limit the wallet ever had;
//! * `credit_limit_unrecorded`: a wallet's credit limit is what the changes recorded in `credit_changes`
//!   add up to;
//! * `balance_chain_broken`: every customer entry continues from the `balance_after` of another
//!   entry of the same wallet (or from zero), whatever the commit order;
//! * `currency_unsupported`: customer wallets are in rials or dollars;
//! * `transaction_unbalanced`: the entries of a transaction sum to zero per currency;
//! * `transaction_without_entries`: every transaction has entries;
//! * `entry_currency_mismatch`: an entry's currency is its account's currency;
//! * `entry_time_mismatch`: an entry has the time of its transaction, which the exports rely on;
//! * `idempotency_key_invalid`: keys are 1-200 characters (uniqueness is a database constraint).

use std::time::Duration;

use axum::{
    Json,
    extract::{FromRef, State},
};
use chrono::{DateTime, Utc};
use kit_db::sqlx::{self, PgPool};
use kit_db::{SessionTimeouts, Uuid};
use kit_http::{ApiError, Query as Qs};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Wallet,
    routes::{db_err, slot},
};

/// Most ids listed per check.
pub(crate) const SAMPLE: i64 = 50;

/// What a violation id refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IdKind {
    /// A wallet account.
    Wallet,
    /// A ledger transaction.
    Transaction,
}

/// The result of one invariant.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct IntegrityCheck {
    /// Invariant code, e.g. `balance_mismatch`.
    pub code: String,
    /// What `ids` are: wallet (account) ids or ledger transaction ids.
    pub id_kind: IdKind,
    /// How many wallets/transactions violate it (0 = holds).
    pub violations: i64,
    /// Up to 50 offending ids.
    pub ids: Vec<Uuid>,
}

/// The result of one run over the whole ledger.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct IntegrityReport {
    /// When the run started.
    pub ran_at: DateTime<Utc>,
    /// How long it took, in milliseconds.
    pub duration_ms: i64,
    /// True when every check holds.
    pub ok: bool,
    /// Customer wallets in the snapshot.
    pub wallets_checked: i64,
    /// Ledger transactions in the snapshot.
    pub transactions_checked: i64,
    /// Ledger entries in the snapshot.
    pub entries_checked: i64,
    /// One result per invariant.
    pub checks: Vec<IntegrityCheck>,
}

/// The last integrity report, and whether this call made it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IntegrityStatus {
    /// True when this call ran the check; false when it only returned the stored last run.
    pub ran_now: bool,
    /// The last run, null when the check never ran.
    pub report: Option<IntegrityReport>,
}

/// Asks for the last report or a new run.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct IntegrityQuery {
    /// `true` runs the check now (and stores it); default returns the last stored run.
    #[serde(default)]
    pub fresh: bool,
}

/// (code, id kind, SQL of a CTE-able `SELECT id` listing the violators).
const CHECKS: &[(&str, IdKind, &str)] = &[
    (
        "balance_mismatch",
        IdKind::Wallet,
        "SELECT a.id FROM wallet.accounts a
           LEFT JOIN (SELECT account_id, sum(amount) AS s FROM wallet.entries GROUP BY account_id) e
             ON e.account_id = a.id
          WHERE a.kind = 'user' AND a.balance::numeric <> coalesce(e.s, 0)",
    ),
    (
        "negative_balance",
        IdKind::Wallet,
        "SELECT id FROM wallet.accounts WHERE kind = 'user' AND balance < -credit_limit",
    ),
    (
        "balance_after_invalid",
        IdKind::Wallet,
        "SELECT DISTINCT e.account_id AS id FROM wallet.entries e
           JOIN wallet.accounts a ON a.id = e.account_id AND a.kind = 'user'
          WHERE e.balance_after IS NULL
             OR e.balance_after < -coalesce(
                (SELECT max(c.new_limit) FROM wallet.credit_changes c WHERE c.account_id = a.id), 0)",
    ),
    (
        // The steps add up to the limit in whatever order they are read; the rows carry no order that
        // holds over several processes.
        "credit_limit_unrecorded",
        IdKind::Wallet,
        "SELECT a.id FROM wallet.accounts a
          WHERE a.credit_limit <> coalesce(
                (SELECT sum(c.new_limit - c.old_limit) FROM wallet.credit_changes c
                  WHERE c.account_id = a.id), 0)",
    ),
    (
        "balance_chain_broken",
        IdKind::Wallet,
        "SELECT DISTINCT e.account_id AS id FROM wallet.entries e
           JOIN wallet.accounts a ON a.id = e.account_id AND a.kind = 'user'
          WHERE e.balance_after IS NOT NULL
            AND e.balance_after - e.amount <> 0
            AND NOT EXISTS (
                SELECT 1 FROM wallet.entries p
                 WHERE p.account_id = e.account_id AND p.id <> e.id
                   AND p.balance_after = e.balance_after - e.amount)",
    ),
    (
        // Amounts in a currency this module does not know are left out of lists and totals.
        "currency_unsupported",
        IdKind::Wallet,
        "SELECT id FROM wallet.accounts WHERE kind = 'user' AND currency NOT IN ('IRR', 'USD')",
    ),
    (
        "transaction_unbalanced",
        IdKind::Transaction,
        "SELECT DISTINCT transaction_id AS id FROM wallet.entries
          GROUP BY transaction_id, currency HAVING sum(amount) <> 0",
    ),
    (
        "transaction_without_entries",
        IdKind::Transaction,
        "SELECT t.id FROM wallet.transactions t
          WHERE NOT EXISTS (SELECT 1 FROM wallet.entries e WHERE e.transaction_id = t.id)",
    ),
    (
        "entry_currency_mismatch",
        IdKind::Transaction,
        "SELECT DISTINCT e.transaction_id AS id FROM wallet.entries e
           JOIN wallet.accounts a ON a.id = e.account_id WHERE e.currency <> a.currency",
    ),
    (
        "entry_time_mismatch",
        IdKind::Transaction,
        "SELECT DISTINCT e.transaction_id AS id FROM wallet.entries e
           JOIN wallet.transactions t ON t.id = e.transaction_id WHERE e.created_at <> t.created_at",
    ),
    (
        "idempotency_key_invalid",
        IdKind::Transaction,
        "SELECT id FROM wallet.transactions
          WHERE btrim(idempotency_key) = '' OR length(idempotency_key) > 200",
    ),
];

/// Longest single check: each reads the whole ledger, which the limit of a pool that serves requests
/// would cut off.
const CHECK_LIMIT: SessionTimeouts = SessionTimeouts {
    statement: Some(Duration::from_secs(15 * 60)),
    ..SessionTimeouts::NONE
};

/// Runs every check on one snapshot. Read-only.
async fn scan(pool: &PgPool) -> Result<IntegrityReport, sqlx::Error> {
    let ran_at = Utc::now();
    let started = std::time::Instant::now();
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    CHECK_LIMIT.set_local(&mut tx).await.map_err(|e| match e {
        kit_db::Error::Sqlx(e) => e,
        e => sqlx::Error::Configuration(Box::new(e)),
    })?;
    let mut checks = Vec::with_capacity(CHECKS.len());
    for (code, id_kind, violators) in CHECKS {
        // `violators` is a constant of this file, never user input.
        let sql = format!(
            "WITH v AS ({violators})
             SELECT (SELECT count(*) FROM v),
                    coalesce((SELECT array_agg(id) FROM (SELECT id FROM v ORDER BY id LIMIT {SAMPLE}) x),
                             '{{}}'::uuid[])"
        );
        let (violations, ids): (i64, Vec<Uuid>) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .fetch_one(&mut *tx)
            .await?;
        checks.push(IntegrityCheck {
            code: (*code).to_owned(),
            id_kind: *id_kind,
            violations,
            ids,
        });
    }
    let wallets_checked: i64 =
        sqlx::query_scalar("SELECT count(*) FROM wallet.accounts WHERE kind = 'user'")
            .fetch_one(&mut *tx)
            .await?;
    let transactions_checked: i64 = sqlx::query_scalar("SELECT count(*) FROM wallet.transactions")
        .fetch_one(&mut *tx)
        .await?;
    let entries_checked: i64 = sqlx::query_scalar("SELECT count(*) FROM wallet.entries")
        .fetch_one(&mut *tx)
        .await?;
    tx.rollback().await?;
    Ok(IntegrityReport {
        ran_at,
        duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        ok: checks.iter().all(|c| c.violations == 0),
        wallets_checked,
        transactions_checked,
        entries_checked,
        checks,
    })
}

impl Wallet {
    /// Runs the integrity check, logs the result (counts and ids only) and stores it as the last run,
    /// unless a run that started later is already stored. Reports only; it never changes the ledger.
    ///
    /// # Errors
    ///
    /// A database error, also when the stored result cannot be written.
    pub async fn run_integrity_check(&self) -> Result<IntegrityReport, sqlx::Error> {
        let report = scan(self.db().pool()).await?;
        // Logged first: a violation must be seen also when the result cannot be stored.
        for c in report.checks.iter().filter(|c| c.violations > 0) {
            tracing::error!(
                check = %c.code,
                violations = c.violations,
                ids = ?c.ids,
                "wallet ledger integrity violation"
            );
        }
        tracing::info!(
            ok = report.ok,
            wallets = report.wallets_checked,
            transactions = report.transactions_checked,
            entries = report.entries_checked,
            failed_checks = report.checks.iter().filter(|c| c.violations > 0).count(),
            duration_ms = report.duration_ms,
            "wallet ledger integrity check"
        );
        let stored = serde_json::to_value(&report).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
        sqlx::query(
            "INSERT INTO wallet.integrity_runs AS r (id, ran_at, ok, report) VALUES (1, $1, $2, $3)
             ON CONFLICT (id) DO UPDATE SET ran_at = $1, ok = $2, report = $3 WHERE r.ran_at <= $1",
        )
        .bind(report.ran_at)
        .bind(report.ok)
        .bind(stored)
        .execute(self.db().pool())
        .await?;
        Ok(report)
    }

    /// The stored result of the last run, if any.
    ///
    /// # Errors
    ///
    /// A database error, or a stored result that this version cannot read.
    pub async fn last_integrity_report(&self) -> Result<Option<IntegrityReport>, sqlx::Error> {
        let stored: Option<Value> =
            sqlx::query_scalar("SELECT report FROM wallet.integrity_runs WHERE id = 1")
                .fetch_optional(self.db().pool())
                .await?;
        stored
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))
    }
}

pub(crate) async fn integrity<S>(
    State(s): State<S>,
    Qs(q): Qs<IntegrityQuery>,
) -> Result<Json<IntegrityStatus>, ApiError>
where
    Wallet: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = Wallet::from_ref(&s);
    let report = if q.fresh {
        let slot = slot(&w.integrity_slot, "An integrity check is running")?;
        let wallet = w.clone();
        // On its own: a client that hangs up neither frees the slot early nor loses the result.
        let run = tokio::spawn(async move {
            let _slot = slot;
            wallet.run_integrity_check().await
        });
        let done = run.await.map_err(|_| ApiError::internal())?;
        Some(done.map_err(db_err)?)
    } else {
        w.last_integrity_report().await.map_err(db_err)?
    };
    Ok(Json(IntegrityStatus {
        ran_now: q.fresh,
        report,
    }))
}

pub(crate) fn integrity_example() -> Value {
    json!({
        "ran_now": false,
        "report": {
            "ran_at": "2026-12-14T00:30:02Z",
            "duration_ms": 41,
            "ok": false,
            "wallets_checked": 412,
            "transactions_checked": 5230,
            "entries_checked": 10460,
            "checks": [
                {"code": "balance_mismatch", "id_kind": "wallet", "violations": 1,
                 "ids": ["01938a6e-7c1d-7b3a-9f10-4c2b8d1e0a11"]},
                {"code": "negative_balance", "id_kind": "wallet", "violations": 0, "ids": []}
            ]
        }
    })
}
