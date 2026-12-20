//! `AccountDataPort` for the media module (decisions §79): the private identity documents and the
//! avatar of a deleted account are retired, and the files are removed from storage by the
//! existing purge job. Other uploads of the customer (ticket attachments, order files) stay: other
//! people's records point at them.

use std::marker::PhantomData;

use async_trait::async_trait;
use ports::account::AccountDataPort;
use ports::{PgConnection, PortError, Uuid};

use crate::MediaPurpose;

/// Stateless: works inside the caller's connection. Retires the files of the purposes the app
/// marks [`MediaPurpose::personal`].
#[derive(Debug)]
pub struct AccountDataService<P>(PhantomData<fn() -> P>);

impl<P> AccountDataService<P> {
    pub const fn new() -> Self {
        Self(PhantomData)
    }
}

impl<P> Default for AccountDataService<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P> Clone for AccountDataService<P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P> Copy for AccountDataService<P> {}

#[async_trait]
impl<P: MediaPurpose> AccountDataPort for AccountDataService<P> {
    async fn anonymise(&self, conn: &mut PgConnection, user: Uuid) -> Result<(), PortError> {
        let personal: Vec<&str> = P::all()
            .iter()
            .filter(|p| p.personal())
            .map(|p| p.as_str())
            .collect();
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM media.media
              WHERE owner_id = $1 AND purpose = ANY($2) AND status <> 'deleted' ORDER BY id",
        )
        .bind(user)
        .bind(&personal)
        .fetch_all(&mut *conn)
        .await?;
        for id in ids {
            // Marks the row deleted and queues the object's removal in this transaction.
            crate::core::retire(conn, id, None).await?;
        }
        Ok(())
    }
}
