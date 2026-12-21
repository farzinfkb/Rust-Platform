//! Discount vouchers as checkout sees them.

use async_trait::async_trait;

use crate::{PgConnection, PortError, Uuid};

/// One cart line offered to a voucher: its total in rials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoucherLine {
    pub product_id: Uuid,
    pub category_id: Option<Uuid>,
    pub amount: i64,
}

/// An accepted voucher, reserved for the invoice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoucherDiscount {
    /// Normalized code.
    pub code: String,
    /// Total discount in rials, never above the eligible subtotal.
    pub total: i64,
    /// Discount per input line, same order; sums exactly to `total`.
    pub per_line: Vec<i64>,
}

/// Why the voucher was refused: an error code of the vouchers module (translated there), and
/// for `voucher_min_subtotal` the minimum in rials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoucherRefusal {
    pub code: &'static str,
    pub min_subtotal: Option<i64>,
}

#[async_trait]
pub trait VoucherPort: Send + Sync {
    /// Validates `code` for `user` on these lines and reserves it for `invoice` inside the
    /// caller's transaction. Idempotent per invoice. A refusal writes nothing.
    async fn reserve(
        &self,
        conn: &mut PgConnection,
        code: &str,
        user: Uuid,
        invoice: Uuid,
        lines: &[VoucherLine],
        has_paid_orders: bool,
    ) -> Result<Result<VoucherDiscount, VoucherRefusal>, PortError>;

    /// The answer [`VoucherPort::reserve`] would give for these lines, without reserving: for a
    /// checkout quote, which must not hold a reservation. Writes nothing.
    ///
    /// Default: `reserve` for a throwaway invoice inside a savepoint that is rolled back. Nothing
    /// stays written, but row locks taken by `reserve` last until the caller's transaction ends;
    /// implementations should override it with a read-only check.
    async fn preview(
        &self,
        conn: &mut PgConnection,
        code: &str,
        user: Uuid,
        lines: &[VoucherLine],
        has_paid_orders: bool,
    ) -> Result<Result<VoucherDiscount, VoucherRefusal>, PortError> {
        use kit_db::sqlx::Connection;
        let mut savepoint = conn.begin().await?;
        let answer = self
            .reserve(
                &mut savepoint,
                code,
                user,
                kit_db::new_id(),
                lines,
                has_paid_orders,
            )
            .await;
        savepoint.rollback().await?;
        answer
    }

    /// Turns the invoice's reservation into a redemption (the invoice was paid). Idempotent,
    /// and redeems even a lapsed reservation: the customer paid the discounted price.
    async fn redeem(&self, conn: &mut PgConnection, invoice: Uuid) -> Result<(), PortError>;

    /// Frees the invoice's reservation (the invoice expired). Idempotent; a redeemed voucher
    /// stays redeemed.
    async fn release(&self, conn: &mut PgConnection, invoice: Uuid) -> Result<(), PortError>;
}

/// Who the buyer is, for vouchers restricted to an audience. Implemented by the reseller module.
#[async_trait]
pub trait AudiencePort: Send + Sync {
    /// Whether `user` is an active reseller right now (suspended resellers are not).
    async fn is_active_reseller(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<bool, PortError>;
}
