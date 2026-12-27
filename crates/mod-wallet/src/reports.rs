//! Admin wallet report (`reports.view`), computed on request from the ledger.
//!
//! Flows are the movements on **customer** accounts (system accounts are the other side of the
//! same transactions) booked in the range by the transaction's `created_at`, per currency and
//! ledger transaction kind:
//! * `topups`: credits of kind `topup` (gateway or crypto top-ups, gateway fallbacks included);
//! * `spends`: debits of kind `invoice_payment`;
//! * `refunds`: credits of kind `refund` (order refunds to the wallet);
//! * `adjustment_credits` / `adjustment_debits`: manual adjustments by staff, by sign;
//! * `rewards`: credits of kind `referral_reward`;
//! * `reward_reversals`: debits of kind `referral_reversal` (rewards taken back after a refund);
//! * `gifts`: credits of kind `gift` (redeemed gift codes);
//! * `other_credits` / `other_debits`: everything else, by sign: opening balances carried
//!   over from another system, and a kind or a direction not listed above.
//!
//! So the flows of a currency always add up to the change of all its customer balances in the
//! range. All amounts are positive; `liability` is the current total of customer balances (the same
//! numbers as `/admin/wallet/liability`, not limited to the range).

use axum::{
    Json,
    extract::{FromRef, State},
    response::Response,
};
use chrono::{DateTime, Utc};
use kit_db::report_range::{self, ResolveError};
use kit_http::{ApiError, Query as Qs};
use kit_money::{Currency, Money};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Wallet as State_,
    csv::file_day,
    routes::{Liability, db_err, known, liability_rows},
};

/// The range of the wallet report.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct WalletReportQuery {
    /// Start, inclusive: a date (`2026-12-01`, Tehran midnight) or an RFC 3339 instant.
    /// Default: 30 days before `to`.
    #[serde(default)]
    pub from: Option<String>,
    /// End, exclusive, same formats. Default: the start of tomorrow in Tehran.
    #[serde(default)]
    pub to: Option<String>,
}

/// What moved through customer wallets in one currency.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct WalletFlows {
    /// The currency of every amount here.
    pub currency: Currency,
    /// Paid in by customers.
    pub topups: Money,
    /// Spent on orders.
    pub spends: Money,
    /// Refunded to wallets.
    pub refunds: Money,
    /// Added by staff.
    pub adjustment_credits: Money,
    /// Taken by staff.
    pub adjustment_debits: Money,
    /// Referral rewards.
    pub rewards: Money,
    /// Rewards taken back after a refund.
    pub reward_reversals: Money,
    /// Redeemed gift codes.
    pub gifts: Money,
    /// Money in that no other field shows, such as opening balances.
    pub other_credits: Money,
    /// Money out that no other field shows.
    pub other_debits: Money,
}

impl WalletFlows {
    fn none(c: Currency) -> Self {
        let zero = Money::zero(c);
        WalletFlows {
            currency: c,
            topups: zero,
            spends: zero,
            refunds: zero,
            adjustment_credits: zero,
            adjustment_debits: zero,
            rewards: zero,
            reward_reversals: zero,
            gifts: zero,
            other_credits: zero,
            other_debits: zero,
        }
    }

    /// Books the sums of one kind. `None` when a total does not fit.
    fn add(&mut self, kind: &str, credit: i64, debit: i64) -> Option<()> {
        let (into, out_of) = match kind {
            "topup" => (&mut self.topups, &mut self.other_debits),
            "invoice_payment" => (&mut self.other_credits, &mut self.spends),
            "refund" => (&mut self.refunds, &mut self.other_debits),
            "adjustment" => (&mut self.adjustment_credits, &mut self.adjustment_debits),
            "referral_reward" => (&mut self.rewards, &mut self.other_debits),
            "referral_reversal" => (&mut self.other_credits, &mut self.reward_reversals),
            "gift" => (&mut self.gifts, &mut self.other_debits),
            _ => (&mut self.other_credits, &mut self.other_debits),
        };
        into.minor = into.minor.checked_add(credit)?;
        out_of.minor = out_of.minor.checked_add(debit)?;
        Some(())
    }
}

/// Wallet movements over a range, and the balances now.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct WalletReport {
    /// The range as resolved, `[from, to)`.
    pub from: DateTime<Utc>,
    /// End of the range, exclusive.
    pub to: DateTime<Utc>,
    /// One entry per currency that had movements in the range.
    pub flows: Vec<WalletFlows>,
    /// Current customer balances per currency.
    pub liability: Vec<Liability>,
}

pub(crate) async fn wallet_report<S>(
    State(s): State<S>,
    Qs(q): Qs<WalletReportQuery>,
) -> Result<Json<WalletReport>, ApiError>
where
    State_: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    Ok(Json(report(&State_::from_ref(&s), q).await?))
}

/// `GET /admin/reports/wallet/export`: the same report and filters as CSV.
pub(crate) async fn wallet_csv<S>(
    State(s): State<S>,
    Qs(q): Qs<WalletReportQuery>,
) -> Result<Response, ApiError>
where
    State_: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let r = report(&State_::from_ref(&s), q).await?;
    let blank = || String::new();
    let mut rows: Vec<Vec<String>> = r
        .flows
        .iter()
        .map(|f| {
            vec![
                "flows".to_owned(),
                f.currency.code().to_owned(),
                f.topups.amount_string(),
                f.spends.amount_string(),
                f.refunds.amount_string(),
                f.adjustment_credits.amount_string(),
                f.adjustment_debits.amount_string(),
                f.rewards.amount_string(),
                blank(),
                blank(),
                blank(),
                f.reward_reversals.amount_string(),
                f.gifts.amount_string(),
                f.other_credits.amount_string(),
                f.other_debits.amount_string(),
            ]
        })
        .collect();
    rows.extend(r.liability.iter().map(|l| {
        vec![
            "liability".to_owned(),
            l.total.currency.code().to_owned(),
            blank(),
            blank(),
            blank(),
            blank(),
            blank(),
            blank(),
            l.total.amount_string(),
            l.wallets.to_string(),
            l.receivable.map(|r| r.amount_string()).unwrap_or_default(),
            blank(),
            blank(),
            blank(),
            blank(),
        ]
    }));
    Ok(kit_http::csv::table(
        "wallet-report",
        // New columns go to the end: a script may read the file by position.
        "row,currency,topups,spends,refunds,adjustment_credits,adjustment_debits,rewards,liability,wallets,receivable,\
         reward_reversals,gifts,other_credits,other_debits",
        &file_day(Utc::now()),
        rows,
    ))
}

async fn report(w: &State_, q: WalletReportQuery) -> Result<WalletReport, ApiError> {
    let mut conn = w.db().pool().acquire().await.map_err(db_err)?;
    let range = report_range::resolve(&mut conn, q.from.as_deref(), q.to.as_deref())
        .await
        .map_err(|e| match e {
            ResolveError::Range(r) => ApiError::validation().field(r.field, r.code),
            ResolveError::Db(e) => db_err(e),
        })?;
    // (currency, kind, money in, money out) over customer accounts.
    let rows: Vec<(String, String, i64, i64)> = kit_db::sqlx::query_as(
        "SELECT e.currency, t.kind,
                coalesce(sum(e.amount) FILTER (WHERE e.amount > 0), 0)::bigint,
                coalesce(sum(-e.amount) FILTER (WHERE e.amount < 0), 0)::bigint
           FROM wallet.transactions t
           JOIN wallet.entries e ON e.transaction_id = t.id
           JOIN wallet.accounts a ON a.id = e.account_id AND a.kind = 'user'
          WHERE t.created_at >= $1 AND t.created_at < $2
          GROUP BY e.currency, t.kind ORDER BY e.currency, t.kind",
    )
    .bind(range.from)
    .bind(range.to)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let mut flows: Vec<WalletFlows> = Vec::new();
    for (cur, kind, credit, debit) in rows {
        let Some(c) = known(&cur) else {
            continue;
        };
        if flows.last().is_none_or(|f| f.currency != c) {
            flows.push(WalletFlows::none(c));
        }
        let Some(f) = flows.last_mut() else { continue };
        f.add(&kind, credit, debit).ok_or_else(|| {
            tracing::error!(currency = c.code(), "wallet report total out of range");
            ApiError::internal()
        })?;
    }
    drop(conn);
    let liability = liability_rows(w).await?;
    Ok(WalletReport {
        from: range.from,
        to: range.to,
        flows,
        liability,
    })
}

pub(crate) fn csv_example() -> Value {
    json!(
        "row,currency,topups,spends,refunds,adjustment_credits,adjustment_debits,rewards,liability,wallets,receivable,\
         reward_reversals,gifts,other_credits,other_debits\n\
         flows,IRR,120000000,98000000,3500000,500000,0,1200000,,,,0,0,0,0\n\
         liability,IRR,,,,,,,985000000,412,,,,,\n"
    )
}

pub(crate) fn report_example() -> Value {
    json!({
        "from": "2026-11-14T20:30:00Z",
        "to": "2026-12-13T20:30:00Z",
        "flows": [{
            "currency": "IRR",
            "topups": {"amount": "120000000", "currency": "IRR"},
            "spends": {"amount": "98000000", "currency": "IRR"},
            "refunds": {"amount": "3500000", "currency": "IRR"},
            "adjustment_credits": {"amount": "500000", "currency": "IRR"},
            "adjustment_debits": {"amount": "0", "currency": "IRR"},
            "rewards": {"amount": "1200000", "currency": "IRR"},
            "reward_reversals": {"amount": "0", "currency": "IRR"},
            "gifts": {"amount": "0", "currency": "IRR"},
            "other_credits": {"amount": "0", "currency": "IRR"},
            "other_debits": {"amount": "0", "currency": "IRR"}
        }],
        "liability": [{"total": {"amount": "985000000", "currency": "IRR"}, "wallets": 412}]
    })
}
