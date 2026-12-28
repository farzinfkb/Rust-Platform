//! Account deletion and data export. Implemented by every module that holds a
//! customer's data; `mod-auth` drives them from one transaction.
//!
//! A module only ever touches its own schema: it answers what stops a deletion, erases or replaces
//! the personal fields of its own rows, and hands over the customer's own rows for the export.
//! Financial history (orders, invoices, ledger rows) is never removed: those rows
//! keep pointing at the same user id, which after the deletion is a tombstone.

use async_trait::async_trait;

use crate::{PgConnection, PortError, Uuid};

/// Why an account cannot be deleted right now. Each reason has its own error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionBlocker {
    /// An order is paid for and not finished (awaiting review, in progress, awaiting the customer).
    OpenOrders,
    /// An invoice is waiting for payment and has not expired.
    UnpaidInvoices,
    /// The wallet holds money (a positive balance in any currency).
    WalletBalance,
    /// The wallet is below zero: a reseller owes the shop credit.
    ResellerDebt,
    /// The user owns a workspace, which would be left without an owner.
    OwnsWorkspace,
}

impl DeletionBlocker {
    /// The API error code (HTTP 409).
    pub fn code(self) -> &'static str {
        match self {
            DeletionBlocker::OpenOrders => "deletion_open_orders",
            DeletionBlocker::UnpaidInvoices => "deletion_unpaid_invoices",
            DeletionBlocker::WalletBalance => "deletion_wallet_balance",
            DeletionBlocker::ResellerDebt => "deletion_reseller_debt",
            DeletionBlocker::OwnsWorkspace => "deletion_owns_workspace",
        }
    }
}

/// One named part of the export. The key becomes a top-level key of the JSON document.
#[derive(Clone, PartialEq)]
pub struct ExportSection {
    /// Top-level key in the export document. Must be unique across modules and must not be
    /// `profile`; a collision fails the export.
    pub key: &'static str,
    /// The section's JSON, usually the shape built by [`rows_section`].
    pub data: serde_json::Value,
}

/// The key only: the rest is a customer's data.
impl std::fmt::Debug for ExportSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportSection")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// Rows one export section carries at most; a section that hit the cap says `"truncated": true`.
pub const EXPORT_MAX_ROWS: i64 = 10_000;

/// A module's part in account deletion and data export. Every method has a default for a module
/// with nothing to contribute.
#[async_trait]
pub trait AccountDataPort: Send + Sync {
    /// The first reason this module has against deleting `user`, or `None`. Called inside the
    /// transaction that records or approves the request; implementations lock what they read
    /// when a concurrent change could slip past the check (the wallet balance). Default: none.
    async fn deletion_blocker(
        &self,
        _conn: &mut PgConnection,
        _user: Uuid,
    ) -> Result<Option<DeletionBlocker>, PortError> {
        Ok(None)
    }

    /// Erases or replaces the personal data of `user` in this module's own schema, on the
    /// caller's connection (one transaction with every other module). Idempotent. Rows that keep
    /// financial history stay and keep the user id. Default: nothing to erase.
    async fn anonymise(&self, _conn: &mut PgConnection, _user: Uuid) -> Result<(), PortError> {
        Ok(())
    }

    /// The customer's own rows for the data export. Never other users' data, never secrets
    /// (credentials, sealed inputs), never identity documents. Default: nothing.
    async fn export(
        &self,
        _conn: &mut PgConnection,
        _user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        Ok(Vec::new())
    }
}

/// The usual shape of a list section: `{"rows": [...], "truncated": bool}`. `total` is the
/// number of rows the customer has; `rows` holds at most [`EXPORT_MAX_ROWS`] of them.
pub fn rows_section(rows: serde_json::Value, total: i64) -> serde_json::Value {
    serde_json::json!({"rows": rows, "truncated": total > EXPORT_MAX_ROWS})
}
