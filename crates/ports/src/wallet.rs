//! Wallet ledger port (security-critical; implemented by mod-wallet only).

use async_trait::async_trait;
use kit_money::{Currency, Money};

use crate::{PgConnection, PortError, Subject, Uuid};

/// Why money did not move.
#[derive(Debug)]
pub enum WalletError {
    /// The balance does not cover the debit.
    Insufficient {
        /// The balance at the time of the refusal.
        balance: Money,
    },
    /// Amount not positive, currency not supported, or an idempotency key that is malformed
    /// (`idempotency_key`) or was used for another movement (`idempotency_mismatch`).
    Invalid(&'static str),
    /// Infrastructure failure.
    Port(PortError),
}

impl From<PortError> for WalletError {
    fn from(e: PortError) -> Self {
        WalletError::Port(e)
    }
}

impl From<kit_db::sqlx::Error> for WalletError {
    fn from(e: kit_db::sqlx::Error) -> Self {
        WalletError::Port(e.into())
    }
}

/// Why money moves; stored on the ledger transaction.
#[derive(Clone)]
pub struct Movement {
    /// e.g. `invoice_payment`, `refund`, `topup`, `adjustment`, `referral_reward`.
    pub kind: &'static str,
    /// What the movement is about.
    pub subject: Subject,
    /// Staff user for manual movements.
    pub actor: Option<Uuid>,
    /// Required for manual adjustments. Shown to operators and to the customer, and never erased: no
    /// internal notes and no personal data.
    pub reason: Option<String>,
    /// The same key moves money once; a repeated call returns the id of the first transaction. The keys
    /// of all callers and users share one space: start it with its source (`payment:<id>:wallet`). A key
    /// that comes back with another wallet, amount, kind or subject is refused.
    pub idempotency_key: String,
}

/// Without the reason, which staff typed about a customer.
impl std::fmt::Debug for Movement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Movement")
            .field("kind", &self.kind)
            .field("subject", &self.subject)
            .field("actor", &self.actor)
            .field("has_reason", &self.reason.is_some())
            .field("idempotency_key", &self.idempotency_key)
            .finish()
    }
}

/// Balances and movements of user wallets, one balance per currency.
#[async_trait]
pub trait WalletPort: Send + Sync {
    /// The current balance of `user` in `currency`; negative when a credit line has been used.
    async fn balance(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        currency: Currency,
    ) -> Result<Money, PortError>;

    /// Takes `amount` (> 0) from the user's wallet inside the caller's transaction; returns the
    /// ledger transaction id.
    async fn debit(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        amount: Money,
        m: Movement,
    ) -> Result<Uuid, WalletError>;

    /// Like [`WalletPort::debit`] for paying an order: a reseller with a credit line (and not
    /// suspended) may go down to minus the limit. Without a line it is exactly `debit`. The
    /// default is `debit`, so a port without credit support never lends.
    async fn debit_on_credit(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        amount: Money,
        m: Movement,
    ) -> Result<Uuid, WalletError> {
        self.debit(conn, user, amount, m).await
    }

    /// Adds `amount` (> 0) to the user's wallet inside the caller's transaction.
    async fn credit(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        amount: Money,
        m: Movement,
    ) -> Result<Uuid, WalletError>;
}

/// A reseller's credit line as the wallet holds it (IRR, minor units = rials).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditLine {
    /// How far below zero the wallet may go when paying an order. 0 = no credit.
    pub limit: i64,
    /// True while the owner is suspended: the limit is kept but cannot be used.
    pub frozen: bool,
    /// Current wallet balance (negative = money owed to the shop).
    pub balance: i64,
}

impl CreditLine {
    /// Money owed to the shop (0 when the balance is not negative).
    pub fn used(&self) -> i64 {
        (-self.balance).max(0)
    }

    /// The most an order payment may take now: the balance and the limit together, or only the balance
    /// when frozen. Never below 0.
    pub fn available(&self) -> i64 {
        if self.frozen {
            self.balance.max(0)
        } else {
            self.balance.saturating_add(self.limit).max(0)
        }
    }
}

/// The result of setting a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditChange {
    /// The limit before the call, in rials.
    pub before: i64,
    /// The limit after the call, in rials.
    pub after: i64,
    /// False when the limit already had this value (nothing was written).
    pub changed: bool,
}

/// Why a credit limit was not set.
#[derive(Debug)]
pub enum CreditError {
    /// The new limit is below what the wallet already owes.
    BelowDebt {
        /// What the wallet owes now, in rials.
        debt: i64,
    },
    /// Negative, too large or not IRR.
    Invalid(&'static str),
    /// Infrastructure failure.
    Port(PortError),
}

impl From<PortError> for CreditError {
    fn from(e: PortError) -> Self {
        CreditError::Port(e)
    }
}

impl From<kit_db::sqlx::Error> for CreditError {
    fn from(e: kit_db::sqlx::Error) -> Self {
        CreditError::Port(e.into())
    }
}

/// Largest credit limit, in rials (10^13 = one billion toman).
pub const MAX_CREDIT_LIMIT: i64 = 10_000_000_000_000;

/// The credit line of a wallet (security-critical; implemented by mod-wallet only). Only the
/// reseller module sets limits, so a customer wallet never has one.
#[async_trait]
pub trait CreditLinePort: Send + Sync {
    /// The credit line of `user`, with the current balance.
    async fn get(&self, conn: &mut PgConnection, user: Uuid) -> Result<CreditLine, PortError>;

    /// Sets the limit (rials, 0..=[`MAX_CREDIT_LIMIT`]) inside the caller's transaction, under
    /// the wallet's row lock, and records who and why. Refuses a limit below the current debt.
    async fn set_limit(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        limit: Money,
        actor: Uuid,
        reason: &str,
    ) -> Result<CreditChange, CreditError>;

    /// Freezes or unfreezes the limit (suspended resellers cannot spend credit). Idempotent.
    /// Freezing also holds for a wallet that has no account yet: a limit set later stays frozen.
    async fn set_frozen(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        frozen: bool,
    ) -> Result<(), PortError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_credit_line_still_allows() {
        for (balance, frozen, used, available) in [
            (100, false, 0, 150),
            (100, true, 0, 100),
            (-20, false, 20, 30),
            (-20, true, 20, 0),
            (-80, false, 80, 0),
        ] {
            let line = CreditLine {
                limit: 50,
                frozen,
                balance,
            };
            assert_eq!(
                (line.used(), line.available()),
                (used, available),
                "{line:?}"
            );
        }
    }

    #[test]
    fn debug_hides_the_reason_of_a_movement() {
        let m = Movement {
            kind: "adjustment",
            subject: Subject::new("user", Uuid::nil()),
            actor: None,
            reason: Some("Sara lost her card".into()),
            idempotency_key: "adjust:1".into(),
        };
        let shown = format!("{m:?}");
        assert!(
            shown.contains("adjust:1") && !shown.contains("Sara"),
            "{shown}"
        );
    }
}
