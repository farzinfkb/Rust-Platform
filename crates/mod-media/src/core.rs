//! Rows, views, and the storage clean-up the jobs run.

use chrono::{DateTime, Duration, Utc};
use kit_db::Uuid;
use kit_http::ApiError;
use sqlx::PgConnection;

use crate::Media;
use crate::model::{MediaStatus, MediaView};
use crate::purpose::{MediaPurpose, Visibility};

/// Job kind: remove a deleted row's object from storage. Payload `{media_id}`.
pub const PURGE_JOB: &str = "media.purge";
/// Scheduled job kind: retire uploads that stayed `pending` for more than 24 hours.
pub const CLEANUP_JOB: &str = "media.cleanup_pending";

/// How long an upload may stay pending before the clean-up retires it.
const PENDING_MAX_AGE_HOURS: i64 = 24;
const CLEANUP_BATCH: i64 = 500;
/// Lifetime of a presigned download URL.
pub(crate) const DOWNLOAD_TTL_SECS: u32 = 300;

pub(crate) const COLS: &str = "id, owner_id, purpose, visibility, object_key, content_type, filename, size, status, created_at, ready_at, width, height";

#[derive(sqlx::FromRow)]
pub(crate) struct Row {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub purpose: String,
    pub visibility: String,
    pub object_key: String,
    pub content_type: String,
    pub filename: String,
    pub size: i64,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub ready_at: Option<DateTime<Utc>>,
    pub width: Option<i32>,
    pub height: Option<i32>,
}

impl Row {
    pub fn purpose<P: MediaPurpose>(&self) -> Result<P, ApiError> {
        P::parse(&self.purpose).ok_or_else(corrupt)
    }

    pub fn visibility(&self) -> Result<Visibility, ApiError> {
        Visibility::parse(&self.visibility).ok_or_else(corrupt)
    }

    pub fn status(&self) -> Result<MediaStatus, ApiError> {
        MediaStatus::parse(&self.status).ok_or_else(corrupt)
    }

    /// The view; `url` is filled by the caller (permanent, presigned or none).
    pub fn view<P: MediaPurpose>(
        &self,
        url: Option<String>,
        url_expires_at: Option<DateTime<Utc>>,
    ) -> Result<MediaView<P>, ApiError> {
        Ok(MediaView {
            id: self.id,
            purpose: self.purpose()?,
            visibility: self.visibility()?,
            status: self.status()?,
            filename: self.filename.clone(),
            content_type: self.content_type.clone(),
            size: self.size,
            owner_id: self.owner_id,
            url,
            url_expires_at,
            created_at: self.created_at,
            ready_at: self.ready_at,
            width: self.width.and_then(|w| u32::try_from(w).ok()),
            height: self.height.and_then(|h| u32::try_from(h).ok()),
            variants: Vec::new(),
        })
    }
}

/// A row the CHECK constraints should make impossible.
fn corrupt() -> ApiError {
    tracing::error!("media row has an unknown purpose, visibility or status");
    ApiError::internal()
}

pub(crate) async fn fetch(conn: &mut PgConnection, id: Uuid) -> Result<Option<Row>, sqlx::Error> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM media.media WHERE id = $1 AND status <> 'deleted'"
    )))
    .bind(id)
    .fetch_optional(conn)
    .await
}

/// Marks a pending or ready row deleted and queues the object's removal, in the caller's
/// transaction. `by` is `None` for system clean-up. Returns false when the row was not live.
pub(crate) async fn retire(
    conn: &mut PgConnection,
    id: Uuid,
    by: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let done: Option<Uuid> = sqlx::query_scalar(
        "UPDATE media.media SET status = 'deleted', deleted_at = now(), deleted_by = $2
          WHERE id = $1 AND status <> 'deleted' RETURNING id",
    )
    .bind(id)
    .bind(by)
    .fetch_optional(&mut *conn)
    .await?;
    if done.is_none() {
        return Ok(false);
    }
    enqueue_purge(conn, id).await?;
    Ok(true)
}

async fn enqueue_purge(conn: &mut PgConnection, id: Uuid) -> Result<(), sqlx::Error> {
    let job = kit_jobs::Job::new(PURGE_JOB, serde_json::json!({"media_id": id}))
        .dedupe_key(format!("{PURGE_JOB}:{id}"));
    kit_jobs::enqueue(conn, job).await?;
    Ok(())
}

/// Why a job could not finish (the worker retries).
#[derive(Debug)]
pub struct MediaJobError(pub String);

impl std::fmt::Display for MediaJobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MediaJobError {}

impl From<sqlx::Error> for MediaJobError {
    fn from(e: sqlx::Error) -> Self {
        MediaJobError(e.to_string())
    }
}

impl<P: MediaPurpose> Media<P> {
    /// [`PURGE_JOB`]: deletes the object of a deleted row from storage (a missing object is
    /// fine) and stamps `purged_at`. Rows that are live, unknown or already purged are skipped,
    /// so replays are harmless.
    pub async fn purge(&self, id: Uuid) -> Result<bool, MediaJobError> {
        let storage = self
            .0
            .storage
            .as_ref()
            .ok_or_else(|| MediaJobError("media storage is not configured".into()))?;
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT visibility, object_key FROM media.media
              WHERE id = $1 AND status = 'deleted' AND purged_at IS NULL",
        )
        .bind(id)
        .fetch_optional(self.db().pool())
        .await?;
        let Some((visibility, key)) = row else {
            return Ok(false);
        };
        let visibility = Visibility::parse(&visibility)
            .ok_or_else(|| MediaJobError("unknown visibility".into()))?;
        storage
            .store
            .delete(visibility, &key)
            .await
            .map_err(|e| MediaJobError(e.to_string()))?;
        // The renditions go with the original (a missing object is fine).
        let variant_keys: Vec<String> =
            sqlx::query_scalar("SELECT object_key FROM media.variants WHERE media_id = $1")
                .bind(id)
                .fetch_all(self.db().pool())
                .await?;
        for vk in &variant_keys {
            storage
                .store
                .delete(Visibility::Public, vk)
                .await
                .map_err(|e| MediaJobError(e.to_string()))?;
        }
        sqlx::query("DELETE FROM media.variants WHERE media_id = $1")
            .bind(id)
            .execute(self.db().pool())
            .await?;
        sqlx::query("UPDATE media.media SET purged_at = now() WHERE id = $1")
            .bind(id)
            .execute(self.db().pool())
            .await?;
        Ok(true)
    }

    /// [`CLEANUP_JOB`]: retires uploads still `pending` after 24 hours (their objects, if any,
    /// are removed by [`PURGE_JOB`]s queued here). Up to 500 per run; a no-op without storage.
    pub async fn cleanup_pending(&self) -> Result<u64, MediaJobError> {
        if !self.enabled() {
            return Ok(0);
        }
        let cutoff = Utc::now() - Duration::hours(PENDING_MAX_AGE_HOURS);
        let mut tx = self.db().pool().begin().await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "WITH old AS (
                 SELECT id FROM media.media WHERE status = 'pending' AND created_at < $1
                  ORDER BY created_at LIMIT $2 FOR UPDATE SKIP LOCKED)
             UPDATE media.media m SET status = 'deleted', deleted_at = now()
               FROM old WHERE m.id = old.id RETURNING m.id",
        )
        .bind(cutoff)
        .bind(CLEANUP_BATCH)
        .fetch_all(&mut *tx)
        .await?;
        for id in &ids {
            enqueue_purge(&mut tx, *id).await?;
        }
        tx.commit().await?;
        Ok(ids.len() as u64)
    }
}
