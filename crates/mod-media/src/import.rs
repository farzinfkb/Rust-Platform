//! Server-side import of one catalog image (decisions §119): the `catalog-set-images` CLI stores
//! a file it read from disk, with no presigned upload and no signed-in uploader.

use chrono::Utc;
use kit_db::{Uuid, new_id};

use crate::Media;
use crate::purpose::{MediaPurpose, normalize_mime};

/// What [`Media::import_image`] created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedImage {
    pub id: Uuid,
    pub object_key: String,
    pub content_type: String,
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
    /// Stores `bytes` as a file of `purpose` (an image purpose): the object goes to the configured
    /// store under the same key scheme as uploads (`<purpose>/<yyyy>/<mm>/<uuidv7>.<ext>`), then a `ready`
    /// row is written (so a failed put leaves no row). `owner` is recorded as the uploader (the
    /// column is NOT NULL; the CLI passes its reserved actor id). The variants sweep picks the
    /// row up like any other ready public image. Fails when storage is not configured.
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
        storage
            .store
            .put(rules.visibility, &key, &mime, bytes)
            .await
            .map_err(|e| format!("storage write failed: {e}"))?;
        // Display text only, like the upload path (no path separators or control characters).
        let display: String = filename
            .trim()
            .chars()
            .map(|c| {
                if c.is_control() || c == '/' || c == '\\' {
                    '_'
                } else {
                    c
                }
            })
            .take(255)
            .collect();
        sqlx::query(
            "INSERT INTO media.media
                 (id, owner_id, purpose, visibility, object_key, content_type, filename, size,
                  status, upload_expires_at, ready_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'ready', $9, $9)",
        )
        .bind(id)
        .bind(owner)
        .bind(purpose.as_str())
        .bind(rules.visibility.as_str())
        .bind(&key)
        .bind(&mime)
        .bind(display)
        .bind(size)
        .bind(now)
        .execute(self.db().pool())
        .await
        .map_err(|e| format!("database: {e}"))?;
        Ok(ImportedImage {
            id,
            object_key: key,
            content_type: mime,
            size,
        })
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
