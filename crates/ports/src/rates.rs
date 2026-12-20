//! Exchange rates as other modules need them (implemented in the app by reading the pricing
//! module's active rates). Read-only: nobody sets a rate through this port.

use async_trait::async_trait;
use kit_money::Currency;

use crate::{PgConnection, PortError};

/// The active rate of one currency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateQuote {
    /// Rials for one whole unit of the currency (1 USDT, 1 USD ...).
    pub rials_per_unit: i64,
    /// Where the rate comes from, for the audit trail (e.g. `pricing`).
    pub source: String,
}

#[async_trait]
pub trait RatePort: Send + Sync {
    /// The active rate of `currency` in rials, `None` when no rate is set (the caller must then
    /// refuse; it never guesses a rate).
    async fn rials_per_unit(
        &self,
        conn: &mut PgConnection,
        currency: Currency,
    ) -> Result<Option<RateQuote>, PortError>;
}

/// The active rate of one currency together with the time it was set (decisions §105).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateSnapshot {
    /// Rials for one whole unit of the currency.
    pub rials_per_unit: i64,
    /// Where the rate comes from (`nobitex`, `manual`, ...).
    pub source: String,
    /// When this rate became the active one.
    pub as_of: chrono::DateTime<chrono::Utc>,
}

/// Like [`RatePort`] but also says how fresh the rate is. Used by endpoints that show the rate
/// to a caller (the reseller convert quote); nobody sets a rate through it.
#[async_trait]
pub trait RateSnapshotPort: Send + Sync {
    /// The active rate of `currency`, `None` when none is set (never guess one). `Irr` is the
    /// pivot and has no rate: callers do not ask for it.
    async fn snapshot(
        &self,
        conn: &mut PgConnection,
        currency: Currency,
    ) -> Result<Option<RateSnapshot>, PortError>;
}
