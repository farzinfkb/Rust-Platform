//! Rows, views, and the storage clean-up the jobs run.

use chrono::{DateTime, Duration, Utc};
use kit_db::Uuid;
use kit_files::FileKey;
use kit_http::ApiError;
use sqlx::PgConnection;

use crate::model::{MediaStatus, MediaView};
use crate::purpose::{MediaPurpose, Visibility};
use crate::{Media, Storage};

/// Job kind: remove a deleted row's object from storage. Payload `{media_id}`.
pub const PURGE_JOB: &str = "media.purge";
/// Scheduled job kind: retire uploads that stayed `pending` for more than 24 hours, and remove
/// files that [`PURGE_JOB`] could not.
pub const CLEANUP_JOB: &str = "media.cleanup_pending";

/// How long an upload may stay pending before the clean-up retires it.
pub(crate) const PENDING_MAX_AGE_HOURS: i64 = 24;
const CLEANUP_BATCH: i64 = 500;
/// Deleted rows one clean-up run purges.
const PURGE_BATCH: i64 = 500;
/// Failures in a row that end the run: storage is down, and every call may wait for its timeout.
const PURGE_MAX_FAILURES: u32 = 5;
/// Deleted rows whose files are due, oldest first (`$1` rows of the backends `$2`); served by `media_purge_idx`. A purge
/// counts as final only when it ran an hour after the upload URL expired: storage checks the expiry
/// when a request starts, so a slow upload can end later than that.
const PURGE_DUE_SQL: &str = "SELECT id FROM media.media
      WHERE status = 'deleted'
        AND (purged_at IS NULL OR purged_at - upload_expires_at < interval '1 hour')
        AND (purged_at IS NULL OR upload_expires_at < now() - interval '1 hour')
        AND COALESCE(purge_due_at, deleted_at, created_at) <= now()
        AND backend = ANY ($2)
      ORDER BY COALESCE(purge_due_at, deleted_at, created_at) LIMIT $1";
/// Lifetime of a presigned download URL.
pub(crate) const DOWNLOAD_TTL_SECS: u32 = 300;

pub(crate) const COLS: &str = "id, owner_id, purpose, visibility, object_key, content_type, filename, size, status, created_at, ready_at, width, height, backend";

/// Where the bytes of a row are.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Backend {
    /// The object storage, reached with presigned URLs.
    Object,
    /// The server's own file store.
    File,
}

impl Backend {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Backend::Object => "object",
            Backend::File => "file",
        }
    }
}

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
    pub backend: String,
}

impl Row {
    /// Whether the server keeps the file itself, so that it has no URL here.
    pub(crate) fn in_file_store(&self) -> bool {
        self.backend == Backend::File.as_str()
    }

    pub(crate) fn purpose<P: MediaPurpose>(&self) -> Result<P, ApiError> {
        P::parse(&self.purpose).ok_or_else(corrupt)
    }

    pub(crate) fn visibility(&self) -> Result<Visibility, ApiError> {
        Visibility::parse(&self.visibility).ok_or_else(corrupt)
    }

    pub(crate) fn status(&self) -> Result<MediaStatus, ApiError> {
        MediaStatus::parse(&self.status).ok_or_else(corrupt)
    }

    /// The view; `url` is filled by the caller (permanent, presigned or none).
    pub(crate) fn view<P: MediaPurpose>(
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

/// A row of a purpose the app no longer has, or a value the CHECK constraints should make impossible.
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
/// transaction. `by` is `None` for system clean-up. Returns false when the row was not live. The name
/// goes when nobody needs it: the owner was erased, or the upload was never completed.
pub(crate) async fn retire(
    conn: &mut PgConnection,
    id: Uuid,
    by: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let done: Option<Uuid> = sqlx::query_scalar(
        // The purge job gets an hour before the clean-up takes over.
        "UPDATE media.media SET status = 'deleted', deleted_at = now(), deleted_by = $2,
                purge_due_at = now() + interval '1 hour',
                filename = CASE WHEN owner_erased OR status = 'pending' THEN '' ELSE filename END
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

pub(crate) async fn enqueue_purge(conn: &mut PgConnection, id: Uuid) -> Result<(), sqlx::Error> {
    kit_jobs::enqueue(conn, purge_job(id)).await?;
    Ok(())
}

pub(crate) fn purge_job(id: Uuid) -> kit_jobs::Job {
    kit_jobs::Job::new(PURGE_JOB, serde_json::json!({"media_id": id}))
        .dedupe_key(format!("{PURGE_JOB}:{id}"))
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
        MediaJobError(kit_db::Redacted(&e).to_string())
    }
}

impl<P: MediaPurpose> Media<P> {
    /// [`PURGE_JOB`]: deletes the objects of a deleted row from storage (a missing object is
    /// fine) and stamps `purged_at`. Rows that are live, unknown or already purged are skipped,
    /// so replays are harmless. A row purged earlier than an hour after its upload URL expired is
    /// purged once more after that hour, because an upload could have written the object again. What
    /// the file counted against a quota is given back once it is gone.
    pub async fn purge(&self, id: Uuid) -> Result<bool, MediaJobError> {
        if self.backends().is_empty() {
            return Err(not_configured());
        }
        let row: Option<(String, String, String, Vec<String>)> = sqlx::query_as(
            "SELECT backend, visibility, object_key,
                    COALESCE(rendition_keys, '{}') || COALESCE(removing_keys, '{}')
                    || ARRAY(SELECT object_key FROM media.variants WHERE media_id = $1)
               FROM media.media
              WHERE id = $1 AND status = 'deleted'
                AND (purged_at IS NULL
                     OR (purged_at - upload_expires_at < interval '1 hour'
                         AND upload_expires_at < now() - interval '1 hour'))",
        )
        .bind(id)
        .fetch_optional(self.db().pool())
        .await?;
        let Some((backend, visibility, key, renditions)) = row else {
            return Ok(false);
        };
        let deleted = if backend == Backend::File.as_str() {
            self.delete_file(key).await
        } else {
            match &self.0.storage {
                Some(storage) => delete_objects(storage, &visibility, &key, renditions).await,
                None => Err(not_configured()),
            }
        };
        if let Err(e) = deleted {
            // Behind the other due rows, and out of the way of the job's own retries.
            sqlx::query(
                "UPDATE media.media SET purge_due_at = now() + interval '1 hour' WHERE id = $1",
            )
            .bind(id)
            .execute(self.db().pool())
            .await?;
            return Err(e);
        }
        let mut tx = self.db().pool().begin().await?;
        // Locked, so that of two purges at once only one gives the bytes back.
        let (quota_owner, size): (Option<Uuid>, i64) =
            sqlx::query_as("SELECT quota_owner, size FROM media.media WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        sqlx::query(
            "WITH gone AS (DELETE FROM media.variants WHERE media_id = $1)
             UPDATE media.media SET purged_at = now(), removing_keys = NULL, removing_since = NULL,
                    quota_owner = NULL
              WHERE id = $1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if let Some(owner) = quota_owner {
            crate::quota::give_back(&mut tx, owner, size).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    async fn delete_file(&self, key: String) -> Result<(), MediaJobError> {
        let files = self.0.files.as_ref().ok_or_else(not_configured)?;
        let key = FileKey::new(key).map_err(|e| MediaJobError(e.to_string()))?;
        files
            .delete(&key)
            .await
            .map_err(|e| MediaJobError(crate::files::store_text(&e)))
    }

    /// The backends this host has a store for.
    pub(crate) fn backends(&self) -> Vec<&'static str> {
        let object = self.0.storage.is_some().then_some(Backend::Object);
        let file = self.0.files.is_some().then_some(Backend::File);
        object
            .into_iter()
            .chain(file)
            .map(Backend::as_str)
            .collect()
    }

    /// Whether this host has the store that the row's file is in.
    pub(crate) fn has_store_of(&self, row: &Row) -> bool {
        self.backends().contains(&row.backend.as_str())
    }

    /// 503 when the host has neither an object storage nor a file store.
    pub(crate) fn any_store(&self) -> Result<(), ApiError> {
        if self.backends().is_empty() {
            return Err(crate::util::unavailable());
        }
        Ok(())
    }

    /// [`CLEANUP_JOB`]: retires uploads still `pending` after 24 hours, up to 500 per run, and
    /// returns how many. Drops deletion previews that are over. Then removes, in each store, the files
    /// of up to 500 deleted rows that are due: the ones just retired, those whose [`PURGE_JOB`] ran out
    /// of attempts, and those purged while an upload could still arrive. A file that cannot be removed
    /// is logged and tried again an hour later. Last, what processes that died left in the file store.
    /// A no-op without a store.
    pub async fn cleanup_pending(&self) -> Result<u64, MediaJobError> {
        if self.backends().is_empty() {
            return Ok(0);
        }
        let cutoff = Utc::now() - Duration::hours(PENDING_MAX_AGE_HOURS);
        // No purge job for these: the sweep below takes them.
        let retired = sqlx::query(
            "WITH old AS (
                 SELECT id FROM media.media WHERE status = 'pending' AND created_at < $1
                  ORDER BY created_at LIMIT $2 FOR UPDATE SKIP LOCKED)
             UPDATE media.media m
                SET status = 'deleted', deleted_at = now(), purge_due_at = now(), filename = ''
               FROM old WHERE m.id = old.id",
        )
        .bind(cutoff)
        .bind(CLEANUP_BATCH)
        .execute(self.db().pool())
        .await?
        .rows_affected();
        // A process of the release before purges without looking at `removing_keys`.
        sqlx::query(
            "UPDATE media.media SET purged_at = NULL, purge_due_at = now()
              WHERE id = ANY (ARRAY(
                    SELECT id FROM media.media
                     WHERE removing_keys IS NOT NULL AND status = 'deleted' AND purged_at IS NOT NULL
                     LIMIT $1 FOR UPDATE SKIP LOCKED))",
        )
        .bind(CLEANUP_BATCH)
        .execute(self.db().pool())
        .await?;
        crate::unused::forget_old_previews(self.db().pool()).await?;
        // Each on its own, so that a store that is down does not keep the files of the other one.
        for backend in self.backends() {
            self.purge_due(backend).await?;
        }
        if let Some(files) = &self.0.files {
            let age = std::time::Duration::from_secs(PENDING_MAX_AGE_HOURS.unsigned_abs() * 3600);
            if let Err(e) = files.remove_leftovers(age).await {
                tracing::warn!(error = %crate::files::store_text(&e), "leftovers of uploads not removed");
            }
        }
        Ok(retired)
    }

    /// Purges due rows of one store, oldest first. A failure moves its row an hour back, so rows that always
    /// fail cannot keep the others waiting.
    async fn purge_due(&self, backend: &str) -> Result<(), MediaJobError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(PURGE_DUE_SQL)
            .bind(PURGE_BATCH)
            .bind([backend])
            .fetch_all(self.db().pool())
            .await?;
        let mut failures = 0;
        for id in ids {
            match self.purge(id).await {
                Ok(_) => failures = 0,
                Err(e) => {
                    tracing::warn!(media_id = %id, error = %e, "media purge failed");
                    failures += 1;
                    if failures == PURGE_MAX_FAILURES {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

fn not_configured() -> MediaJobError {
    MediaJobError("media storage is not configured".into())
}

/// Removes an original and its renditions.
async fn delete_objects(
    storage: &Storage,
    visibility: &str,
    key: &str,
    mut renditions: Vec<String>,
) -> Result<(), MediaJobError> {
    let visibility =
        Visibility::parse(visibility).ok_or_else(|| MediaJobError("unknown visibility".into()))?;
    renditions.sort_unstable();
    renditions.dedup();
    let renditions = renditions.iter().map(|k| (Visibility::Public, k.as_str()));
    for (visibility, key) in std::iter::once((visibility, key)).chain(renditions) {
        storage
            .store
            .delete(visibility, key)
            .await
            .map_err(|e| MediaJobError(e.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The planner uses a partial index only when the query implies its condition.
    #[tokio::test]
    async fn due_files_are_found_through_the_index() {
        let t = kit_db::testing::TestDb::new(&[&crate::MIGRATIONS]).await;
        let mut tx = t.db().pool().begin().await.unwrap();
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await
            .unwrap();
        let sql = format!("EXPLAIN (COSTS OFF) {PURGE_DUE_SQL}");
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(PURGE_BATCH)
            .bind(["object", "file"])
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        let plan = plan.join("\n");
        assert!(
            plan.contains("media_purge_idx") && !plan.contains("Sort"),
            "{plan}"
        );
    }
}
