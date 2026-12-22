//! What the payments module settles into once a gateway confirms money has arrived.

use async_trait::async_trait;
use kit_money::Money;

use crate::{PgConnection, PortError, Subject, Uuid};

/// Customer-facing data an invoice needs before a gateway payment starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayableInvoice {
    /// Id of the invoice.
    pub id: Uuid,
    /// The customer who has to pay it.
    pub user_id: Uuid,
    /// Amount still to pay, in IRR.
    pub amount: Money,
    /// Already paid (or otherwise not payable any more).
    pub settled: bool,
}

/// Why [`InvoicePort::settle`] did not settle.
#[derive(Debug)]
pub enum SettleError {
    /// The target does not exist or, in [`InvoicePort::settle_exact`], belongs to someone else.
    NotFound,
    /// What was paid does not equal what the target expects ([`InvoicePort::settle_exact`]).
    AmountMismatch,
    /// Infrastructure failure.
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

/// What a payable id stands for: lets the gateway return page word itself.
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
    ///
    /// It is told neither the payer nor the amount, and [`InvoicePort::payable`] holds no lock: an
    /// invoice whose amount changes between the two calls is settled for the old amount. New callers
    /// use [`InvoicePort::settle_exact`].
    async fn settle(
        &self,
        conn: &mut PgConnection,
        invoice: Uuid,
        payment: Subject,
    ) -> Result<bool, SettleError>;

    /// [`InvoicePort::settle`] for exactly `total`, all that `payer` paid (the gateway part plus the
    /// wallet part). The implementation locks the invoice first, then checks in this order: `NotFound`
    /// when it is not `payer`'s; `Ok(false)` when it is already paid, as after a repeated callback;
    /// `AmountMismatch` when the amount to pay is not `total`. Nothing is changed in these cases. Default: an error, so an implementation that cannot check never passes for one
    /// that did.
    async fn settle_exact(
        &self,
        _conn: &mut PgConnection,
        _invoice: Uuid,
        _payer: Uuid,
        _total: Money,
        _payment: Subject,
    ) -> Result<bool, SettleError> {
        Err(SettleError::Port(PortError(
            "this invoice port does not check the amount when it settles".into(),
        )))
    }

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

    /// Tells the invoice how much of it a split payment took from the wallet. Called
    /// by payments right after a successful `settle`, in the same savepoint, only when the wallet
    /// part is above 0. Default: an error, so the settlement rolls back instead of losing the
    /// amount; every invoice port that takes split payments implements it.
    async fn record_wallet_part(
        &self,
        _conn: &mut PgConnection,
        _invoice: Uuid,
        _wallet_part: Money,
    ) -> Result<(), PortError> {
        Err(PortError(
            "this invoice port does not record a wallet part".into(),
        ))
    }
}

/// One gateway payment attempt for an invoice, as the staff invoice screen shows it.
/// No gateway token, redirect URL, card number or raw provider answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoicePaymentRow {
    /// Id of the payment.
    pub id: Uuid,
    /// Name of the gateway used.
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
    /// When the attempt was created.
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// When the payment succeeded; `None` if it has not.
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
