//! The ledger core. Every function runs inside the caller's connection/transaction; callers
//! that are not already in a transaction open one (see [`crate::WalletService`] users).

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_db::sqlx::{self, PgConnection};
use kit_money::{Currency, Money};
use ports::wallet::{Movement, WalletError};

/// Where a kind nobody listed is booked, too.
const ADJUSTMENTS: &str = "system:adjustments";

/// Counter-account for each movement kind (the other side of the double entry); `None` for a kind
/// that is not listed here.
fn known_system_account(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "invoice_payment" => "system:sales",
        "refund" => "system:refunds",
        "topup" => "system:gateway_clearing",
        // A reward taken back after a refund is booked on the account the reward came from, so that
        // the two cancel out.
        "referral_reward" | "referral_reversal" => "system:rewards",
        // A customer redeemed a gift code.
        "gift" => "system:gifts",
        // `opening_balance`: what a host carried over from the system it replaced.
        "adjustment" | "opening_balance" => ADJUSTMENTS,
        _ => return None,
    })
}

/// The kinds come from callers of `WalletPort` as plain strings, so a new one cannot be a compile
/// error. It must not fail a money movement either: it is booked to the adjustments account and
/// logged, and debug builds (every test run) stop on it.
fn system_account_for(kind: &str) -> &'static str {
    known_system_account(kind).unwrap_or_else(|| {
        tracing::error!(
            kind,
            "unknown wallet movement kind booked to system:adjustments"
        );
        debug_assert!(false, "unknown wallet movement kind: {kind}");
        ADJUSTMENTS
    })
}

/// Currencies a customer wallet can hold.
pub(crate) const CURRENCIES: [Currency; 2] = [Currency::Irr, Currency::Usd];

/// Whether a customer wallet can hold `currency`.
pub fn supported(currency: Currency) -> bool {
    CURRENCIES.contains(&currency)
}

async fn system_account(
    conn: &mut PgConnection,
    kind: &str,
    currency: Currency,
) -> Result<Uuid, sqlx::Error> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO wallet.accounts (id, owner_id, kind, currency) VALUES ($1, NULL, $2, $3)
         ON CONFLICT (kind, currency) WHERE kind <> 'user' DO NOTHING RETURNING id",
    )
    .bind(kit_db::new_id())
    .bind(kind)
    .bind(currency.code())
    .fetch_optional(&mut *conn)
    .await?;
    match id {
        Some(id) => Ok(id),
        None => {
            sqlx::query_scalar("SELECT id FROM wallet.accounts WHERE kind = $1 AND currency = $2")
                .bind(kind)
                .bind(currency.code())
                .fetch_one(&mut *conn)
                .await
        }
    }
}

/// A user account row as locked: id, balance, credit limit and whether the limit is frozen.
pub(crate) struct Locked {
    pub id: Uuid,
    pub balance: i64,
    pub credit_limit: i64,
    pub credit_frozen: bool,
}

/// Locks (creating if needed) the user's account.
pub(crate) async fn lock_user_account(
    conn: &mut PgConnection,
    user: Uuid,
    currency: Currency,
) -> Result<Locked, sqlx::Error> {
    sqlx::query(
        "INSERT INTO wallet.accounts (id, owner_id, kind, currency) VALUES ($1, $2, 'user', $3)
         ON CONFLICT (owner_id, currency) WHERE kind = 'user' DO NOTHING",
    )
    .bind(kit_db::new_id())
    .bind(user)
    .bind(currency.code())
    .execute(&mut *conn)
    .await?;
    let (id, balance, credit_limit, credit_frozen): (Uuid, i64, i64, bool) = sqlx::query_as(
        "SELECT id, balance, credit_limit, credit_frozen FROM wallet.accounts
          WHERE owner_id = $1 AND currency = $2 AND kind = 'user' FOR UPDATE",
    )
    .bind(user)
    .bind(currency.code())
    .fetch_one(&mut *conn)
    .await?;
    Ok(Locked {
        id,
        balance,
        credit_limit,
        credit_frozen,
    })
}

/// The user's balance; zero for a wallet that was never used.
///
/// # Errors
///
/// A database error.
pub async fn balance(
    conn: &mut PgConnection,
    user: Uuid,
    currency: Currency,
) -> Result<Money, sqlx::Error> {
    let b: Option<i64> =
        sqlx::query_scalar("SELECT balance FROM wallet.accounts WHERE owner_id = $1 AND currency = $2 AND kind = 'user'")
            .bind(user)
            .bind(currency.code())
            .fetch_optional(&mut *conn)
            .await?;
    Ok(Money::new(b.unwrap_or(0), currency))
}

/// Applies a signed change (`delta` > 0 credit, < 0 debit) to a user's wallet as one balanced
/// ledger transaction. Idempotent on `m.idempotency_key`: a repeated key returns the first
/// transaction id without moving money again (and refuses a key reused for a different movement).
///
/// `conn` must be inside a transaction: the row lock and the all-or-nothing of the statements hold only
/// there.
///
/// # Errors
///
/// [`WalletError::Insufficient`] when the balance does not cover a debit, [`WalletError::Invalid`] for
/// a movement that can never be booked or a key reused for another one, [`WalletError::Port`] for a
/// database error.
pub async fn post(
    conn: &mut PgConnection,
    user: Uuid,
    delta: Money,
    m: &Movement,
) -> Result<Uuid, WalletError> {
    post_with(conn, user, delta, m, false).await
}

/// [`post`] for an order payment: a wallet with a credit line (not frozen) may go down to minus
/// its limit. Everything else is identical, including the row lock and the idempotency check.
///
/// # Errors
///
/// Those of [`post`]; the credit counts as cover.
pub async fn post_on_credit(
    conn: &mut PgConnection,
    user: Uuid,
    delta: Money,
    m: &Movement,
) -> Result<Uuid, WalletError> {
    post_with(conn, user, delta, m, true).await
}

async fn post_with(
    conn: &mut PgConnection,
    user: Uuid,
    delta: Money,
    m: &Movement,
    on_credit: bool,
) -> Result<Uuid, WalletError> {
    if delta.minor == 0 {
        return Err(WalletError::Invalid("amount_zero"));
    }
    if !supported(delta.currency) {
        return Err(WalletError::Invalid("currency_unsupported"));
    }
    // The counter entry is the negation; `i64::MIN` has none.
    let counter_amount = delta
        .minor
        .checked_neg()
        .ok_or(WalletError::Invalid("overflow"))?;
    if m.idempotency_key.trim().is_empty() || m.idempotency_key.len() > 200 {
        return Err(WalletError::Invalid("idempotency_key"));
    }
    // Lock the user's account first: concurrent movements of one user serialize here, which also
    // makes the idempotency check below race-free per user.
    let locked = lock_user_account(conn, user, delta.currency).await?;
    let (account, bal) = (locked.id, locked.balance);

    if let Some(existing) = replay(conn, account, delta, m).await? {
        return Ok(existing);
    }
    let new_balance = bal
        .checked_add(delta.minor)
        .ok_or(WalletError::Invalid("overflow"))?;
    // The floor is zero, or minus the credit limit for an order payment on an unfrozen line.
    let floor = if on_credit && !locked.credit_frozen {
        -locked.credit_limit
    } else {
        0
    };
    // Only a debit is held to the floor: a credit always raises the balance, so a partial
    // repayment that leaves the account still below zero must go through.
    if delta.minor < 0 && new_balance < floor {
        return Err(WalletError::Insufficient {
            balance: Money::new(bal, delta.currency),
        });
    }
    let counter = system_account(conn, system_account_for(m.kind), delta.currency).await?;
    let tx_id = kit_db::new_id();
    // The per-account lock above only serializes one user's movements: another user's movement
    // with the same key can race this insert. `ON CONFLICT DO NOTHING` waits for that
    // transaction's outcome and then reports no row (instead of a unique violation that would
    // surface as a 500 and poison the caller's transaction).
    // Booked at the time under the lock, not at the start of the caller's transaction, so that the times
    // of one wallet follow the order of its movements.
    let booked: Option<DateTime<Utc>> = sqlx::query_scalar(
        "INSERT INTO wallet.transactions (id, kind, subject_kind, subject_id, actor, reason, idempotency_key, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp())
         ON CONFLICT (idempotency_key) DO NOTHING RETURNING created_at",
    )
    .bind(tx_id)
    .bind(m.kind)
    .bind(&m.subject.kind)
    .bind(m.subject.id)
    .bind(m.actor)
    .bind(&m.reason)
    .bind(&m.idempotency_key)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(booked) = booked else {
        // The key belongs to a movement of another wallet (this wallet's own was found by
        // `replay` under the lock): a key reused for a different movement.
        return Err(WalletError::Invalid("idempotency_mismatch"));
    };
    sqlx::query(
        "INSERT INTO wallet.entries (id, transaction_id, account_id, amount, currency, balance_after, created_at) VALUES
         ($1, $3, $4, $5, $7, $6, $10), ($2, $3, $8, $9, $7, NULL, $10)",
    )
    .bind(kit_db::new_id())
    .bind(kit_db::new_id())
    .bind(tx_id)
    .bind(account)
    .bind(delta.minor)
    .bind(new_balance)
    .bind(delta.currency.code())
    .bind(counter)
    .bind(counter_amount)
    .bind(booked)
    .execute(&mut *conn)
    .await?;
    let updated =
        sqlx::query("UPDATE wallet.accounts SET balance = $2 WHERE id = $1 AND balance = $3")
            .bind(account)
            .bind(new_balance)
            .bind(bal)
            .execute(&mut *conn)
            .await?;
    if updated.rows_affected() != 1 {
        // Only without a transaction: the lock was gone after its own statement.
        tracing::error!(transaction = %tx_id, "wallet movement outside a transaction lost its lock");
        return Err(sqlx::Error::RowNotFound.into());
    }
    tracing::info!(transaction = %tx_id, kind = m.kind, "wallet movement");
    Ok(tx_id)
}

/// An earlier transaction with the same key: Some(id) when it is the same movement.
async fn replay(
    conn: &mut PgConnection,
    account: Uuid,
    delta: Money,
    m: &Movement,
) -> Result<Option<Uuid>, WalletError> {
    let row: Option<(Uuid, String, String, Uuid, Option<i64>)> = sqlx::query_as(
        "SELECT t.id, t.kind, t.subject_kind, t.subject_id,
                (SELECT e.amount FROM wallet.entries e WHERE e.transaction_id = t.id AND e.account_id = $2)
         FROM wallet.transactions t WHERE t.idempotency_key = $1",
    )
    .bind(&m.idempotency_key)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        None => Ok(None),
        Some((id, kind, sk, sid, amount))
            if kind == m.kind
                && sk == m.subject.kind
                && sid == m.subject.id
                && amount == Some(delta.minor) =>
        {
            Ok(Some(id))
        }
        Some(_) => Err(WalletError::Invalid("idempotency_mismatch")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_kind_has_its_counter_account() {
        for (kind, account) in [
            ("invoice_payment", "system:sales"),
            ("refund", "system:refunds"),
            ("topup", "system:gateway_clearing"),
            ("referral_reward", "system:rewards"),
            ("referral_reversal", "system:rewards"),
            ("gift", "system:gifts"),
            ("adjustment", ADJUSTMENTS),
            ("opening_balance", ADJUSTMENTS),
        ] {
            assert_eq!(system_account_for(kind), account, "{kind}");
        }
    }

    #[test]
    #[should_panic(expected = "unknown wallet movement kind: cashback")]
    fn an_unlisted_kind_stops_a_debug_build() {
        system_account_for("cashback");
    }
}
