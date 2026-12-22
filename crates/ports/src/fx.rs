//! Foreign-currency requests as other modules need them (implemented by `mod-fx`): support
//! tickets check that a customer owns the request they refer to, customer e-mails read the number
//! and the failure reason. Nobody reads the `fx` schema.

use async_trait::async_trait;

use crate::{PgConnection, PortError, Uuid};

/// An FX request a customer may refer to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FxRequestRef {
    /// Id of the request.
    pub id: Uuid,
    /// Short human-readable number (`FX-100001`).
    pub number: String,
}

/// Read access to foreign-currency requests.
#[async_trait]
pub trait FxRequestPort: Send + Sync {
    /// The request `id` when it belongs to `user`. `None` when there is no such request or it
    /// is someone else's: the two cases are deliberately indistinguishable. Any status counts
    /// (an unpaid or expired request can still be asked about).
    async fn find_owned(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        id: Uuid,
    ) -> Result<Option<FxRequestRef>, PortError>;

    /// The staff text shown to the customer when the request failed. `None` when the request is
    /// not failed or has no reason. Default: none, so existing implementations keep working.
    async fn failure_reason(
        &self,
        _conn: &mut PgConnection,
        _request: Uuid,
    ) -> Result<Option<String>, PortError> {
        Ok(None)
    }
}
