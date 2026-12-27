//! Large wallet movements: single ledger entries on user accounts at or above a
//! threshold. Read-only; the alert itself is sent by the host.

use chrono::{DateTime, Utc};
use kit_db::{
    Uuid,
    sqlx::{self, PgConnection},
};

/// One large entry: ids, the ledger kind (a fixed vocabulary), currency and signed minor amount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LargeEntry {
    /// The ledger entry.
    pub entry_id: Uuid,
    /// The ledger transaction it belongs to.
    pub transaction_id: Uuid,
    /// Whose wallet moved.
    pub user_id: Uuid,
    /// Kind of the movement, such as `topup`.
    pub kind: String,
    /// Currency code.
    pub currency: String,
    /// Signed, in minor units: positive is money in.
    pub amount: i64,
    /// When it was booked.
    pub created_at: DateTime<Utc>,
}

/// User-account entries created after `since` whose absolute amount reaches the threshold for
/// their currency (`thresholds`: code and minor-unit amount; other currencies are ignored),
/// oldest first, at most `limit`.
///
/// An entry becomes visible when its transaction commits, which is after its `created_at`. To miss none,
/// let `since` overlap the last call by more than the longest transaction and skip the `entry_id`s
/// already seen; when `limit` rows come back, go on from the last one in the same way.
///
/// # Errors
///
/// A database error.
pub async fn large_entries(
    conn: &mut PgConnection,
    since: DateTime<Utc>,
    thresholds: &[(&str, i64)],
    limit: i64,
) -> Result<Vec<LargeEntry>, sqlx::Error> {
    let codes: Vec<String> = thresholds.iter().map(|(c, _)| (*c).to_owned()).collect();
    let mins: Vec<i64> = thresholds.iter().map(|(_, m)| *m).collect();
    type Row = (Uuid, Uuid, Uuid, String, String, i64, DateTime<Utc>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT e.id AS entry_id, e.transaction_id, a.owner_id AS user_id, t.kind,
                e.currency, e.amount, e.created_at
           FROM wallet.entries e
           JOIN wallet.accounts a ON a.id = e.account_id AND a.kind = 'user'
           JOIN wallet.transactions t ON t.id = e.transaction_id
           JOIN unnest($2::text[], $3::bigint[]) AS th(code, min_amount) ON th.code = e.currency
          WHERE e.created_at > $1 AND abs(e.amount) >= th.min_amount
          ORDER BY e.created_at, e.id
          LIMIT $4",
    )
    .bind(since)
    .bind(&codes)
    .bind(&mins)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(entry_id, transaction_id, user_id, kind, currency, amount, created_at)| LargeEntry {
                entry_id,
                transaction_id,
                user_id,
                kind,
                currency,
                amount,
                created_at,
            },
        )
        .collect())
}
