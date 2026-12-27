//! Staff-side ledger CSV exports: one customer's or reseller's wallet, or
//! every wallet, over a date range. Read-only: the handlers only `SELECT`; nothing here calls
//! [`crate::ledger::post`] or touches a balance.

use axum::{
    extract::{FromRef, State},
    http::StatusCode,
    response::Response,
};
use chrono::{DateTime, Utc};
use kit_api::Caller;
use kit_db::Uuid;
use kit_http::{ApiError, Path, Query as Qs};
use kit_money::{Currency, Money};
use serde_json::{Value, json};

use crate::{
    Wallet as State_,
    csv::{CSV_INSTANT, CsvLine, file_day, send_rows},
    routes::{EXPORT_MAX_ROWS, LedgerExportQuery, db_err, export_range, slot},
};

/// Fixed columns. No names, e-mails or phones: a wallet is identified by its user id only
/// (exports carry no contact data). `actor_id` is the staff user of a manual movement.
const HEADER: &str = "id,created_at,user_id,kind,amount,currency,balance_after,subject_kind,subject_id,actor_id,reason";

/// The statements are static strings (no SQL is built from input): `$1` is the owner for one user
/// (uses the account index) and NULL for every user account.
macro_rules! ledger_sql {
    ($head:literal, $join:literal, $filter:literal, $tail:literal) => {
        concat!(
            $head,
            " FROM wallet.entries e
               JOIN wallet.accounts a ON a.id = e.account_id ",
            $join,
            " WHERE a.kind = 'user' AND ",
            $filter,
            " AND e.created_at >= $2 AND e.created_at < $3 ",
            $tail
        )
    };
}

/// Every entry has its transaction, so a count need not look for it.
macro_rules! count_sql {
    ($filter:literal) => {
        ledger_sql!("SELECT count(*) FROM (SELECT 1", "", $filter, "LIMIT $4) x")
    };
}

macro_rules! rows_sql {
    ($filter:literal) => {
        ledger_sql!(
            "SELECT e.id, e.created_at, a.owner_id, t.kind, e.amount, e.currency, e.balance_after,
                    t.subject_kind, t.subject_id, t.actor, t.reason",
            "JOIN wallet.transactions t ON t.id = e.transaction_id",
            $filter,
            "ORDER BY e.created_at DESC, e.id DESC LIMIT $4"
        )
    };
}

const ONE_COUNT: &str = count_sql!("a.owner_id = $1");
const ALL_COUNT: &str = count_sql!("$1::uuid IS NULL");
const ONE_ROWS: &str = rows_sql!("a.owner_id = $1");
/// An entry carries the time of its transaction (see [`crate::ledger::post`]), so the range holds for
/// both; said for both, neither table is read from end to end.
const ALL_ROWS: &str = rows_sql!("$1::uuid IS NULL AND t.created_at >= $2 AND t.created_at < $3");

pub(crate) fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "export_too_large",
        "Too many ledger rows in this range",
    )
    .field("from", "export_too_large")
}

/// A balance or amount as the ledger export shows it.
pub(crate) fn minor(v: i64, currency: &str) -> String {
    match Currency::from_code(currency) {
        Some(c) => Money::new(v, c).amount_string(),
        None => v.to_string(),
    }
}

/// The cells of one row, in the order of [`HEADER`].
fn write_line(line: &mut CsvLine, r: &Row) -> Option<()> {
    let (id, at, user, kind, amount, cur, after, sk, sid, by, reason) = r;
    line.clear();
    line.cell(id)
        .cell(at.format(CSV_INSTANT))
        .cell(user)
        .text(kind)
        .cell(minor(*amount, cur))
        .text(cur)
        .opt(after.map(|v| minor(v, cur)))
        .text(sk)
        .cell(sid)
        .opt(*by)
        .text(reason.as_deref().unwrap_or(""));
    Some(())
}

type Row = (
    Uuid,
    DateTime<Utc>,
    Uuid,
    String,
    i64,
    String,
    Option<i64>,
    String,
    Uuid,
    Option<Uuid>,
    Option<String>,
);

async fn export(
    w: &State_,
    actor: Uuid,
    scope: Option<Uuid>,
    q: &LedgerExportQuery,
    name: &'static str,
) -> Result<Response, ApiError> {
    let range = export_range(w, q).await?;
    let slot = slot(&w.staff_exports, "Too many exports are running")?;
    let (count_sql, rows_sql) = if scope.is_some() {
        (ONE_COUNT, ONE_ROWS)
    } else {
        (ALL_COUNT, ALL_ROWS)
    };
    // A range that would not fit is refused before streaming: a silently cut ledger is worse
    // than an error (the staff narrow the range and export in parts).
    let rows: i64 = kit_db::sqlx::query_scalar(count_sql)
        .bind(scope)
        .bind(range.from)
        .bind(range.to)
        .bind(EXPORT_MAX_ROWS + 1)
        .fetch_one(w.db().pool())
        .await
        .map_err(db_err)?;
    if rows > EXPORT_MAX_ROWS {
        return Err(too_large());
    }
    let pool = w.db().pool().clone();
    let today = file_day(Utc::now());
    Ok(kit_http::csv::stream(
        name,
        HEADER,
        &today,
        move |sink| async move {
            let _slot = slot;
            let rows = kit_db::sqlx::query_as::<_, Row>(rows_sql)
                .bind(scope)
                .bind(range.from)
                .bind(range.to)
                // One past the cap, so that rows added since the count break the download
                // instead of pushing the oldest ones out of it.
                .bind(EXPORT_MAX_ROWS + 1)
                .fetch(&pool);
            if let Some(n) = send_rows(
                sink,
                rows,
                EXPORT_MAX_ROWS,
                "wallet ledger (staff)",
                write_line,
            )
            .await
            {
                tracing::info!(actor = %actor, target_user = ?scope, rows = n, "staff wallet ledger exported");
            }
        },
    ))
}

/// `GET /admin/wallets/{user_id}/transactions/export` (`wallet.export`): one customer's or
/// reseller's ledger in the range.
pub(crate) async fn export_user<S>(
    State(s): State<S>,
    caller: Caller,
    Path(user): Path<Uuid>,
    Qs(q): Qs<LedgerExportQuery>,
) -> Result<Response, ApiError>
where
    State_: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = State_::from_ref(&s);
    export(&w, caller.user()?, Some(user), &q, "wallet-ledger").await
}

/// `GET /admin/wallet/transactions/export` (`wallet.export`): every wallet's ledger in the range.
pub(crate) async fn export_all<S>(
    State(s): State<S>,
    caller: Caller,
    Qs(q): Qs<LedgerExportQuery>,
) -> Result<Response, ApiError>
where
    State_: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = State_::from_ref(&s);
    export(&w, caller.user()?, None, &q, "wallet-ledger-all").await
}

pub(crate) fn csv_example() -> Value {
    json!(
        "id,created_at,user_id,kind,amount,currency,balance_after,subject_kind,subject_id,actor_id,reason\n\
         0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c10,2026-12-13T09:30:00Z,0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c0f,adjustment,-300000,IRR,1200000,user,0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c0f,0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c0e,Chargeback\n"
    )
}

#[cfg(test)]
mod tests;
