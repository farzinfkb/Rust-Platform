//! Server-side import of one catalog image: the `catalog-set-images` CLI stores
//! a file it read from disk, with no presigned upload and no signed-in uploader.

use chrono::{Duration, Utc};
use kit_db::{Uuid, new_id};

use crate::Media;
use crate::core::retire;
use crate::purpose::{MediaPurpose, normalize_mime};
use crate::uploads::UPLOAD_TTL_SECS;
use crate::util::{MAX_FILENAME_CHARS, clean_filename};

/// What [`Media::import_image`] created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedImage {
    /// Id of the new media row.
    pub id: Uuid,
    /// Key of the stored object, `<purpose>/<yyyy>/<mm>/<id>.<ext>`.
    pub object_key: String,
    /// MIME type established from the file's name and magic bytes.
    pub content_type: String,
    /// Size in bytes.
    pub size: i64,
}

/// The content type of `bytes` by magic number: PNG or WebP only (`None` for anything else).
pub fn sniff_png_or_webp(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Checks a file for an image purpose: not empty, within the purpose's size limit, a `.png` or
/// `.webp` name whose magic bytes agree, and a type the purpose allows. Returns the checked
/// content type.
pub fn check_image_file<P: MediaPurpose>(
    purpose: P,
    filename: &str,
    bytes: &[u8],
) -> Result<&'static str, String> {
    let rules = purpose.rules();
    if bytes.is_empty() {
        return Err("the file is empty".into());
    }
    if bytes.len() as u64 > rules.max_size {
        return Err(format!(
            "the file is larger than {} MiB",
            rules.max_size / (1024 * 1024)
        ));
    }
    let lower = filename.to_ascii_lowercase();
    let by_name = if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else {
        return Err("only .png and .webp files are accepted".into());
    };
    match sniff_png_or_webp(bytes) {
        Some(m) if m == by_name && rules.extension(m).is_some() => Ok(m),
        Some(m) if m == by_name => Err("this type is not allowed for the purpose".into()),
        Some(_) => Err("the file content does not match its extension".into()),
        None => Err("the file is not a PNG or WebP image".into()),
    }
}

impl<P: MediaPurpose> Media<P> {
    /// Stores `bytes` as a file of `purpose` (an image purpose) under the same key scheme as
    /// uploads (`<purpose>/<yyyy>/<mm>/<uuidv7>.<ext>`). `owner` is recorded as the uploader (the
    /// column is NOT NULL; the CLI passes its reserved actor id). The variants sweep picks the
    /// row up like any other ready public image.
    ///
    /// The row is written first, as `pending`, and becomes `ready` once the object is stored. So
    /// whatever fails, also the process itself, a row points at the object and the clean-up
    /// ([`crate::PURGE_JOB`], [`crate::CLEANUP_JOB`]) removes both.
    ///
    /// # Errors
    ///
    /// A message for the operator when storage is not configured, [`check_image_file`] refuses the
    /// file, storage or the database fails, or the row was deleted meanwhile. The file is then not
    /// in the library, and the call can be repeated.
    pub async fn import_image(
        &self,
        purpose: P,
        owner: Uuid,
        filename: &str,
        bytes: Vec<u8>,
    ) -> Result<ImportedImage, String> {
        let storage = self
            .storage()
            .map_err(|_| "media storage is not configured".to_owned())?;
        let content_type = check_image_file(purpose, filename, &bytes)?;
        let rules = purpose.rules();
        let mime = normalize_mime(content_type);
        let ext = rules
            .extension(&mime)
            .ok_or_else(|| "content type not allowed".to_owned())?;
        let id = new_id();
        let now = Utc::now();
        let key = format!("{}/{}/{id}.{ext}", purpose.as_str(), now.format("%Y/%m"));
        let size = i64::try_from(bytes.len()).map_err(|_| "the file is too large".to_owned())?;
        let display: String = clean_filename(filename)
            .chars()
            .take(MAX_FILENAME_CHARS)
            .collect();
        sqlx::query(
            "INSERT INTO media.media
                 (id, owner_id, purpose, visibility, object_key, content_type, filename, size,
                  upload_expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(id)
        .bind(owner)
        .bind(purpose.as_str())
        .bind(rules.visibility.as_str())
        .bind(&key)
        .bind(&mime)
        .bind(display)
        .bind(size)
        // A write that timed out here may still reach storage: purged again after this time.
        .bind(now + Duration::seconds(UPLOAD_TTL_SECS))
        .execute(self.db().pool())
        .await
        .map_err(|e| format!("database: {}", kit_db::Redacted(&e)))?;
        if let Err(e) = storage
            .store
            .put(rules.visibility, &key, &mime, bytes)
            .await
        {
            self.abandon_import(id).await;
            return Err(format!("storage write failed: {e}"));
        }
        let ready = sqlx::query(
            "UPDATE media.media SET status = 'ready', ready_at = now()
              WHERE id = $1 AND status = 'pending'",
        )
        .bind(id)
        .execute(self.db().pool())
        .await;
        match ready {
            Ok(done) if done.rows_affected() == 1 => Ok(ImportedImage {
                id,
                object_key: key,
                content_type: mime,
                size,
            }),
            Ok(_) => Err("the file was deleted during the import".to_owned()),
            Err(e) => {
                // The update may have been committed all the same.
                self.abandon_import(id).await;
                Err(format!("database: {}", kit_db::Redacted(&e)))
            }
        }
    }

    /// Retires the row of a failed import now; when that fails too, the clean-up does it later.
    async fn abandon_import(&self, id: Uuid) {
        let retired = async {
            let mut tx = self.db().pool().begin().await?;
            retire(&mut tx, id, None).await?;
            tx.commit().await
        };
        if let Err(e) = retired.await {
            tracing::warn!(media_id = %id, error = %kit_db::Redacted(&e), "failed import left to the clean-up");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toy::Toy;

    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0];

    fn webp() -> Vec<u8> {
        let mut v = b"RIFF\x04\0\0\0WEBPVP8 ".to_vec();
        v.extend_from_slice(&[0; 8]);
        v
    }

    #[test]
    fn magic_bytes_decide_the_type() {
        assert_eq!(sniff_png_or_webp(PNG), Some("image/png"));
        assert_eq!(sniff_png_or_webp(&webp()), Some("image/webp"));
        assert_eq!(sniff_png_or_webp(b"GIF89a......"), None);
        assert_eq!(sniff_png_or_webp(b"\xff\xd8\xff\xe0jpeg"), None);
        assert_eq!(sniff_png_or_webp(b"RIFF....WAVE"), None);
        assert_eq!(sniff_png_or_webp(b""), None);
    }

    #[test]
    fn the_purpose_must_allow_the_type() {
        // Passport files allow PNG; a video purpose allows no image.
        assert_eq!(
            check_image_file(Toy::Passport, "a.png", PNG),
            Ok("image/png")
        );
        assert!(check_image_file(Toy::Clip, "a.png", PNG).is_err());
    }

    #[test]
    fn extension_and_content_must_agree() {
        assert_eq!(check_image_file(Toy::Logo, "a.png", PNG), Ok("image/png"));
        assert_eq!(
            check_image_file(Toy::Logo, "A.WEBP", &webp()),
            Ok("image/webp")
        );
        assert!(check_image_file(Toy::Logo, "a.webp", PNG).is_err());
        assert!(check_image_file(Toy::Logo, "a.png", &webp()).is_err());
        assert!(check_image_file(Toy::Logo, "a.jpg", PNG).is_err());
        assert!(check_image_file(Toy::Logo, "a.png", b"not an image").is_err());
        assert!(check_image_file(Toy::Logo, "a.png", b"").is_err());
        let mut big = PNG.to_vec();
        big.resize(10 * 1024 * 1024 + 1, 0);
        assert!(check_image_file(Toy::Logo, "a.png", &big).is_err());
        big.truncate(10 * 1024 * 1024);
        assert!(check_image_file(Toy::Logo, "a.png", &big).is_ok());
    }
}
