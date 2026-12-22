//! `AccountDataPort` for the media module: the private identity documents and the
//! avatar of a deleted account are retired, and the files are removed from storage by the
//! existing purge job. The names of all the user's deleted files are blanked: they can hold a
//! person's name, and the rows stay. Other uploads of the customer (ticket attachments, order
//! files) stay: other people's records point at them, and they keep their names.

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
    /// Creates the service; it holds no state.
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
        // Also the files deleted before: `retired` tells the ones that still need a purge job.
        let rows: Vec<(Uuid, bool)> = sqlx::query_as(
            "UPDATE media.media
                SET filename = '', status = 'deleted', deleted_at = COALESCE(deleted_at, now()),
                    purge_due_at = CASE WHEN status = 'deleted' THEN purge_due_at
                                        ELSE now() + interval '1 hour' END
              WHERE owner_id = $1
                AND ((status <> 'deleted' AND purpose = ANY($2))
                     OR (status = 'deleted' AND filename <> ''))
             RETURNING id, COALESCE(deleted_at = now(), false) AS retired",
        )
        .bind(user)
        .bind(&personal)
        .fetch_all(&mut *conn)
        .await?;
        let jobs: Vec<_> = rows
            .into_iter()
            .filter(|(_, retired)| *retired)
            .map(|(id, _)| crate::core::purge_job(id))
            .collect();
        kit_jobs::enqueue_many(conn, &jobs).await?;
        Ok(())
    }
}
