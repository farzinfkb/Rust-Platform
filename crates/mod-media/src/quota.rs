//! How many bytes an owner may have stored.

use kit_db::Uuid;
use sqlx::PgConnection;

use crate::Media;
use crate::purpose::MediaPurpose;

/// What an owner has stored and may store. Only files stored with [`crate::NewFile::quota_owner`] count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Usage {
    /// Bytes stored. A deleted file counts until it is removed from the store.
    pub used_bytes: u64,
    /// The limit in bytes; `None` for no limit.
    pub quota_bytes: Option<u64>,
}

impl Usage {
    /// Bytes that still fit; `None` for no limit.
    pub fn left(&self) -> Option<u64> {
        self.quota_bytes
            .map(|quota| quota.saturating_sub(self.used_bytes))
    }
}

impl<P: MediaPurpose> Media<P> {
    /// What `owner` has stored and may store. An unknown owner has nothing and no limit.
    ///
    /// # Errors
    /// The database failed.
    pub async fn usage(&self, conn: &mut PgConnection, owner: Uuid) -> Result<Usage, sqlx::Error> {
        let row: Option<(i64, Option<i64>)> =
            sqlx::query_as("SELECT used_bytes, quota_bytes FROM media.quotas WHERE owner = $1")
                .bind(owner)
                .fetch_optional(conn)
                .await?;
        let (used, quota) = row.unwrap_or_default();
        Ok(Usage {
            used_bytes: used.unsigned_abs(),
            quota_bytes: quota.map(i64::unsigned_abs),
        })
    }

    /// Limits what `owner` may store to `quota_bytes`; `None` takes the limit away. A limit below what is stored already
    /// removes nothing and only refuses new files.
    ///
    /// # Errors
    /// The database failed.
    pub async fn set_quota(
        &self,
        conn: &mut PgConnection,
        owner: Uuid,
        quota_bytes: Option<u64>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media.quotas (owner, quota_bytes) VALUES ($1, $2)
             ON CONFLICT (owner) DO UPDATE SET quota_bytes = EXCLUDED.quota_bytes",
        )
        .bind(owner)
        .bind(quota_bytes.map(|q| i64::try_from(q).unwrap_or(i64::MAX)))
        .execute(conn)
        .await?;
        Ok(())
    }
}

/// Counts `bytes` against the quota of `owner`, or returns false if they do not fit. One statement decides, so two files at
/// once cannot both get the last bytes. Lock the media row first, as the purge does.
pub(crate) async fn charge(
    conn: &mut PgConnection,
    owner: Uuid,
    bytes: i64,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "INSERT INTO media.quotas AS q (owner, used_bytes) VALUES ($1, $2)
         ON CONFLICT (owner) DO UPDATE SET used_bytes = q.used_bytes + $2
          WHERE q.quota_bytes IS NULL OR q.used_bytes + $2 <= q.quota_bytes",
    )
    .bind(owner)
    .bind(bytes)
    .execute(conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Gives `bytes` back to `owner`, once the file is gone.
pub(crate) async fn give_back(
    conn: &mut PgConnection,
    owner: Uuid,
    bytes: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE media.quotas SET used_bytes = GREATEST(used_bytes - $2, 0) WHERE owner = $1",
    )
    .bind(owner)
    .bind(bytes)
    .execute(conn)
    .await?;
    Ok(())
}
