//! Inventory stock as checkout, expiry and the storefront see it.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::time::Duration;

use async_trait::async_trait;

use crate::{PgConnection, PortError, Uuid};

/// Not enough unreserved items to reserve one more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfStock;

/// [`StockPort::reserve_many`] stopped at this item: no unreserved one is left. `index` points
/// into the input slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfStockAt {
    /// Index of the first pair that could not be reserved.
    pub index: usize,
}

/// The result of a warranty replacement: the new delivered value (a secret: seal it at once, never
/// log it) and the ids of the items involved.
pub struct Replacement {
    /// The order's new delivery fields (credentials keep their field names, a single value is
    /// keyed by its kind).
    pub fields: BTreeMap<String, String>,
    /// Items voided by the replacement.
    pub old_items: Vec<Uuid>,
    /// Items delivered in their place, in the same order.
    pub new_items: Vec<Uuid>,
    /// The earliest expiry among the new items, if any has one.
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl fmt::Debug for Replacement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Replacement")
            .field("fields", &format_args!("<{} sealed>", self.fields.len()))
            .field("old_items", &self.old_items)
            .field("new_items", &self.new_items)
            .finish()
    }
}

/// Result of [`StockPort::replace_delivered`].
#[derive(Debug)]
pub enum ReplaceOutcome {
    /// New items were delivered in place of the old ones.
    Replaced(Replacement),
    /// No item of the variant is left; nothing was changed.
    OutOfStock,
    /// The order holds no delivered stock item (a manual or service delivery).
    NothingToReplace,
}

/// Reservation, availability and replacement of inventory items.
#[async_trait]
pub trait StockPort: Send + Sync {
    /// Reserves one item of `variant` for `order`, until `ttl` from now, inside the caller's
    /// transaction. Idempotent per order and variant. Out of stock writes nothing; the caller
    /// must roll its transaction back (the failed pick may hold row locks until then).
    async fn reserve(
        &self,
        conn: &mut PgConnection,
        variant: Uuid,
        order: Uuid,
        ttl: Duration,
    ) -> Result<Result<(), OutOfStock>, PortError>;

    /// Reserves one item for each `(variant, order)` pair, in order, until `ttl` from now, inside
    /// the caller's transaction (what [`StockPort::reserve`] does per pair). Stops at the first
    /// pair that is out of stock; the caller must then roll its transaction back, as for
    /// `reserve`. Default: `reserve` per pair; implementations may do it in fewer statements.
    async fn reserve_many(
        &self,
        conn: &mut PgConnection,
        items: &[(Uuid, Uuid)],
        ttl: Duration,
    ) -> Result<Result<(), OutOfStockAt>, PortError> {
        for (index, &(variant, order)) in items.iter().enumerate() {
            if self.reserve(conn, variant, order, ttl).await?.is_err() {
                return Ok(Err(OutOfStockAt { index }));
            }
        }
        Ok(Ok(()))
    }

    /// Gives the orders' still-reserved items back to the shelf (the invoice expired).
    /// Idempotent; delivered items stay delivered.
    async fn release(&self, conn: &mut PgConnection, orders: &[Uuid]) -> Result<(), PortError>;

    /// Items that could be reserved right now, per variant, in one query. Variants with no
    /// items are absent from the map (count 0).
    async fn available(
        &self,
        conn: &mut PgConnection,
        variants: &[Uuid],
    ) -> Result<HashMap<Uuid, i64>, PortError>;

    /// Warranty replacement of the order's delivered stock items (INV-13): each is voided with
    /// `reason` and another item of the same variant is delivered in its place, inside the
    /// caller's transaction. `actor` is the staff member (written to the inventory change log).
    /// Default: unsupported, so existing implementations and test fakes keep working.
    async fn replace_delivered(
        &self,
        _conn: &mut PgConnection,
        _order: Uuid,
        _actor: Uuid,
        _reason: &str,
    ) -> Result<ReplaceOutcome, PortError> {
        Err(PortError("warranty replacement is not supported".into()))
    }

    /// Orders that were delivered an item whose family name, room name or note contains `text`
    /// (case-insensitive), at most `limit` of them (INV-15). Ids only. Default: unsupported.
    async fn orders_by_family_text(
        &self,
        _conn: &mut PgConnection,
        _text: &str,
        _limit: i64,
    ) -> Result<Vec<Uuid>, PortError> {
        Err(PortError("family search is not supported".into()))
    }
}
