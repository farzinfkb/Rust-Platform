//! `AccountDataPort` for the media module: the private identity documents and the
//! avatar of a deleted account are retired, and the files are removed from storage by the
//! existing purge job. The names of all the user's deleted files are blanked: they can hold a
//! person's name, and the rows stay. Uploads that were never completed go too. Other uploads of the customer (ticket attachments, order
//! files) stay: other people's records point at them, and they keep their names until they are deleted.
//! The export lists the user's files, without the private personal ones.

use std::marker::PhantomData;

use async_trait::async_trait;
use ports::account::{AccountDataPort, EXPORT_MAX_ROWS, ExportSection, rows_section};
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
        sqlx::query("DELETE FROM media.delete_previews WHERE person = $1")
            .bind(user)
            .execute(&mut *conn)
            .await?;
        // In the order in which other transactions lock several files.
        sqlx::query(
            "SELECT id FROM media.media
              WHERE owner_id = $1 AND (status <> 'deleted' OR filename <> '')
              ORDER BY id FOR UPDATE",
        )
        .bind(user)
        .execute(&mut *conn)
        .await?;
        // First, so that a deletion at the same moment either waits for this and sees the mark, or is
        // done and its row is in the next statement.
        sqlx::query(
            "UPDATE media.media SET owner_erased = true
              WHERE owner_id = $1 AND status <> 'deleted' AND NOT owner_erased",
        )
        .bind(user)
        .execute(&mut *conn)
        .await?;
        // Also the files deleted before: `retired` tells the ones that still need a purge job.
        let rows: Vec<(Uuid, bool)> = sqlx::query_as(
            "UPDATE media.media
                SET filename = '', status = 'deleted', deleted_at = COALESCE(deleted_at, now()),
                    purge_due_at = CASE WHEN status = 'deleted' THEN purge_due_at
                                        ELSE now() + interval '1 hour' END
              WHERE owner_id = $1
                AND (status = 'pending' OR (status <> 'deleted' AND purpose = ANY($2))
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

    /// Section `uploads`: what the user uploaded and did not delete, newest first. Identity documents
    /// (private files of a personal purpose) are left out, as the port asks.
    async fn export(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Vec<ExportSection>, PortError> {
        let personal: Vec<&str> = P::all()
            .iter()
            .filter(|p| p.personal())
            .map(|p| p.as_str())
            .collect();
        let (rows, total): (serde_json::Value, i64) = sqlx::query_as(
            "WITH own AS (
                 SELECT id, purpose, filename, content_type, size, created_at FROM media.media
                  WHERE owner_id = $1 AND status = 'ready'
                    AND NOT (visibility = 'private' AND purpose = ANY($2)))
             SELECT COALESCE((SELECT jsonb_agg(to_jsonb(o) ORDER BY o.created_at DESC, o.id DESC)
                                FROM (SELECT * FROM own ORDER BY created_at DESC, id DESC LIMIT $3) o),
                             '[]'),
                    (SELECT count(*) FROM own)",
        )
        .bind(user)
        .bind(&personal)
        .bind(EXPORT_MAX_ROWS)
        .fetch_one(conn)
        .await?;
        Ok(vec![ExportSection {
            key: "uploads",
            data: rows_section(rows, total),
        }])
    }
}
