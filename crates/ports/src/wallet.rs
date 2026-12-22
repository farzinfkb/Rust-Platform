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
    /// Amount not positive or currency not supported.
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
#[derive(Debug, Clone)]
pub struct Movement {
    /// e.g. `invoice_payment`, `refund`, `topup`, `adjustment`, `referral_reward`.
    pub kind: &'static str,
    /// What the movement is about.
    pub subject: Subject,
    /// Staff user for manual movements.
    pub actor: Option<Uuid>,
    /// Required for manual adjustments; shown to operators.
    pub reason: Option<String>,
    /// Same key → the same movement is applied once (returns the first transaction id).
    pub idempotency_key: String,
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

    /// What an order payment may still take beyond the balance, 0 when frozen.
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

    /// Freezes or unfreezes the limit (suspended resellers cannot spend credit). Idempotent;
    /// a wallet without an account has nothing to freeze.
    async fn set_frozen(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        frozen: bool,
    ) -> Result<(), PortError>;
}
