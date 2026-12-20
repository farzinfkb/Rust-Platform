//! `AccountDataPort` for the media module (decisions §79): the private identity documents and the
//! avatar of a deleted account are retired, and the files are removed from storage by the
//! existing purge job. Other uploads of the customer (ticket attachments, order files) stay: other
//! people's records point at them.

use async_trait::async_trait;
use ports::account::AccountDataPort;
use ports::{PgConnection, PortError, Uuid};

/// Purposes whose files are personal to the uploader and have no other reader.
const PERSONAL_PURPOSES: &[&str] = &["kyc_document", "avatar"];

/// Stateless: works inside the caller's connection.
#[derive(Debug, Clone, Copy, Default)]
pub struct AccountDataService;

#[async_trait]
impl AccountDataPort for AccountDataService {
    async fn anonymise(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM media.media
              WHERE owner_id = $1 AND purpose = ANY($2) AND status <> 'deleted' ORDER BY id",
        )
        .bind(user)
        .bind(PERSONAL_PURPOSES)
        .fetch_all(&mut *conn)
        .await?;
        for id in ids {
            // Marks the row deleted and queues the object's removal in this transaction.
            crate::core::retire(conn, id, None).await?;
        }
        Ok(())
    }
}
