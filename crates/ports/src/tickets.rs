//! Support-ticket facts other modules need (implemented by tickets).

use async_trait::async_trait;

use crate::{PgConnection, PortError, Uuid};

/// Ticket-based filtering for other modules' lists.
#[async_trait]
pub trait TicketSearchPort: Send + Sync {
    /// Orders that have a ticket in `status` (`open`, `answered`, `awaiting_customer` or
    /// `closed`), at most `limit` distinct ids. Ids only; never ticket text.
    async fn order_ids_with_status(
        &self,
        conn: &mut PgConnection,
        status: &str,
        limit: i64,
    ) -> Result<Vec<Uuid>, PortError>;
}
