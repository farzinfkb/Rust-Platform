//! Customer identity-verification level (implemented by `mod-kyc`).
//!
//! Other modules ask for the level when they gate an action (wallet top-ups, large
//! payments); they never read the `kyc` schema.

use async_trait::async_trait;

use crate::{PgConnection, PortError, Uuid};

/// No verified identity.
pub const LEVEL_NONE: u8 = 0;
/// Documents submitted, waiting for the provider or a reviewer.
pub const LEVEL_PENDING: u8 = 1;
/// Identity verified (automatically or by staff).
pub const LEVEL_VERIFIED: u8 = 2;

/// Read access to identity verification.
#[async_trait]
pub trait KycPort: Send + Sync {
    /// The user's verification level, 0 to 2. A rejected submission is level 0 again; a user who
    /// never submitted anything is level 0. Read on the caller's connection.
    async fn level(&self, conn: &mut PgConnection, user: Uuid) -> Result<u8, PortError>;

    /// The reason of the user's current rejection (staff text shown to the customer), when they
    /// are rejected and a reason exists. Never national ids or card data. Default: none, so
    /// existing implementations keep working.
    async fn rejection_reason(
        &self,
        _conn: &mut PgConnection,
        _user: Uuid,
    ) -> Result<Option<String>, PortError> {
        Ok(None)
    }
}
