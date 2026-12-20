//! AVIF and WebP renditions of public images (SEO-14, decisions §83).
//!
//! * `POST /media/{id}/complete` queues [`VARIANTS_JOB`] for a ready, public, decodable image of
//!   a site purpose (`MediaPurpose::is_site_asset`). A sweep ([`VARIANTS_SWEEP_JOB`]) queues the same for
//!   uploads that were never looked at (images from before this feature, a lost job).
//! * The job reads the original from storage, decodes it (limits first), encodes AVIF and
//!   WebP at a few widths on a blocking thread and writes the renditions next to the original
//!   (`<key without extension>_<width>w.<format>`). **A rendition that is not smaller than the
//!   original file is dropped**, so the original stays the answer where nothing is gained.
//! * Renditions are listed on `MediaView.variants` and on the public
//!   `GET /api/v1/public/media/{id}`. The original is never changed or removed by this job.
//! * Off unless the module has storage **and** a transcoder ([`Media::with_transcoder`]).

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRef, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use kit_db::Uuid;
use kit_http::ApiError;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

use crate::Media;
use crate::config::MediaConfig;
use crate::core::{MediaJobError, Row, fetch};
use crate::model::{MediaStatus, MediaVariant, PublicMediaView, VariantsQueued};
use crate::purpose::{MediaPurpose, Visibility};
use crate::transcode::{ImageTranscoder, TranscodeError, VariantFormat, can_decode};
use crate::util::{Caller, db_err, parse_id};

/// Job kind: make the renditions of one upload. Payload `{media_id}`.
pub const VARIANTS_JOB: &str = "media.variants";
/// Scheduled job kind: queue [`VARIANTS_JOB`] for uploads nobody looked at yet.
pub const VARIANTS_SWEEP_JOB: &str = "media.variants_sweep";

/// Uploads one sweep queues.
const SWEEP_BATCH: i64 = 25;
/// One image encode at a time per process: an AVIF encode holds a full core for ~15 s
/// (staging, 2400 px), and the job worker runs several jobs at once, so a sweep over many
/// images would otherwise take every core from the API.
static ENCODE_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
/// Same short shared caching as the CMS public answers.
const PUBLIC_CACHE: &str = "public, max-age=60, stale-while-revalidate=300";

/// What the job did with an upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariantsOutcome {
    /// Renditions stored (`kept` may be 0: none was smaller than the original).
    Done { kept: usize },
    /// Nothing to do: no transcoder, not a public ready image of a site purpose, already done.
    Skipped,
    /// The file is gone (deleted meanwhile, or missing in storage).
    Gone,
    /// The bytes are not a decodable image, or too large to decode.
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
/// The dedupe key names the rendition widths (decisions §124): kit-jobs keeps a finished job's
/// key until retention archives it, so a key without them would block re-queuing an image whose
/// widths changed (§122). `nonce` makes a repeated request a new job instead.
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

/// Version of the rules that decide which renditions are made. Part of the dedupe key: bump it
/// whenever the output changes, and ship a migration that clears `variants_state` of the images
/// to redo (a finished job keeps its key until retention, so the old key would block them).
///
/// * v1 (no suffix): a rendition not smaller than the original was dropped, per format.
/// * v2: every rendition is kept, so both formats have the same widths.
pub const RENDITION_POLICY: &str = "v2";

/// `media.variants:<id>:w128-256-512-1024:v2`: one job per image, set of widths and rendition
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
    /// Storage and database errors are retried by the worker; an undecodable file is final.
    pub async fn make_variants(&self, id: Uuid) -> Result<VariantsOutcome, MediaJobError> {
        let (Some(storage), Some(transcoder)) = (&self.0.storage, &self.0.transcoder) else {
            return Ok(VariantsOutcome::Skipped);
        };
        let row: Option<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT purpose, content_type, object_key, variants_state FROM media.media
              WHERE id = $1 AND status = 'ready' AND visibility = 'public'",
        )
        .bind(id)
        .fetch_optional(self.db().pool())
        .await?;
        let Some((purpose, content_type, key, state)) = row else {
            return Ok(VariantsOutcome::Gone);
        };
        if state.is_some() {
            return Ok(VariantsOutcome::Skipped);
        }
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
            return Ok(VariantsOutcome::Gone);
        };
        let tc = transcoder.clone();
        let ct = content_type.clone();
        let slot = ENCODE_SLOT
            .acquire()
            .await
            .map_err(|e| MediaJobError(format!("encode slot: {e}")))?;
        let widths = purpose.widths();
        let result = tokio::task::spawn_blocking(move || tc.transcode(&src, &ct, widths))
            .await
            .map_err(|e| MediaJobError(format!("transcode task: {e}")));
        drop(slot);
        let result = result?;
        let transcoded = match result {
            Ok(t) => t,
            Err(e @ (TranscodeError::Undecodable | TranscodeError::TooLarge)) => {
                tracing::warn!(media_id = %id, reason = ?e, "image variants: file not transcodable");
                self.set_state(id, "failed").await?;
                return Ok(VariantsOutcome::Failed);
            }
            Err(TranscodeError::Unsupported) => {
                self.set_state(id, "skipped").await?;
                return Ok(VariantsOutcome::Skipped);
            }
        };
        // Every rendition is kept, also one larger than the original: each format must offer the
        // same widths, or a browser without one format picks from a shorter srcset (policy v2).
        let mut stored: Vec<(String, VariantFormat, u32, u32, i64)> = Vec::new();
        for v in transcoded.variants {
            let vkey = variant_key(&key, v.width, v.format);
            let len = i64::try_from(v.bytes.len()).unwrap_or(i64::MAX);
            storage
                .store
                .put(Visibility::Public, &vkey, v.format.content_type(), v.bytes)
                .await
                .map_err(|e| MediaJobError(e.to_string()))?;
            stored.push((vkey, v.format, v.width, v.height, len));
        }

        let mut tx = self.db().pool().begin().await?;
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM media.media WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        if status.as_deref() != Some("ready") {
            // Deleted while we worked: the purge job may already have run, so remove our files.
            tx.commit().await?;
            for (vkey, ..) in &stored {
                let _ = storage.store.delete(Visibility::Public, vkey).await;
            }
            return Ok(VariantsOutcome::Gone);
        }
        let old: Vec<String> = sqlx::query_scalar(
            "DELETE FROM media.variants WHERE media_id = $1 RETURNING object_key",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        for (vkey, format, width, height, len) in &stored {
            sqlx::query(
                "INSERT INTO media.variants (media_id, format, width, height, object_key, size)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(id)
            .bind(format.as_str())
            .bind(i32::try_from(*width).unwrap_or(i32::MAX))
            .bind(i32::try_from(*height).unwrap_or(i32::MAX))
            .bind(vkey)
            .bind(len)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE media.media SET width = $2, height = $3, variants_state = 'done' WHERE id = $1",
        )
        .bind(id)
        .bind(i32::try_from(transcoded.width).unwrap_or(i32::MAX))
        .bind(i32::try_from(transcoded.height).unwrap_or(i32::MAX))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        // Renditions of an earlier run that this run did not make again.
        for vkey in old.iter().filter(|o| !stored.iter().any(|(k, ..)| k == *o)) {
            let _ = storage.store.delete(Visibility::Public, vkey).await;
        }
        Ok(VariantsOutcome::Done { kept: stored.len() })
    }

    async fn set_state(&self, id: Uuid, state: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE media.media SET variants_state = $2 WHERE id = $1 AND variants_state IS NULL",
        )
        .bind(id)
        .bind(state)
        .execute(self.db().pool())
        .await?;
        Ok(())
    }

    /// [`VARIANTS_SWEEP_JOB`]: queues the job for up to 25 ready public images that were never
    /// looked at (older than two minutes, so the upload's own job goes first). A no-op without
    /// storage or a transcoder. Returns how many were queued.
    pub async fn variants_sweep(&self) -> Result<u64, MediaJobError> {
        if !self.variants_enabled() {
            return Ok(0);
        }
        let mut tx = self.db().pool().begin().await?;
        let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
            "SELECT id, purpose, content_type FROM media.media
              WHERE status = 'ready' AND visibility = 'public' AND variants_state IS NULL
                AND ready_at < now() - interval '2 minutes'
              ORDER BY ready_at LIMIT $1 FOR UPDATE SKIP LOCKED",
        )
        .bind(SWEEP_BATCH * 4)
        .fetch_all(&mut *tx)
        .await?;
        let mut queued = 0u64;
        for (id, purpose, ct) in rows {
            if queued >= SWEEP_BATCH.unsigned_abs() {
                break;
            }
            if let Some(p) = P::parse(&purpose).filter(|p| eligible(*p, &ct)) {
                // Counts only jobs really added; one already waiting for this image is not.
                if enqueue(&mut tx, id, p, None).await? {
                    queued += 1;
                }
            } else {
                // Never will be: mark it so the sweep does not read it again.
                sqlx::query("UPDATE media.media SET variants_state = 'skipped' WHERE id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(queued)
    }
}

/// `GET /public/media/{id}`: a public site image with its renditions, no sign-in. Anything
/// else (private, avatar, unfinished, deleted, unknown) is 404.
pub(crate) async fn public_get<S, P>(
    State(state): State<S>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError>
where
    P: MediaPurpose,
    Media<P>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let media = Media::<P>::from_ref(&state);
    let id = parse_id(&id)?;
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
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<VariantsQueued>), ApiError>
where
    P: MediaPurpose,
    Media<P>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let media = Media::<P>::from_ref(&state);
    let actor = caller.user()?;
    let id = parse_id(&id)?;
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
    sqlx::query("UPDATE media.media SET variants_state = NULL WHERE id = $1")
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
            format!("media.variants:{id}:w128-256-512-1024:v2")
        );
        assert_eq!(
            dedupe_key(id, Toy::Banner),
            format!("media.variants:{id}:w480-960-1600:v2")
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
