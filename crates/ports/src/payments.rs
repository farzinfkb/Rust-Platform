//! What the payments module settles into once a gateway confirms money has arrived.

use async_trait::async_trait;
use kit_money::Money;

use crate::{PgConnection, PortError, Subject, Uuid};

/// Customer-facing data an invoice needs before a gateway payment starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayableInvoice {
    pub id: Uuid,
    pub user_id: Uuid,
    /// Amount still to pay, in IRR.
    pub amount: Money,
    /// Already paid (or otherwise not payable any more).
    pub settled: bool,
}

#[derive(Debug)]
pub enum SettleError {
    /// The target does not exist or does not belong to the payer.
    NotFound,
    /// The amount confirmed by the gateway does not equal what the target expects.
    AmountMismatch,
    Port(PortError),
}

impl From<PortError> for SettleError {
    fn from(e: PortError) -> Self {
        SettleError::Port(e)
    }
}

impl From<kit_db::sqlx::Error> for SettleError {
    fn from(e: kit_db::sqlx::Error) -> Self {
        SettleError::Port(e.into())
    }
}

/// What a payable id stands for (decisions §60): lets the gateway return page word itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InvoiceKind {
    /// A shop invoice (orders).
    Order,
    /// A foreign-currency payment request (mod-fx).
    FxRequest,
}

/// Implemented by orders (invoices). Wallet top-ups settle through `WalletPort::credit`.
#[async_trait]
pub trait InvoicePort: Send + Sync {
    /// The invoice as seen by `user` (None when missing or someone else's).
    async fn payable(
        &self,
        conn: &mut PgConnection,
        invoice: Uuid,
        user: Uuid,
    ) -> Result<Option<PayableInvoice>, PortError>;

    /// Marks the invoice paid by `payment` inside the caller's transaction. Idempotent:
    /// `Ok(false)` when it was already paid.
    async fn settle(
        &self,
        conn: &mut PgConnection,
        invoice: Uuid,
        payment: Subject,
    ) -> Result<bool, SettleError>;

    /// What each of `ids` is, for the ids this port knows (others are left out). Reads only; no
    /// owner check (the caller already holds the payment rows). Default: knows none, so existing
    /// implementations and test fakes keep working and the kind stays unknown.
    async fn kinds(
        &self,
        _conn: &mut PgConnection,
        _ids: &[Uuid],
    ) -> Result<Vec<(Uuid, InvoiceKind)>, PortError> {
        Ok(Vec::new())
    }

    /// Tells the invoice how much of it a split payment took from the wallet (decisions §60). Called
    /// by payments right after a successful `settle`, in the same savepoint, only when the wallet
    /// part is above 0. Default: ignored.
    async fn record_wallet_part(
        &self,
        _conn: &mut PgConnection,
        _invoice: Uuid,
        _wallet_part: Money,
    ) -> Result<(), PortError> {
        Ok(())
    }
}

/// One gateway payment attempt for an invoice, as the staff invoice screen shows it (decisions
/// §78). No gateway token, redirect URL, card number or raw provider answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoicePaymentRow {
    pub id: Uuid,
    pub gateway: String,
    /// What the gateway collects (the gateway part of a split payment).
    pub amount: Money,
    /// The wallet part of a split payment (zero otherwise).
    pub wallet_amount: Money,
    /// `created`, `redirected`, `verifying`, `succeeded`, `failed`, `cancelled` or `expired`.
    pub status: String,
    /// `invoice`, `wallet_fallback` once succeeded.
    pub settlement: Option<String>,
    /// The bank tracking number.
    pub ref_id: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub succeeded_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Implemented by payments: the payment attempts made for an invoice, for the staff invoice
/// screen. Reads only.
#[async_trait]
pub trait InvoicePaymentsPort: Send + Sync {
    /// Every payment for `invoice`, oldest first (at most 100).
    async fn for_invoice(
        &self,
        conn: &mut PgConnection,
        invoice: Uuid,
    ) -> Result<Vec<InvoicePaymentRow>, PortError>;
}
