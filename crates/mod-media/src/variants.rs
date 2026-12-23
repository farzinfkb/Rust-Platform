//! AVIF and WebP renditions of public images.
//!
//! * `POST /media/{id}/complete` queues [`VARIANTS_JOB`] for a ready, public, decodable image of
//!   a site purpose (`MediaPurpose::is_site_asset`). A sweep ([`VARIANTS_SWEEP_JOB`]) queues the same for
//!   uploads that were never looked at (images from before this feature, a lost job).
//! * The job reads the original from storage, decodes it (limits first), encodes AVIF and
//!   WebP at a few widths on a blocking thread and writes the renditions next to the original
//!   (`<key without extension>_<width>w.<format>`). Every rendition is kept, also one larger than
//!   the original, so both formats offer the same widths ([`RENDITION_POLICY`]).
//! * Renditions are listed on `MediaView.variants` and on the public
//!   `GET /api/v1/public/media/{id}`. The original is never changed or removed by this job.
//! * Off unless the module has storage **and** a transcoder ([`Media::with_transcoder`]).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRef, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::{ApiError, Path};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

use crate::config::MediaConfig;
use crate::core::{MediaJobError, Row, fetch};
use crate::model::{MediaStatus, MediaVariant, PublicMediaView, VariantsQueued};
use crate::purpose::{MediaPurpose, Visibility};
use crate::transcode::{
    EncodedVariant, ImageTranscoder, TranscodeError, Transcoded, VariantFormat, can_decode,
};
use crate::util::db_err;
use crate::{Media, Storage};
use kit_api::Caller;

/// Job kind: make the renditions of one upload. Payload `{media_id}`.
pub const VARIANTS_JOB: &str = "media.variants";
/// Scheduled job kind: queue [`VARIANTS_JOB`] for uploads nobody looked at yet.
pub const VARIANTS_SWEEP_JOB: &str = "media.variants_sweep";

/// Uploads one sweep queues.
const SWEEP_BATCH: usize = 25;
/// Uploads one sweep looks at.
const SWEEP_LOOK: i64 = 100;
/// Runs without a result (five per job) after which the sweep gives an image up. Enough to outlast
/// a few hours without storage.
const MAX_TRIES: i32 = 25;
/// Seconds before a job that found the encoder busy looks again: a quarter of the time the image has been
/// ready, within these. Each look is a row in the job table, and a backlog may hold thousands of images.
const BUSY_DELAY: (f64, f64) = (20.0, 300.0);
/// Same short shared caching as the CMS public answers.
const PUBLIC_CACHE: &str = "public, max-age=60, stale-while-revalidate=300";

/// What the job did with an upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariantsOutcome {
    /// Renditions stored.
    Done {
        /// Number of renditions stored, counting each format and width.
        kept: usize,
    },
    /// Another image is being encoded in this process: the same job is queued again for later.
    Deferred,
    /// Nothing to do: no transcoder, not a public ready image of a site purpose, already done.
    Skipped,
    /// The file is gone: deleted meanwhile, or missing in storage (final until a rebuild).
    Gone,
    /// The bytes are not a decodable image, too large to decode, or a rendition cannot be encoded.
    Failed,
}

/// Does this upload get renditions?
pub(crate) fn eligible<P: MediaPurpose>(purpose: P, content_type: &str) -> bool {
    purpose.is_site_asset() && can_decode(content_type)
}

/// `<key without its extension>_<width>w.<format>`.
fn variant_key(object_key: &str, width: u32, format: VariantFormat) -> String {
    let base = object_key.rsplit_once('.').map_or(object_key, |(b, _)| b);
    format!("{base}_{width}w.{}", format.as_str())
}

/// Queues the job for one upload (in the caller's transaction); `true` when a job was added.
///
/// The dedupe key names the rendition widths: kit-jobs keeps a finished job's
/// key until retention archives it, so a key without them would block re-queuing an image whose
/// widths changed. `nonce` makes a repeated request a new job instead.
pub(crate) async fn enqueue(
    conn: &mut PgConnection,
    id: Uuid,
    purpose: impl MediaPurpose,
    nonce: Option<i64>,
) -> Result<bool, sqlx::Error> {
    let key = match nonce {
        Some(n) => format!("{VARIANTS_JOB}:{id}:{n}"),
        None => dedupe_key(id, purpose),
    };
    let added = kit_jobs::enqueue(
        conn,
        kit_jobs::Job::new(VARIANTS_JOB, serde_json::json!({"media_id": id})).dedupe_key(key),
    )
    .await?;
    Ok(added.is_some())
}

/// Queues the job again for an image whose turn has not come, under a key of its own: the job that asks
/// is still running, so a key both could have would drop the image. A running job makes at most one
/// waiting one, and the sweep leaves an image alone that was looked at within the hour, so they do not
/// multiply. `false` when the image needs no renditions any more.
async fn enqueue_later(pool: &sqlx::PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let ready_for: Option<f64> = sqlx::query_scalar(
        "UPDATE media.media SET variants_checked_at = now()
          WHERE id = $1 AND status = 'ready' AND visibility = 'public' AND variants_state IS NULL
         RETURNING COALESCE(extract(epoch FROM now() - ready_at), 0)::float8",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(ready_for) = ready_for else {
        return Ok(false);
    };
    let delay = (ready_for / 4.0).clamp(BUSY_DELAY.0, BUSY_DELAY.1);
    enqueue_again(&mut tx, id, std::time::Duration::from_secs_f64(delay)).await?;
    tx.commit().await?;
    Ok(true)
}

/// Queues one more job for an image, whatever jobs it has or had.
async fn enqueue_again(
    conn: &mut PgConnection,
    id: Uuid,
    delay: std::time::Duration,
) -> Result<(), sqlx::Error> {
    kit_jobs::enqueue(
        conn,
        kit_jobs::Job::new(VARIANTS_JOB, serde_json::json!({"media_id": id}))
            .delay(delay)
            .dedupe_key(format!("{VARIANTS_JOB}:{id}:later:{}", kit_db::new_id())),
    )
    .await?;
    Ok(())
}

/// Version of the rules that decide which renditions are made. Part of the dedupe key: bump it
/// whenever the output changes, and ship a migration that clears `variants_state` of the images
/// to redo (a finished job keeps its key until retention, so the old key would block them).
///
/// * v1 (no suffix): a rendition not smaller than the original was dropped, per format.
/// * v2: every rendition is kept, so both formats have the same widths.
/// * v3: no rendition is wider than [`crate::MAX_RENDITION_WIDTH`]. Renditions made before stay
///   valid, so no migration redoes them.
/// * v4: colours are converted to sRGB, and an animated image gets no renditions. Which stored images
///   this concerns is not known, so no migration redoes them: the rebuild endpoint does.
pub const RENDITION_POLICY: &str = "v4";

/// `media.variants:<id>:w128-256-512-1024:v4`: one job per image, set of widths and rendition
/// policy.
pub(crate) fn dedupe_key(id: Uuid, purpose: impl MediaPurpose) -> String {
    let widths: Vec<String> = purpose.widths().iter().map(u32::to_string).collect();
    format!(
        "{VARIANTS_JOB}:{id}:w{}:{RENDITION_POLICY}",
        widths.join("-")
    )
}

#[derive(sqlx::FromRow)]
struct VariantRow {
    media_id: Uuid,
    format: String,
    width: i32,
    height: i32,
    object_key: String,
    size: i64,
}

/// The renditions of `ids`, smallest width first, AVIF before WebP.
pub(crate) async fn load(
    conn: &mut PgConnection,
    config: &MediaConfig,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, Vec<MediaVariant>>, sqlx::Error> {
    let mut out: HashMap<Uuid, Vec<MediaVariant>> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let rows: Vec<VariantRow> = sqlx::query_as(
        "SELECT media_id, format, width, height, object_key, size FROM media.variants
          WHERE media_id = ANY($1) ORDER BY width, format",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    for r in rows {
        let (Some(format), Ok(width), Ok(height)) = (
            VariantFormat::parse(&r.format),
            u32::try_from(r.width),
            u32::try_from(r.height),
        ) else {
            continue;
        };
        out.entry(r.media_id).or_default().push(MediaVariant {
            format,
            content_type: format.content_type().to_owned(),
            width,
            height,
            size: r.size,
            url: config.public_url(&r.object_key),
        });
    }
    Ok(out)
}

impl<P: MediaPurpose> Media<P> {
    /// Renditions come from this transcoder (production: [`crate::ImageCrateTranscoder`]).
    /// Without one no job is queued and every `variants` list stays empty.
    #[must_use]
    pub fn with_transcoder(mut self, transcoder: Arc<dyn ImageTranscoder>) -> Self {
        Arc::make_mut(&mut self.0).transcoder = Some(transcoder);
        self
    }

    /// True when new uploads get renditions.
    pub fn variants_enabled(&self) -> bool {
        self.0.storage.is_some() && self.0.transcoder.is_some()
    }

    /// [`VARIANTS_JOB`]: makes the renditions of `id`. Safe to replay: a finished upload is
    /// skipped, storage keys are deterministic and a repeat overwrites the same objects.
    /// Storage and database errors are retried by the worker; an undecodable or missing file is
    /// final.
    ///
    /// One image at a time per process: an AVIF encode holds a full core for about 15 seconds (2400
    /// pixels wide). A job that finds another one at work does not wait, it queues itself again
    /// ([`VariantsOutcome::Deferred`]), so a backlog of images takes one place of the job worker and
    /// leaves the others to other jobs. The one at work makes the next one due when it ends.
    pub async fn make_variants(&self, id: Uuid) -> Result<VariantsOutcome, MediaJobError> {
        if !self.variants_enabled() {
            return Ok(VariantsOutcome::Skipped);
        }
        // Before the source is loaded, too: it is held in memory.
        let Ok(slot) = Arc::clone(&self.0.encode_slot).try_acquire_owned() else {
            if !enqueue_later(self.db().pool(), id).await? {
                return self.nothing_to_make(id).await;
            }
            // The holder may have ended, and looked for the next job, before this one was queued.
            if self.0.encode_slot.available_permits() > 0 {
                self.wake_next().await;
            }
            return Ok(VariantsOutcome::Deferred);
        };
        let done = self.make_variants_in(slot, id).await;
        self.wake_next().await;
        done
    }

    async fn wake_next(&self) {
        if let Err(e) = kit_jobs::run_next(self.db().pool(), VARIANTS_JOB).await {
            // The next image then waits for its own time.
            tracing::warn!(error = %kit_db::Redacted(&e), "image variants: next job not woken");
        }
    }

    async fn make_variants_in(
        &self,
        slot: tokio::sync::OwnedSemaphorePermit,
        id: Uuid,
    ) -> Result<VariantsOutcome, MediaJobError> {
        let (Some(storage), Some(transcoder)) = (&self.0.storage, &self.0.transcoder) else {
            return Ok(VariantsOutcome::Skipped);
        };
        // Counted before the work, so a run that takes the process down counts too.
        let row: Option<(String, String, String)> = sqlx::query_as(
            "UPDATE media.media
                SET variants_tries = variants_tries + 1, variants_checked_at = now()
              WHERE id = $1 AND status = 'ready' AND visibility = 'public'
                AND variants_state IS NULL
             RETURNING purpose, content_type, object_key",
        )
        .bind(id)
        .fetch_optional(self.db().pool())
        .await?;
        let Some((purpose, content_type, key)) = row else {
            return self.nothing_to_make(id).await;
        };
        let purpose = P::parse(&purpose).ok_or_else(|| MediaJobError("unknown purpose".into()))?;
        if !eligible(purpose, &content_type) {
            self.set_state(id, "skipped").await?;
            return Ok(VariantsOutcome::Skipped);
        }
        let src = storage
            .store
            .get(Visibility::Public, &key, purpose.rules().max_size)
            .await
            .map_err(|e| MediaJobError(e.to_string()))?;
        let Some(src) = src else {
            tracing::warn!(media_id = %id, "image variants: original is missing in storage");
            self.set_state(id, "failed").await?;
            return Ok(VariantsOutcome::Gone);
        };
        let tc = transcoder.clone();
        let widths = purpose.widths();
        let result = tokio::task::spawn_blocking(move || {
            // Held by the encode itself, which goes on when this job is aborted.
            let _slot = slot;
            tc.transcode(&src, &content_type, widths)
        })
        .await
        .map_err(|e| MediaJobError(format!("transcode task: {e}")))?;
        match result {
            Ok(t) => self.store_renditions(storage, id, &key, t).await,
            Err(
                e @ (TranscodeError::Undecodable
                | TranscodeError::TooLarge
                | TranscodeError::Encode),
            ) => {
                tracing::warn!(media_id = %id, reason = ?e, "image variants: file not transcodable");
                self.set_state(id, "failed").await?;
                Ok(VariantsOutcome::Failed)
            }
            Err(TranscodeError::Unsupported) => {
                self.drop_renditions(storage, id).await?;
                Ok(VariantsOutcome::Skipped)
            }
        }
    }

    /// The outcome for a row that is not waiting for renditions.
    async fn nothing_to_make(&self, id: Uuid) -> Result<VariantsOutcome, MediaJobError> {
        // An earlier run of this job may have written files after the purge.
        self.reopen_purge(id).await?;
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM media.media
              WHERE id = $1 AND status = 'ready' AND visibility = 'public')",
        )
        .bind(id)
        .fetch_one(self.db().pool())
        .await?;
        Ok(if live {
            VariantsOutcome::Skipped
        } else {
            VariantsOutcome::Gone
        })
    }

    /// Writes the renditions to storage, then lists them on the row and removes those of an
    /// earlier run that were not made again.
    async fn store_renditions(
        &self,
        storage: &Storage,
        id: Uuid,
        key: &str,
        made: Transcoded,
    ) -> Result<VariantsOutcome, MediaJobError> {
        // Every rendition is kept, also one larger than the original: each format must offer the
        // same widths, or a browser without one format picks from a shorter srcset (policy v2).
        let files: Vec<(String, EncodedVariant)> = made
            .variants
            .into_iter()
            .map(|v| (variant_key(key, v.width, v.format), v))
            .collect();
        // Recorded before the first write: the purge must find them if this run stops half-way.
        let recorded = sqlx::query(
            "UPDATE media.media
                SET rendition_keys = ARRAY(
                    SELECT unnest(rendition_keys) UNION SELECT unnest($2::text[]))
              WHERE id = $1 AND status = 'ready'",
        )
        .bind(id)
        .bind(files.iter().map(|f| f.0.as_str()).collect::<Vec<_>>())
        .execute(self.db().pool())
        .await?;
        if recorded.rows_affected() == 0 {
            return Ok(VariantsOutcome::Gone);
        }
        let mut stored: Vec<(String, VariantFormat, u32, u32, i64)> = Vec::new();
        for (vkey, v) in files {
            let len = i64::try_from(v.bytes.len()).unwrap_or(i64::MAX);
            if let Err(e) = storage
                .store
                .put(Visibility::Public, &vkey, v.format.content_type(), v.bytes)
                .await
            {
                self.reopen_purge(id).await?;
                return Err(MediaJobError(e.to_string()));
            }
            stored.push((vkey, v.format, v.width, v.height, len));
        }

        let mut tx = self.db().pool().begin().await?;
        let row: Option<(String, Vec<String>, Vec<String>, bool)> = sqlx::query_as(
            "SELECT status, COALESCE(rendition_keys, '{}'), COALESCE(removing_keys, '{}'),
                    COALESCE(removing_since > now() - interval '1 hour', false)
               FROM media.media WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((_, recorded, removing, under_way)) = row.filter(|(status, ..)| status == "ready")
        else {
            // Deleted while we worked: the purge job may already have run, so remove our files.
            tx.commit().await?;
            let keys: Vec<String> = stored.into_iter().map(|s| s.0).collect();
            if delete_renditions(storage, &keys).await.len() < keys.len() {
                // A purge that is running now would close the row again; the retry reopens it then.
                self.reopen_purge(id).await?;
                return Err(MediaJobError("renditions of a deleted file remain".into()));
            }
            return Ok(VariantsOutcome::Gone);
        };
        let listed: Vec<String> =
            sqlx::query_scalar("SELECT object_key FROM media.variants WHERE media_id = $1")
                .bind(id)
                .fetch_all(&mut *tx)
                .await?;
        let known: BTreeSet<String> = listed.into_iter().chain(recorded).collect();
        if stored.iter().any(|s| !known.contains(&s.0)) {
            // A run with other widths ended meanwhile and removed files of this one.
            self.start_over(&mut tx, id, &stored).await?;
            tx.commit().await?;
            return Err(MediaJobError("renditions removed by another run".into()));
        }
        sqlx::query("DELETE FROM media.variants WHERE media_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // With what an earlier removal left behind.
        let mut stale = known;
        stale.extend(removing.iter().cloned());
        for (vkey, ..) in &stored {
            stale.remove(vkey);
        }
        let stale: Vec<String> = stale.into_iter().collect();
        // A file of ours that another run is removing right now may go after all: it stays marked, so
        // that the end of the removal, or the sweep when there is none, makes it again.
        let mut leaving = stale.clone();
        if under_way {
            let ours = |k: &String| stored.iter().any(|s| s.0 == *k);
            leaving.extend(removing.into_iter().filter(ours));
        }
        let int = |n: u32| i32::try_from(n).unwrap_or(i32::MAX);
        sqlx::query(
            "INSERT INTO media.variants (media_id, format, width, height, object_key, size)
             SELECT $1, * FROM unnest($2::text[], $3::int4[], $4::int4[], $5::text[], $6::int8[])",
        )
        .bind(id)
        .bind(stored.iter().map(|v| v.1.as_str()).collect::<Vec<_>>())
        .bind(stored.iter().map(|v| int(v.2)).collect::<Vec<_>>())
        .bind(stored.iter().map(|v| int(v.3)).collect::<Vec<_>>())
        .bind(stored.iter().map(|v| v.0.as_str()).collect::<Vec<_>>())
        .bind(stored.iter().map(|v| v.4).collect::<Vec<_>>())
        .execute(&mut *tx)
        .await?;
        let since: Option<DateTime<Utc>> = sqlx::query_scalar(
            "UPDATE media.media
                SET width = $2, height = $3, variants_state = 'done', variants_tries = 0,
                    rendition_keys = NULL, removing_keys = NULLIF($4::text[], '{}'),
                    removing_since = CASE WHEN $5 THEN now()
                                          WHEN $4 <> '{}' THEN removing_since END
              WHERE id = $1 RETURNING removing_since",
        )
        .bind(id)
        .bind(int(made.width))
        .bind(int(made.height))
        .bind(&leaving)
        .bind(!stale.is_empty())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if !stale.is_empty() {
            self.remove_stale(storage, id, &stale, since).await?;
        }
        Ok(VariantsOutcome::Done { kept: stored.len() })
    }

    /// Marks an image that gets no renditions, and takes away those of an earlier run (made before an
    /// animation was told apart).
    async fn drop_renditions(&self, storage: &Storage, id: Uuid) -> Result<(), MediaJobError> {
        let mut tx = self.db().pool().begin().await?;
        let removing: Option<Vec<String>> = sqlx::query_scalar(
            "SELECT COALESCE(removing_keys, '{}') FROM media.media WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let mut old: Vec<String> = sqlx::query_scalar(
            "DELETE FROM media.variants WHERE media_id = $1 RETURNING object_key",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        // With what an earlier removal left behind.
        old.extend(removing.unwrap_or_default());
        let since: Option<Option<DateTime<Utc>>> = sqlx::query_scalar(
            "UPDATE media.media
                SET variants_state = COALESCE(variants_state, 'skipped'), variants_tries = 0,
                    rendition_keys = NULLIF(ARRAY(
                        SELECT unnest(rendition_keys) EXCEPT SELECT unnest($2::text[])), '{}'),
                    removing_keys = NULLIF(ARRAY(
                        SELECT unnest(removing_keys) UNION SELECT unnest($2::text[])), '{}'),
                    removing_since = CASE WHEN $2 <> '{}' THEN now() END
              WHERE id = $1 RETURNING removing_since",
        )
        .bind(id)
        .bind(&old)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        if !old.is_empty() {
            self.remove_stale(storage, id, &old, since.flatten())
                .await?;
        }
        Ok(())
    }

    /// Removes rendition files that no run needs any more; the caller has moved them to `removing_keys`.
    /// No lock is held while storage answers, so another run of a rolling deploy, with other widths, may
    /// write one of these files again meanwhile. It has then recorded or listed the file, and whether it is
    /// still there is not known: the file is taken off both lists and stays in `removing_keys`. A run that
    /// is not finished finds its file no longer recorded and starts over; for one that is, a new job
    /// makes the renditions again. What cannot be removed stays for the next run or the purge.
    ///
    /// `since` is the `removing_since` this removal has set. It is cleared at the end, unless another
    /// removal has begun or a listed file is still in `removing_keys`, taken by an older removal or by a
    /// call whose answer was lost. After an hour, for these and for a run that died, the sweep has the
    /// renditions made again.
    async fn remove_stale(
        &self,
        storage: &Storage,
        id: Uuid,
        stale: &[String],
        since: Option<DateTime<Utc>>,
    ) -> Result<(), sqlx::Error> {
        let gone = delete_renditions(storage, stale).await;
        let mut tx = self.db().pool().begin().await?;
        let row: Option<(String, Vec<String>)> = sqlx::query_as(
            "SELECT status, COALESCE(rendition_keys, '{}') FROM media.media
              WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((status, recorded)) = row else {
            return Ok(());
        };
        let listed: Vec<String> = sqlx::query_scalar(
            "DELETE FROM media.variants WHERE media_id = $1 AND object_key = ANY($2)
             RETURNING object_key",
        )
        .bind(id)
        .bind(&gone)
        .fetch_all(&mut *tx)
        .await?;
        let redo = !listed.is_empty() && status == MediaStatus::Ready.as_str();
        let unsure: Vec<&str> = gone
            .iter()
            .filter(|k| recorded.contains(k) || listed.contains(k))
            .map(String::as_str)
            .collect();
        // One counted try, as for a rebuild: the usual dedupe key is taken.
        sqlx::query(
            "UPDATE media.media
                SET rendition_keys = NULLIF(ARRAY(
                        SELECT unnest(rendition_keys) EXCEPT SELECT unnest($2::text[])), '{}'),
                    removing_keys = NULLIF(ARRAY(
                        (SELECT unnest(removing_keys) EXCEPT SELECT unnest($2::text[]))
                        UNION SELECT unnest($3::text[])), '{}'),
                    removing_since = CASE WHEN removing_since IS DISTINCT FROM $5
                                            OR EXISTS (SELECT 1 FROM media.variants v
                                                        WHERE v.media_id = $1
                                                          AND v.object_key = ANY(removing_keys))
                                          THEN removing_since END,
                    variants_state = CASE WHEN $4 THEN NULL ELSE variants_state END,
                    variants_tries = CASE WHEN $4 THEN 1 ELSE variants_tries END,
                    variants_checked_at = CASE WHEN $4 THEN now() ELSE variants_checked_at END
              WHERE id = $1",
        )
        .bind(id)
        .bind(&gone)
        .bind(&unsure)
        .bind(redo)
        .bind(since)
        .execute(&mut *tx)
        .await?;
        if redo {
            enqueue_again(&mut tx, id, std::time::Duration::ZERO).await?;
        }
        tx.commit().await
    }

    /// Records the files of this run again, for the next run or the purge to remove, and lets the
    /// job's retry make all renditions anew.
    async fn start_over(
        &self,
        conn: &mut PgConnection,
        id: Uuid,
        stored: &[(String, VariantFormat, u32, u32, i64)],
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE media.media
                SET variants_state = NULL,
                    rendition_keys = ARRAY(
                        SELECT unnest(rendition_keys) UNION SELECT unnest($2::text[]))
              WHERE id = $1",
        )
        .bind(id)
        .bind(stored.iter().map(|s| s.0.as_str()).collect::<Vec<_>>())
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Makes a deleted row due for another purge when renditions may have been written after the
    /// last one. Does nothing to a live row.
    async fn reopen_purge(&self, id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE media.media SET purged_at = NULL, purge_due_at = now()
              WHERE id = $1 AND status = 'deleted'
                AND (rendition_keys IS NOT NULL OR removing_keys IS NOT NULL)",
        )
        .bind(id)
        .execute(self.db().pool())
        .await?;
        Ok(())
    }

    async fn set_state(&self, id: Uuid, state: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE media.media SET variants_state = $2, variants_tries = 0
              WHERE id = $1 AND variants_state IS NULL",
        )
        .bind(id)
        .bind(state)
        .execute(self.db().pool())
        .await?;
        Ok(())
    }

    /// [`VARIANTS_SWEEP_JOB`]: queues the job for up to 25 ready public images without a result
    /// (older than two minutes, so the upload's own job goes first), the longest unattended
    /// first. An image is looked at once an hour, and given up after 25 runs without a result;
    /// the rebuild endpoint starts it over. A no-op without storage or a transcoder. Returns how
    /// many were queued.
    pub async fn variants_sweep(&self) -> Result<u64, MediaJobError> {
        if !self.variants_enabled() {
            return Ok(0);
        }
        let mut tx = self.db().pool().begin().await?;
        // A removal whose run died: a listed file may be gone, and others may remain. As if looked at
        // long ago, so that the query below finds them, and as tried, so that the job gets a new key.
        sqlx::query(
            "UPDATE media.media
                SET variants_state = NULL, variants_tries = GREATEST(variants_tries, 1),
                    variants_checked_at = now() - interval '61 minutes', removing_since = NULL
              WHERE id = ANY (ARRAY(
                    SELECT id FROM media.media
                     WHERE removing_since < now() - interval '1 hour'
                       AND status = 'ready' AND visibility = 'public' AND variants_state IS NOT NULL
                     ORDER BY removing_since LIMIT $1 FOR UPDATE SKIP LOCKED))",
        )
        .bind(SWEEP_LOOK)
        .execute(&mut *tx)
        .await?;
        let rows: Vec<(Uuid, String, String, i32)> = sqlx::query_as(
            "SELECT id, purpose, content_type, variants_tries FROM media.media
              WHERE status = 'ready' AND visibility = 'public' AND variants_state IS NULL
                AND COALESCE(variants_checked_at, ready_at) < now() - interval '2 minutes'
                AND (variants_checked_at IS NULL
                     OR variants_checked_at < now() - interval '1 hour')
              ORDER BY COALESCE(variants_checked_at, ready_at)
              LIMIT $1 FOR UPDATE SKIP LOCKED",
        )
        .bind(SWEEP_LOOK)
        .fetch_all(&mut *tx)
        .await?;
        let mut queued = 0;
        let mut seen: Vec<Uuid> = Vec::new();
        let mut states: Vec<Option<&str>> = Vec::new();
        let mut blocked: Vec<bool> = Vec::new();
        for (id, purpose, ct, tries) in rows {
            if queued == SWEEP_BATCH {
                break;
            }
            let mut fresh_next = false;
            let state = match P::parse(&purpose) {
                // Perhaps from a newer version of the app that runs beside this one: not ours to settle.
                None => None,
                Some(p) if !eligible(p, &ct) => Some("skipped"),
                Some(_) if tries >= MAX_TRIES => {
                    tracing::warn!(media_id = %id, tries, "image variants: given up");
                    Some("failed")
                }
                Some(p) => {
                    // A job that already ran keeps its key while it is dead or not archived.
                    let nonce = (tries > 0).then(|| Utc::now().timestamp_micros());
                    // Counts only jobs really added; one already waiting for this image is not.
                    // Its key may also belong to a dead job: the next look uses a fresh one.
                    if enqueue(&mut tx, id, p, nonce).await? {
                        queued += 1;
                    } else {
                        fresh_next = true;
                    }
                    None
                }
            };
            seen.push(id);
            states.push(state);
            blocked.push(fresh_next);
        }
        sqlx::query(
            "UPDATE media.media m
                SET variants_state = s.state, variants_checked_at = now(),
                    variants_tries = CASE WHEN s.blocked THEN GREATEST(m.variants_tries, 1)
                                          ELSE m.variants_tries END
               FROM unnest($1::uuid[], $2::text[], $3::bool[]) AS s (id, state, blocked)
              WHERE m.id = s.id",
        )
        .bind(&seen)
        .bind(&states)
        .bind(&blocked)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(queued as u64)
    }
}

/// Removes rendition files and returns the keys that are gone. Stops at the first failure: every
/// call may wait for its timeout.
async fn delete_renditions(storage: &Storage, keys: &[String]) -> Vec<String> {
    let mut gone = Vec::new();
    for key in keys {
        match storage.store.delete(Visibility::Public, key).await {
            Ok(()) => gone.push(key.clone()),
            Err(e) => {
                tracing::warn!(error = %e, "image variants: rendition not removed");
                break;
            }
        }
    }
    gone
}

/// `GET /public/media/{id}`: a public site image with its renditions, no sign-in. Anything
/// else (private, avatar, unfinished, deleted, unknown) is 404.
pub(crate) async fn public_get<S, P>(
    State(state): State<S>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError>
where
    P: MediaPurpose,
    Media<P>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let media = Media::<P>::from_ref(&state);
    let storage = media.storage()?;
    let mut conn = media.db().pool().acquire().await.map_err(db_err)?;
    let row: Row = fetch(&mut conn, id)
        .await
        .map_err(db_err)?
        .filter(|r| {
            r.status == MediaStatus::Ready.as_str()
                && r.visibility == Visibility::Public.as_str()
                && P::parse(&r.purpose).is_some_and(P::is_site_asset)
        })
        .ok_or_else(ApiError::not_found)?;
    let variants = load(&mut conn, &storage.config, &[id])
        .await
        .map_err(db_err)?
        .remove(&id)
        .unwrap_or_default();
    let body = PublicMediaView {
        id,
        url: storage.config.public_url(&row.object_key),
        content_type: row.content_type.clone(),
        width: row.width.and_then(|w| u32::try_from(w).ok()),
        height: row.height.and_then(|h| u32::try_from(h).ok()),
        variants,
    };
    cached_json(&headers, &body)
}

fn cached_json<T: serde::Serialize>(headers: &HeaderMap, body: &T) -> Result<Response, ApiError> {
    let bytes = serde_json::to_vec(body).map_err(|e| {
        tracing::error!(error = %e, "media response serialization");
        ApiError::internal()
    })?;
    let digest = Sha256::digest(&bytes);
    let tag = format!(
        "\"{}\"",
        digest[..12]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let matches = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim() == "*"
                || v.split(',')
                    .any(|t| t.trim().trim_start_matches("W/") == tag)
        });
    let mut resp = if matches {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let mut r = (StatusCode::OK, bytes).into_response();
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        r
    };
    if let Ok(v) = HeaderValue::from_str(&tag) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(PUBLIC_CACHE),
    );
    Ok(resp)
}

/// `POST /admin/media/{id}/variants`: forgets what was made and queues a rebuild. For images
/// from before the feature, and after a change of encoder settings.
pub(crate) async fn rebuild<S, P>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<VariantsQueued>), ApiError>
where
    P: MediaPurpose,
    Media<P>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let media = Media::<P>::from_ref(&state);
    let actor = caller.user()?;
    media.storage()?;
    let mut tx = media.db().pool().begin().await.map_err(db_err)?;
    let row = fetch(&mut tx, id)
        .await
        .map_err(db_err)?
        .filter(|r| r.status == MediaStatus::Ready.as_str())
        .ok_or_else(ApiError::not_found)?;
    let ok = media.0.transcoder.is_some()
        && row.visibility == Visibility::Public.as_str()
        && P::parse(&row.purpose).is_some_and(|p| eligible(p, &row.content_type));
    if !ok {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "media_variants_unavailable",
            "media_variants_unavailable",
        ));
    }
    // One counted try: the usual dedupe key is taken, so the sweep must use a fresh one.
    sqlx::query(
        "UPDATE media.media
            SET variants_state = NULL, variants_tries = 1, variants_checked_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    let purpose = P::parse(&row.purpose).ok_or_else(ApiError::not_found)?;
    enqueue(&mut tx, id, purpose, Some(Utc::now().timestamp_micros()))
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    tracing::info!(media_id = %id, actor = %actor, "image variants rebuild queued");
    Ok((StatusCode::ACCEPTED, Json(VariantsQueued { queued: true })))
}

#[cfg(test)]
mod widths_tests {
    use super::*;
    use crate::toy::Toy;

    /// The key format is shared with jobs already queued: it changes only with the widths or a new
    /// [`RENDITION_POLICY`].
    #[test]
    fn the_dedupe_key_names_the_purposes_widths() {
        let id = Uuid::nil();
        assert_eq!(
            dedupe_key(id, Toy::Logo),
            format!("media.variants:{id}:w128-256-512-1024:v4")
        );
        assert_eq!(
            dedupe_key(id, Toy::Banner),
            format!("media.variants:{id}:w480-960-1600:v4")
        );
    }

    #[test]
    fn only_decodable_site_images_get_renditions() {
        assert!(eligible(Toy::Logo, "image/png"));
        assert!(!eligible(Toy::Logo, "application/pdf"));
        assert!(!eligible(Toy::Clip, "video/mp4"));
        assert!(!eligible(Toy::Passport, "image/png"));
    }
}
