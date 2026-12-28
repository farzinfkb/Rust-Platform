//! Customer endpoints: request an upload, confirm it, read a file.

use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{FromRef, State},
    response::Response,
};
use chrono::{DateTime, Duration, Utc};
use kit_api::Caller;
use kit_db::Uuid;
use kit_db::new_id;
use kit_http::{ApiError, JsonBody, Path, created};

use crate::core::{DOWNLOAD_TTL_SECS, Row, fetch, retire};
use crate::model::{MediaStatus, MediaView, UploadRequest, UploadTicket};
use crate::purpose::{MediaPurpose, Visibility, normalize_mime};
use crate::store::ObjectHead;
use crate::util::{
    MAX_FILENAME_CHARS, clean_filename, db_err, forbidden, port_err, storage_err, unprocessable,
};
use crate::{Media, core};

/// Presigned upload validity.
pub(crate) const UPLOAD_TTL_SECS: i64 = 600;
/// Upload slots one user may request per hour (all purposes).
pub(crate) const UPLOADS_PER_HOUR: i64 = 60;

pub(crate) async fn create<S, P>(
    State(state): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<UploadRequest<P>>,
) -> Result<Response, ApiError>
where
    P: MediaPurpose,
    Media<P>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let media = Media::<P>::from_ref(&state);
    let user = caller.user()?;
    let storage = media.storage()?;
    let rules = body.purpose.rules();
    if let Some(perm) = rules.upload_perm
        && !caller.has(perm)
    {
        return Err(forbidden());
    }

    let mut e = ApiError::validation();
    let mut bad = false;
    let filename = clean_filename(&body.filename);
    match filename.chars().count() {
        0 => {
            e = e.field("filename", "field_required");
            bad = true;
        }
        n if n > MAX_FILENAME_CHARS => {
            e = e.field("filename", "field_too_long");
            bad = true;
        }
        _ => {}
    }
    let mime = normalize_mime(&body.content_type);
    let ext = rules.extension(&mime);
    if ext.is_none() {
        e = e.field("content_type", "media_type_not_allowed");
        bad = true;
    }
    if body.size <= 0 {
        e = e.field("size", "field_invalid");
        bad = true;
    } else if body.size.unsigned_abs() > rules.max_size {
        e = e.field("size", "media_too_large");
        bad = true;
    }
    let ext = match ext {
        Some(ext) if !bad => ext,
        _ => return Err(e),
    };

    let id = new_id();
    let now = Utc::now();
    let key = format!(
        "{}/{}/{id}.{ext}",
        body.purpose.as_str(),
        now.format("%Y/%m")
    );
    let expires_at = now + Duration::seconds(UPLOAD_TTL_SECS);

    let mut tx = media.db().pool().begin().await.map_err(db_err)?;
    // Serializes one user's slot requests so the hourly count cannot be raced past.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 62))")
        .bind(user.to_string())
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    let (recent, oldest): (i64, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT count(*), min(created_at) FROM media.media
          WHERE owner_id = $1 AND backend = 'object' AND created_at > now() - interval '1 hour'",
    )
    .bind(user)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    if recent >= UPLOADS_PER_HOUR {
        let wait = oldest.map_or(3600, |t| {
            (t + Duration::hours(1) - now).num_seconds().max(1)
        });
        return Err(ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many uploads; try again later.",
        )
        .retry_after(u64::try_from(wait).unwrap_or(3600)));
    }
    sqlx::query(
        "INSERT INTO media.media
             (id, owner_id, purpose, visibility, object_key, content_type, filename, size, upload_expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(id)
    .bind(user)
    .bind(body.purpose.as_str())
    .bind(rules.visibility.as_str())
    .bind(&key)
    .bind(&mime)
    .bind(&filename)
    .bind(body.size)
    .bind(expires_at)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;

    let size = body.size.to_string();
    let mut signed = vec![("content-type", mime.as_str()), ("content-length", &size)];
    let mut send = BTreeMap::from([("Content-Type".to_owned(), mime.clone())]);
    if storage.config.conditional_put {
        signed.push(("if-none-match", "*"));
        send.insert("If-None-Match".to_owned(), "*".to_owned());
    }
    let url = storage.config.presign(
        false,
        "PUT",
        rules.visibility,
        &key,
        &signed,
        u32::try_from(UPLOAD_TTL_SECS).unwrap_or(600),
    );
    Ok(created(
        &format!("/api/v1/media/{id}"),
        UploadTicket {
            id,
            status: MediaStatus::Pending,
            method: "PUT".into(),
            url,
            headers: send,
            expires_at,
        },
    ))
}

/// The uploader confirms; the server checks what storage actually holds.
pub(crate) async fn complete<S, P>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<MediaView<P>>, ApiError>
where
    P: MediaPurpose,
    Media<P>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let media = Media::<P>::from_ref(&state);
    let user = caller.user()?;
    let storage = media.storage()?;
    // No connection is held while storage answers: a slow store would drain the pool.
    let row = fetch_pooled(&media, id)
        .await?
        .filter(|r| r.owner_id == user)
        // A file that the server is still receiving is not for the client to complete.
        .filter(|r| !r.in_file_store() || r.status == MediaStatus::Ready.as_str())
        .ok_or_else(ApiError::not_found)?;
    if row.status()? == MediaStatus::Ready {
        let mut view = public_or_none_view(&media, &row)?;
        if row.visibility()? == Visibility::Public {
            let mut conn = media.db().pool().acquire().await.map_err(db_err)?;
            view.variants = crate::variants::load(&mut conn, &storage.config, &[id])
                .await
                .map_err(db_err)?
                .remove(&id)
                .unwrap_or_default();
        }
        return Ok(Json(view));
    }
    let visibility = row.visibility()?;
    let head = storage
        .store
        .head(visibility, &row.object_key)
        .await
        .map_err(storage_err)?
        .ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::CONFLICT,
                "media_not_uploaded",
                "media_not_uploaded",
            )
        })?;
    let wrong = match mismatch(&row, &head) {
        Some(code) => Some(code),
        // The type above is only what the uploader claimed: look at the content too.
        None => storage
            .store
            .first_bytes(visibility, &row.object_key, SNIFF_BYTES)
            .await
            .map_err(storage_err)?
            .filter(|b| !content_fits(&row.content_type, b))
            .map(|_| "media_type_mismatch"),
    };
    if let Some(code) = wrong {
        // Whatever is in storage is not what was announced: remove it, free the slot. Not a file that
        // a `complete` at the same time has accepted: a record may point at it by now.
        let mut tx = media.db().pool().begin().await.map_err(db_err)?;
        let pending: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM media.media WHERE id = $1 AND status = 'pending' FOR UPDATE)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        if pending {
            retire(&mut tx, id, Some(user)).await.map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        return Err(unprocessable(code));
    }
    let mut tx = media.db().pool().begin().await.map_err(db_err)?;
    let updated: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE media.media SET status = 'ready', ready_at = now()
          WHERE id = $1 AND status = 'pending' RETURNING {}",
        core::COLS
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    // A public image of a site purpose gets AVIF/WebP renditions from a job.
    if let Some(r) = &updated
        && media.variants_enabled()
        && let Ok(p) = r.purpose::<P>()
        && crate::variants::eligible(p, &r.content_type)
    {
        crate::variants::enqueue(&mut tx, id, p, None)
            .await
            .map_err(db_err)?;
    }
    tx.commit().await.map_err(db_err)?;
    // Lost a race with a concurrent complete or delete: show the current state.
    let row = match updated {
        Some(r) => r,
        None => fetch_pooled(&media, id)
            .await?
            .ok_or_else(ApiError::not_found)?,
    };
    Ok(Json(public_or_none_view(&media, &row)?))
}

/// [`fetch`] on a connection that is back in the pool afterwards.
async fn fetch_pooled<P: MediaPurpose>(
    media: &Media<P>,
    id: kit_db::Uuid,
) -> Result<Option<Row>, ApiError> {
    let mut conn = media.db().pool().acquire().await.map_err(db_err)?;
    fetch(&mut conn, id).await.map_err(db_err)
}

/// `media_size_mismatch` / `media_type_mismatch` when the stored object is not the announced one.
fn mismatch(row: &Row, head: &ObjectHead) -> Option<&'static str> {
    if i64::try_from(head.size).ok() != Some(row.size) {
        return Some("media_size_mismatch");
    }
    let stored = head.content_type.as_deref().map(normalize_mime);
    if stored.as_deref() != Some(row.content_type.as_str()) {
        return Some("media_type_mismatch");
    }
    None
}

/// How much of an upload [`content_fits`] looks at (a PDF header may follow some leading bytes).
pub(crate) const SNIFF_BYTES: usize = 1024;

/// Whether an object's first bytes can be of the announced type. An image may be any raster format
/// (browsers name the type after the file extension, and a renamed JPEG is harmless), a PDF must
/// be a PDF; other types have no signature to check.
pub(crate) fn content_fits(content_type: &str, bytes: &[u8]) -> bool {
    if content_type.starts_with("image/") {
        return bytes.starts_with(b"\x89PNG\r\n\x1a\n")
            || bytes.starts_with(b"\xff\xd8\xff")
            || bytes.starts_with(b"GIF8")
            || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
            || is_iso_image(bytes)
            || bytes.starts_with(b"BM")
            // ICO (favicons).
            || bytes.starts_with(b"\0\0\x01\0")
            || bytes.starts_with(b"II*\0")
            || bytes.starts_with(b"MM\0*");
    }
    if content_type == "application/pdf" {
        return bytes.windows(5).any(|w| w == b"%PDF-");
    }
    true
}

/// Brands of still images and image sequences in the ISO media family (AVIF, HEIC, HEIF).
const ISO_IMAGE_BRANDS: [&[u8]; 14] = [
    b"avif", b"avis", b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs",
    b"mif1", b"mif2", b"msf1", b"miaf",
];

/// Whether an ISO media file says that it is an image, as its main brand or among the compatible ones.
/// MP4 and MOV start with the same `ftyp` box and name other brands.
fn is_iso_image(bytes: &[u8]) -> bool {
    let Some((head, brands)) = bytes.split_at_checked(8) else {
        return false;
    };
    let (size, kind) = head.split_at(4);
    if kind != b"ftyp" {
        return false;
    }
    let size = size.iter().fold(0, |n, b| n << 8 | usize::from(*b));
    // The box: main brand, a version number, compatible brands.
    brands[..brands.len().min(size.saturating_sub(8))]
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .any(|(i, b)| i != 1 && ISO_IMAGE_BRANDS.contains(&b.as_slice()))
}

/// The view of the uploader's own row right after upload: the permanent URL of a ready public
/// object, no URL otherwise (private files are fetched through `GET /media/{id}`).
fn public_or_none_view<P: MediaPurpose>(
    media: &Media<P>,
    row: &Row,
) -> Result<MediaView<P>, ApiError> {
    let url = match (row.visibility()?, row.status()?, media.storage()) {
        (Visibility::Public, MediaStatus::Ready, Ok(s)) => {
            Some(s.config.public_url(&row.object_key))
        }
        _ => None,
    };
    row.view(url, None)
}

pub(crate) async fn get_one<S, P>(
    State(state): State<S>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<MediaView<P>>, ApiError>
where
    P: MediaPurpose,
    Media<P>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let media = Media::<P>::from_ref(&state);
    let user = caller.user()?;
    media.any_store()?;
    let mut conn = media.db().pool().acquire().await.map_err(db_err)?;
    let row = fetch(&mut conn, id)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    let purpose: P = row.purpose()?;
    let owner = row.owner_id == user;
    let ready = row.status()? == MediaStatus::Ready;
    match row.visibility()? {
        Visibility::Public => {
            let storage = media.storage()?;
            // An unfinished upload is the uploader's business (and the library's).
            if !ready && !owner && !caller.has("media.manage") {
                return Err(ApiError::not_found());
            }
            let url = ready.then(|| storage.config.public_url(&row.object_key));
            let mut view = row.view(url, None)?;
            // Everybody may see the file; who uploaded it, and under which name, is not theirs to know.
            if !owner && !caller.has("media.manage") {
                view.filename = String::new();
                view.owner_id = Uuid::nil();
            }
            if ready {
                view.variants = crate::variants::load(&mut conn, &storage.config, &[id])
                    .await
                    .map_err(db_err)?
                    .remove(&id)
                    .unwrap_or_default();
            }
            Ok(Json(view))
        }
        Visibility::Private => {
            let mut allowed = owner
                || purpose
                    .rules()
                    .view_perm
                    .is_some_and(|perm| caller.has(perm));
            if !allowed && ready {
                for port in media.access_ports(purpose) {
                    if port
                        .can_view(&mut conn, user, id, row.owner_id)
                        .await
                        .map_err(port_err)?
                    {
                        allowed = true;
                        break;
                    }
                }
            }
            // Others never learn that the file exists. Staff permission does not show
            // unfinished uploads.
            if !allowed || (!ready && !owner) {
                return Err(ApiError::not_found());
            }
            // The host sends the server's own files, under an address that this module does not know.
            if !ready || row.in_file_store() {
                return Ok(Json(row.view(None, None)?));
            }
            let storage = media.storage()?;
            // Documents are saved, not opened on the storage origin; images show inline.
            let query: &[(&str, &str)] = if row.content_type.starts_with("image/") {
                &[]
            } else {
                &[("response-content-disposition", "attachment")]
            };
            let url = storage.config.presign_with(
                false,
                "GET",
                Visibility::Private,
                &row.object_key,
                query,
                &[],
                DOWNLOAD_TTL_SECS,
            );
            let expires = Utc::now() + Duration::seconds(i64::from(DOWNLOAD_TTL_SECS));
            Ok(Json(row.view(Some(url), Some(expires))?))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::content_fits;
    use crate::{ATTACHMENTS, AVATARS, BRAND_IMAGES, DOCUMENTS, IMAGES, VIDEOS};

    #[test]
    fn a_real_file_of_every_built_in_type_fits() {
        for (mime, _) in [
            IMAGES,
            AVATARS,
            BRAND_IMAGES,
            ATTACHMENTS,
            DOCUMENTS,
            VIDEOS,
        ]
        .concat()
        {
            let real: &[u8] = match mime {
                "image/jpeg" => b"\xff\xd8\xff\xe0\0\x10JFIF",
                "image/png" => b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR",
                "image/webp" => b"RIFF\x04\0\0\0WEBPVP8 ",
                "image/avif" => b"\0\0\0\x20ftypavif",
                "image/gif" => b"GIF89a",
                "image/x-icon" | "image/vnd.microsoft.icon" => b"\0\0\x01\0\x01\0\x20\x20",
                "application/pdf" => b"%PDF-1.7",
                "text/plain" => b"hello",
                "video/mp4" => b"\0\0\0\x20ftypisom",
                "video/webm" => b"\x1a\x45\xdf\xa3",
                other => panic!("no sample for {other}"),
            };
            assert!(content_fits(mime, real), "{mime}");
        }
    }

    #[test]
    fn a_video_is_no_image() {
        // Main brand, version, compatible brands.
        let avif_by_compatible = b"\0\0\0\x18ftypisom\0\0\0\0mif1avif";
        let heic = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic";
        for image in [&avif_by_compatible[..], heic] {
            assert!(content_fits("image/avif", image));
        }
        let mp4 = b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41";
        let mov = b"\0\0\0\x14ftypqt  \0\0\0\0qt  ";
        // An image brand after the box, or in place of the version, says nothing.
        let after = b"\0\0\0\x14ftypisom\0\0\0\0isomavif";
        let version = b"\0\0\0\x14ftypisomavifisom";
        for video in [
            &mp4[..],
            mov,
            after,
            version,
            b"\0\0\0\x08ftypavif",
            b"\0\0\0\x20ftyp",
        ] {
            assert!(!content_fits("image/avif", video));
            assert!(content_fits("video/mp4", video));
        }
    }

    #[test]
    fn content_is_checked_against_the_announced_type() {
        assert!(content_fits("image/png", b"\x89PNG\r\n\x1a\n...."));
        assert!(content_fits("image/png", b"\xff\xd8\xff\xe0"));
        assert!(content_fits("image/webp", b"RIFF\0\0\0\0WEBPVP8 "));
        assert!(content_fits("application/pdf", b"\n%PDF-1.7"));
        assert!(content_fits("text/plain", b"anything"));
        for evil in [&b"<html><script>"[..], b"<svg onload=x>", b"", b"RIFF"] {
            assert!(!content_fits("image/png", evil));
            assert!(!content_fits("application/pdf", evil));
        }
    }
}
