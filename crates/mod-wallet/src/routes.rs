//! HTTP handlers.

use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, StatusCode},
};
use chrono::{DateTime, Utc};
use kit_api::{Caller, Cursor, CursorPage, PageQuery};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody, Path, Query as Qs};
use kit_money::{Currency, Money};
use ports::Subject;
use ports::wallet::{Movement, WalletError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    Wallet as State_,
    csv::{CSV_INSTANT, CsvLine, file_day, send_rows},
    export, ledger,
};

/// A wallet's balance.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Wallet {
    /// Balance in rials (IRR); the UI shows toman. Negative only for a reseller using credit.
    pub balance: Money,
    /// The reseller credit limit; absent without a credit line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_limit: Option<Money>,
    /// What an order payment can take now (balance plus the unused credit); absent without a
    /// credit line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available: Option<Money>,
}

/// One movement of a wallet.
#[derive(Debug, Serialize, JsonSchema)]
pub struct LedgerEntry {
    /// Stable id.
    pub id: Uuid,
    /// Positive: money in; negative: money out.
    pub amount: Money,
    /// The balance right after this movement.
    pub balance_after: Money,
    /// invoice_payment, refund, topup, adjustment, referral_reward, referral_reversal, gift, opening_balance…
    pub kind: String,
    /// What the movement was for.
    pub subject: Subject,
    /// Shown for manual adjustments.
    pub reason: Option<String>,
    /// When it was booked.
    pub created_at: DateTime<Utc>,
}

/// Paging and filter of a wallet's movements.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct LedgerQuery {
    /// Page and page size.
    #[serde(flatten)]
    pub page: PageQuery,
    /// Only entries of this kind.
    #[serde(default)]
    pub kind: Option<String>,
    /// Keyset paging, newest first: the `next_cursor` of the previous page. Not together with
    /// `page` (422 `field_invalid`, also for a cursor that is not one). Skips the `OFFSET`, so a
    /// deep page costs as much as the first and entries posted meanwhile never repeat or hide an
    /// older one.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// A manual movement by staff.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Adjust {
    /// Signed: positive credits, negative debits. IRR or USD. At most 100,000,000,000 rials or
    /// 100,000 dollars either way, unless the server sets another maximum.
    pub amount: Money,
    /// Why, for the ledger and the customer: 3 to 500 characters after trimming.
    pub reason: String,
}

/// Longest adjustment reason, in characters.
const MAX_REASON: usize = 500;

/// Customer balances of one currency.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Liability {
    /// What the shop owes: the sum of the positive balances.
    pub total: Money,
    /// How many customer wallets hold this currency.
    pub wallets: i64,
    /// What resellers owe the shop (credit used): the sum of the negative balances, as a
    /// positive amount. Zero without credit.
    #[serde(default)]
    pub receivable: Option<Money>,
}

pub(crate) fn db_err(e: kit_db::sqlx::Error) -> ApiError {
    ApiError::logged("wallet database error", kit_db::Redacted(&e))
}

fn wallet_err(e: WalletError) -> ApiError {
    match e {
        WalletError::Insufficient { balance } => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "insufficient_balance",
            "Insufficient balance",
        )
        .field("amount", "insufficient_balance")
        .field("balance", balance.amount_string()),
        WalletError::Invalid("idempotency_mismatch") => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "idempotency_mismatch",
            "Idempotency key reused",
        ),
        WalletError::Invalid(what) => ApiError::validation().field("amount", what),
        WalletError::Port(p) => {
            tracing::error!(error = %p, "wallet port error");
            ApiError::internal()
        }
    }
}

async fn wallet_of(w: &State_, user: Uuid) -> Result<Wallet, ApiError> {
    let mut conn = w.db().pool().acquire().await.map_err(db_err)?;
    view_of(&mut conn, user).await
}

pub(crate) async fn view_of(
    conn: &mut kit_db::sqlx::PgConnection,
    user: Uuid,
) -> Result<Wallet, ApiError> {
    use ports::wallet::CreditLinePort;
    let line = crate::CreditLineService
        .get(conn, user)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "wallet credit line read failed");
            ApiError::internal()
        })?;
    let has_line = line.limit > 0;
    Ok(Wallet {
        balance: Money::irr(line.balance),
        credit_limit: has_line.then(|| Money::irr(line.limit)),
        available: has_line.then(|| Money::irr(line.available())),
    })
}

/// The wallet of one currency. The credit line exists for IRR only; a USD wallet is just its
/// balance.
pub(crate) async fn view_in(
    conn: &mut kit_db::sqlx::PgConnection,
    user: Uuid,
    currency: Currency,
) -> Result<Wallet, ApiError> {
    if currency == Currency::Irr {
        return view_of(conn, user).await;
    }
    let balance = ledger::balance(conn, user, currency)
        .await
        .map_err(db_err)?;
    Ok(Wallet {
        balance,
        credit_limit: None,
        available: None,
    })
}

async fn entries(
    w: &State_,
    user: Uuid,
    q: &LedgerQuery,
) -> Result<CursorPage<LedgerEntry>, ApiError> {
    type Row = (
        Uuid,
        i64,
        String,
        Option<i64>,
        String,
        String,
        Uuid,
        Option<String>,
        DateTime<Utc>,
    );
    let cursor = match q.cursor.as_deref().filter(|c| !c.is_empty()) {
        None => None,
        Some(_) if q.page.page() > 1 => {
            return Err(ApiError::validation().field("page", "field_invalid"));
        }
        Some(c) => Some(Cursor::decode(c)?),
    };
    let pool = w.db().pool();
    let count: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM wallet.entries e JOIN wallet.accounts a ON a.id = e.account_id
         JOIN wallet.transactions t ON t.id = e.transaction_id
         WHERE a.kind = 'user' AND a.owner_id = $1 AND ($2::text IS NULL OR t.kind = $2)",
    )
    .bind(user)
    .bind(&q.kind)
    .fetch_one(pool)
    .await
    .map_err(db_err)?;
    if q.page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    // Rows after the cursor: a row comparison the `entries_account` index answers directly.
    let after = if cursor.is_some() {
        " AND (e.created_at, e.id) < ($5::timestamptz, $6::uuid)"
    } else {
        ""
    };
    // Newest first per account, straight from its index, and then the few candidates together: sorting
    // all entries of the user would cost more with every movement.
    let query = kit_db::sqlx::query_as::<_, Row>(kit_db::sqlx::AssertSqlSafe(format!(
        "SELECT x.* FROM wallet.accounts a CROSS JOIN LATERAL (
            SELECT e.id, e.amount, e.currency, e.balance_after, t.kind, t.subject_kind, t.subject_id, t.reason, e.created_at
              FROM wallet.entries e JOIN wallet.transactions t ON t.id = e.transaction_id
             WHERE e.account_id = a.id AND ($2::text IS NULL OR t.kind = $2){after}
             ORDER BY e.created_at DESC, e.id DESC LIMIT $3 + $4) x
          WHERE a.kind = 'user' AND a.owner_id = $1
          ORDER BY x.created_at DESC, x.id DESC LIMIT $3 OFFSET $4"
    )))
    .bind(user)
    .bind(&q.kind)
    // One row more than the page tells whether a next page exists.
    .bind(q.page.limit() + 1)
    .bind(q.page.offset());
    let query = match cursor {
        Some(c) => query.bind(c.at).bind(c.id),
        None => query,
    };
    let mut rows: Vec<Row> = query.fetch_all(pool).await.map_err(db_err)?;
    let limit = usize::try_from(q.page.limit()).unwrap_or(usize::MAX);
    let next_cursor = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|r| Cursor { at: r.8, id: r.0 }.encode())
    } else {
        None
    };
    let results = rows
        .into_iter()
        .filter_map(|(id, amount, cur, after, kind, sk, sid, reason, at)| {
            let c = known(&cur)?;
            Some(LedgerEntry {
                id,
                amount: Money::new(amount, c),
                balance_after: Money::new(after.unwrap_or(0), c),
                kind,
                subject: Subject::new(sk, sid),
                reason,
                created_at: at,
            })
        })
        .collect();
    Ok(CursorPage {
        results,
        count,
        next_cursor,
    })
}

pub(crate) async fn get_wallet<S>(
    State(s): State<S>,
    caller: Caller,
) -> Result<Json<Wallet>, ApiError>
where
    State_: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    Ok(Json(
        wallet_of(&State_::from_ref(&s), caller.user()?).await?,
    ))
}

pub(crate) async fn my_transactions<S>(
    State(s): State<S>,
    caller: Caller,
    Qs(q): Qs<LedgerQuery>,
) -> Result<Json<CursorPage<LedgerEntry>>, ApiError>
where
    State_: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    Ok(Json(
        entries(&State_::from_ref(&s), caller.user()?, &q).await?,
    ))
}

/// The currency of a stored row. A row in another one can only come from outside this module; it is left
/// out and logged, and the integrity check reports its wallet as `currency_unsupported`.
pub(crate) fn known(code: &str) -> Option<Currency> {
    let currency = Currency::from_code(code);
    if currency.is_none() {
        tracing::error!(
            currency = code,
            "wallet row in an unknown currency left out"
        );
    }
    currency
}

/// A free slot, held until the permit is dropped; 429 when all are taken.
pub(crate) fn slot(
    slots: &Arc<Semaphore>,
    busy: &'static str,
) -> Result<OwnedSemaphorePermit, ApiError> {
    slots.clone().try_acquire_owned().map_err(|_| {
        ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", busy).retry_after(30)
    })
}

/// Rows one ledger export carries at most.
pub(crate) const EXPORT_MAX_ROWS: i64 = 50_000;

/// The range of a ledger export.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(crate) struct LedgerExportQuery {
    /// Start, inclusive: a date (`2026-12-01`, Tehran midnight) or an RFC 3339 instant.
    /// Default: 30 days before `to`.
    #[serde(default)]
    pub from: Option<String>,
    /// End, exclusive, same formats. Default: the start of tomorrow in Tehran.
    #[serde(default)]
    pub to: Option<String>,
}

/// The range of a ledger export: report rules (dates or instants, `[from, to)`, default the last
/// 30 days, at most 400 days; 422 otherwise).
pub(crate) async fn export_range(
    w: &State_,
    q: &LedgerExportQuery,
) -> Result<kit_db::report_range::ReportRange, ApiError> {
    let mut conn = w.db().pool().acquire().await.map_err(db_err)?;
    kit_db::report_range::resolve(&mut conn, q.from.as_deref(), q.to.as_deref())
        .await
        .map_err(|e| match e {
            kit_db::report_range::ResolveError::Range(r) => {
                ApiError::validation().field(r.field, r.code)
            }
            kit_db::report_range::ResolveError::Db(e) => db_err(e),
        })
}

/// `GET /reseller/wallet/transactions/export`: the caller's own ledger entries in the
/// range as CSV, newest first. Only the caller's wallet: there is no user parameter.
pub(crate) async fn export_my_ledger<S>(
    State(s): State<S>,
    caller: Caller,
    Qs(q): Qs<LedgerExportQuery>,
) -> Result<axum::response::Response, ApiError>
where
    State_: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = State_::from_ref(&s);
    let user = caller.user()?;
    let range = export_range(&w, &q).await?;
    let slot = slot(&w.own_exports, "Too many exports are running")?;
    // Like the staff export: a range that would not fit is refused before streaming, never cut.
    let rows: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT 1 FROM wallet.entries e
           JOIN wallet.accounts a ON a.id = e.account_id
          WHERE a.kind = 'user' AND a.owner_id = $1
            AND e.created_at >= $2 AND e.created_at < $3
          LIMIT $4) x",
    )
    .bind(user)
    .bind(range.from)
    .bind(range.to)
    .bind(EXPORT_MAX_ROWS + 1)
    .fetch_one(w.db().pool())
    .await
    .map_err(db_err)?;
    if rows > EXPORT_MAX_ROWS {
        return Err(export::too_large());
    }
    let pool = w.db().pool().clone();
    let today = file_day(Utc::now());
    Ok(kit_http::csv::stream(
        "wallet-ledger",
        "id,created_at,kind,amount,currency,balance_after,subject_kind,subject_id,reason",
        &today,
        move |sink| async move {
            let _slot = slot;
            let rows = kit_db::sqlx::query_as::<_, OwnRow>(
                "SELECT e.id, e.created_at, t.kind, e.amount, e.currency, e.balance_after,
                        t.subject_kind, t.subject_id, t.reason
                   FROM wallet.entries e
                   JOIN wallet.accounts a ON a.id = e.account_id
                   JOIN wallet.transactions t ON t.id = e.transaction_id
                  WHERE a.kind = 'user' AND a.owner_id = $1
                    AND e.created_at >= $2 AND e.created_at < $3
                  ORDER BY e.created_at DESC, e.id DESC LIMIT $4",
            )
            .bind(user)
            .bind(range.from)
            .bind(range.to)
            // One past the cap: see the staff export.
            .bind(EXPORT_MAX_ROWS + 1)
            .fetch(&pool);
            let written = send_rows(
                sink,
                rows,
                EXPORT_MAX_ROWS,
                "wallet ledger (own)",
                write_own_line,
            )
            .await;
            if let Some(n) = written {
                tracing::info!(user = %user, rows = n, "wallet ledger exported");
            }
        },
    ))
}

type OwnRow = (
    Uuid,
    DateTime<Utc>,
    String,
    i64,
    String,
    Option<i64>,
    String,
    Uuid,
    Option<String>,
);

fn write_own_line(line: &mut CsvLine, r: &OwnRow) -> Option<()> {
    let (id, at, kind, amount, cur, after, sk, sid, reason) = r;
    line.clear();
    line.cell(id)
        .cell(at.format(CSV_INSTANT))
        .text(kind)
        .cell(export::minor(*amount, cur))
        .text(cur)
        .opt(after.map(|v| export::minor(v, cur)))
        .text(sk)
        .cell(sid)
        .text(reason.as_deref().unwrap_or(""));
    Some(())
}

pub(crate) fn ledger_csv_example() -> Value {
    json!(
        "id,created_at,kind,amount,currency,balance_after,subject_kind,subject_id,reason\n\
         0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c10,2026-12-13T09:30:00Z,topup,500000,IRR,1500000,payment,0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c11,\n"
    )
}

pub(crate) async fn admin_wallet<S>(
    State(s): State<S>,
    Path(user): Path<Uuid>,
) -> Result<Json<Wallet>, ApiError>
where
    State_: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    Ok(Json(wallet_of(&State_::from_ref(&s), user).await?))
}

pub(crate) async fn admin_transactions<S>(
    State(s): State<S>,
    Path(user): Path<Uuid>,
    Qs(q): Qs<LedgerQuery>,
) -> Result<Json<CursorPage<LedgerEntry>>, ApiError>
where
    State_: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    Ok(Json(entries(&State_::from_ref(&s), user, &q).await?))
}

pub(crate) async fn adjust<S>(
    State(s): State<S>,
    caller: Caller,
    Path(user): Path<Uuid>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<Adjust>,
) -> Result<(StatusCode, Json<Wallet>), ApiError>
where
    State_: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let w = State_::from_ref(&s);
    let actor = caller.user()?;
    // Staff never post to their own wallet: a colleague does it.
    if user == actor {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "own_wallet",
            "own_wallet",
        ));
    }
    let reason = body.reason.trim().to_string();
    let length = reason.chars().count();
    if length > MAX_REASON {
        return Err(ApiError::validation().field("reason", "field_too_long"));
    }
    if length < 3 {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "reason_required",
            "Reason required",
        )
        .field("reason", "reason_required"));
    }
    // A currency without a maximum is one the ledger refuses below.
    if let Some(max) = w.max_adjustment(body.amount.currency)
        && body.amount.minor.unsigned_abs() > max.minor.max(0).unsigned_abs()
    {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "adjustment_above_max",
            "The amount is above the maximum",
        )
        .field("amount", "adjustment_above_max")
        .field("max", max.amount_string()));
    }
    // The required Idempotency-Key makes a retried click post once.
    let key = format!(
        "adjust:{actor}:{}",
        kit_api::idempotency::require_key(&headers)?
    );
    let movement = Movement {
        kind: "adjustment",
        subject: Subject::new("user", user),
        actor: Some(actor),
        reason: Some(reason),
        idempotency_key: key,
    };
    // Without the directory the user cannot be checked: refuse rather than guess.
    let users = w.users().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "customer_lookup_unavailable",
            "customer_lookup_unavailable",
        )
        .retry_after(60)
    })?;
    let mut tx = w.db().pool().begin().await.map_err(db_err)?;
    // A mistyped id must not open an ownerless wallet. The user row is locked before the ledger
    // rows, as wherever both are, and stays share-locked until the commit. An erased account
    // still has a row, so its remaining balance can be settled.
    let known = users.lock_status(&mut tx, user).await.map_err(|e| {
        tracing::error!(error = %e, "wallet user lookup failed");
        ApiError::internal()
    })?;
    if known.is_none() {
        return Err(ApiError::not_found());
    }
    ledger::post(&mut tx, user, body.amount, &movement)
        .await
        .map_err(wallet_err)?;
    // The response reflects the wallet that was adjusted (IRR or USD), not always the IRR one.
    let view = view_in(&mut tx, user, body.amount.currency).await?;
    tx.commit().await.map_err(db_err)?;
    tracing::info!(target_user = %user, actor = %actor, "manual wallet adjustment");
    Ok((StatusCode::CREATED, Json(view)))
}

/// Total customer balances per currency (also used by the admin wallet report).
pub(crate) async fn liability_rows(w: &State_) -> Result<Vec<Liability>, ApiError> {
    let rows: Vec<(String, Option<i64>, Option<i64>, i64)> = kit_db::sqlx::query_as(
        "SELECT currency, (sum(balance) FILTER (WHERE balance > 0))::bigint,
                (-sum(balance) FILTER (WHERE balance < 0))::bigint, count(*)
           FROM wallet.accounts WHERE kind = 'user' GROUP BY currency ORDER BY currency",
    )
    .fetch_all(w.db().pool())
    .await
    .map_err(db_err)?;
    Ok(rows
        .into_iter()
        .filter_map(|(c, total, owed, n)| {
            known(&c).map(|c| Liability {
                total: Money::new(total.unwrap_or(0), c),
                wallets: n,
                receivable: Some(Money::new(owed.unwrap_or(0), c)),
            })
        })
        .collect())
}

pub(crate) async fn liability<S>(State(s): State<S>) -> Result<Json<Vec<Liability>>, ApiError>
where
    State_: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    Ok(Json(liability_rows(&State_::from_ref(&s)).await?))
}

pub(crate) fn wallet_example() -> Value {
    json!({"balance": {"amount": "2500000", "currency": "IRR"}, "credit_limit": {"amount": "10000000", "currency": "IRR"}, "available": {"amount": "12500000", "currency": "IRR"}})
}

pub(crate) fn page_example() -> Value {
    json!({"results": [{
        "id": "01938a6e-7c1d-7b3a-9f10-4c2b8d1e0a11",
        "amount": {"amount": "-1200000", "currency": "IRR"},
        "balance_after": {"amount": "1300000", "currency": "IRR"},
        "kind": "invoice_payment",
        "subject": {"kind": "invoice", "id": "01938a6e-7c1d-7b3a-9f10-4c2b8d1e0a12"},
        "reason": null,
        "created_at": "2026-12-13T10:00:00Z"
    }], "count": 1, "next_cursor": null})
}

pub(crate) fn liability_example() -> Value {
    json!([{"total": {"amount": "985000000", "currency": "IRR"}, "wallets": 412, "receivable": {"amount": "0", "currency": "IRR"}}])
}

#[cfg(test)]
mod tests {
    use super::{CsvLine, DateTime, Utc, Uuid, write_own_line};

    /// The bytes of the customer's and reseller's ledger export.
    #[test]
    fn an_own_ledger_line_is_written_exactly() {
        let at: DateTime<Utc> = "2026-12-13T09:30:00.987654Z".parse().expect("instant");
        let mut line = CsvLine::default();
        let row = (
            Uuid::nil(),
            at,
            "adjustment".to_owned(),
            -2500,
            "USD".to_owned(),
            Some(100),
            "user".to_owned(),
            Uuid::nil(),
            Some("=اصلاح، \"دستی\", ۱".to_owned()),
        );
        write_own_line(&mut line, &row).expect("line");
        assert_eq!(
            line.as_row()[0],
            "00000000-0000-0000-0000-000000000000,2026-12-13T09:30:00Z,adjustment,-25.00,USD,1.00,\
             user,00000000-0000-0000-0000-000000000000,\"'=اصلاح، \"\"دستی\"\", ۱\""
        );
    }
}
