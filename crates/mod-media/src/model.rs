//! API types and the examples the OpenAPI document carries.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::purpose::{MediaPurpose, Visibility};

/// Where a media row stands. Only `ready` rows have a usable URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MediaStatus {
    /// Upload URL issued; the object may not exist yet. Abandoned after 24 hours.
    Pending,
    /// The object was uploaded and checked.
    Ready,
    /// Removed (staff, or cleanup of an abandoned or rejected upload).
    Deleted,
}

impl MediaStatus {
    /// The stored and serialized form: `pending`, `ready` or `deleted`.
    pub fn as_str(self) -> &'static str {
        match self {
            MediaStatus::Pending => "pending",
            MediaStatus::Ready => "ready",
            MediaStatus::Deleted => "deleted",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<MediaStatus> {
        match s {
            "pending" => Some(MediaStatus::Pending),
            "ready" => Some(MediaStatus::Ready),
            "deleted" => Some(MediaStatus::Deleted),
            _ => None,
        }
    }
}

/// Ask for an upload slot.
#[derive(Clone, Deserialize, JsonSchema)]
#[serde(bound = "P: MediaPurpose")]
#[schemars(rename = "UploadRequest", bound = "P: MediaPurpose")]
pub struct UploadRequest<P> {
    /// What the file is for; decides the allowed types, size limit, visibility and permission.
    pub purpose: P,
    /// The user's file name, kept for display only (1..=255 characters); the stored object key
    /// never contains it.
    pub filename: String,
    /// MIME type the browser will send; must be allowed for the purpose.
    pub content_type: String,
    /// Exact size of the file in bytes; the presigned request only accepts a body of this size.
    pub size: i64,
}

/// Leaves out the file name: it can hold the name of a person.
impl<P: std::fmt::Debug> std::fmt::Debug for UploadRequest<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadRequest")
            .field("purpose", &self.purpose)
            .field("content_type", &self.content_type)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// A presigned upload: send the file with one HTTP request, then call `complete`.
#[derive(Clone, Serialize, JsonSchema)]
pub struct UploadTicket {
    /// Id of the new file; use it to confirm the upload and to read the file.
    pub id: Uuid,
    /// Always `pending` until the upload is confirmed.
    pub status: MediaStatus,
    /// Always `PUT`.
    pub method: String,
    /// Presigned URL on the storage endpoint; the body is the raw file.
    pub url: String,
    /// Headers the request must carry exactly: `Content-Type`, and `If-None-Match` when upload URLs
    /// work only once. `Content-Length` is signed too; browsers set it from the body.
    pub headers: BTreeMap<String, String>,
    /// The URL stops working after this time (10 minutes).
    pub expires_at: DateTime<Utc>,
}

/// Leaves out the URL and the headers: whoever has them can write the file.
impl std::fmt::Debug for UploadTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadTicket")
            .field("id", &self.id)
            .field("status", &self.status)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A file of the media library with its current URL.
#[derive(Clone, Serialize, JsonSchema)]
#[serde(bound = "P: MediaPurpose")]
#[schemars(rename = "MediaView", bound = "P: MediaPurpose")]
pub struct MediaView<P> {
    /// Id of the file.
    pub id: Uuid,
    /// What the file was uploaded for.
    pub purpose: P,
    /// Whether the URL is public and permanent or presigned and short-lived.
    pub visibility: Visibility,
    /// Upload state; only `ready` files have a URL.
    pub status: MediaStatus,
    /// The uploader's file name (display only). Empty for a public file of somebody else, unless the
    /// caller has `media.manage`.
    pub filename: String,
    /// MIME type, lower case and without parameters.
    pub content_type: String,
    /// Bytes.
    pub size: i64,
    /// User who uploaded the file. The nil UUID where `filename` is withheld.
    pub owner_id: Uuid,
    /// Public objects: the permanent URL. Private objects: a presigned GET URL, only for people
    /// allowed to read them. `null` until the object is `ready`, and for a private object in the
    /// answer to `complete`: read it through `GET /media/{id}`.
    pub url: Option<String>,
    /// When a presigned `url` stops working; `null` for permanent URLs.
    pub url_expires_at: Option<DateTime<Utc>>,
    /// When the upload was requested.
    pub created_at: DateTime<Utc>,
    /// When the upload was confirmed; `null` if it never was.
    pub ready_at: Option<DateTime<Utc>>,
    /// Pixel size of a decoded image (after EXIF rotation); absent until the variant job has
    /// looked at the file, and for files that are not decodable images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Height in pixels; present under the same conditions as `width`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// AVIF / WebP renditions of a public image, smallest first; absent when there are none
    /// (private files, uploads not processed yet, types that are not converted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<MediaVariant>,
}

/// Leaves out the file name and the URLs: a presigned one opens a private file.
impl<P: std::fmt::Debug> std::fmt::Debug for MediaView<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaView")
            .field("id", &self.id)
            .field("purpose", &self.purpose)
            .field("visibility", &self.visibility)
            .field("status", &self.status)
            .field("content_type", &self.content_type)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// One AVIF or WebP rendition of an image. The original stays the fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MediaVariant {
    /// Image format of the rendition.
    pub format: crate::VariantFormat,
    /// `image/avif` or `image/webp`.
    pub content_type: String,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bytes.
    pub size: i64,
    /// Permanent public URL.
    pub url: String,
}

/// A public site image as the storefront reads it, without signing in
/// (`GET /api/v1/public/media/{id}`).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublicMediaView {
    /// Id of the file.
    pub id: Uuid,
    /// The original file's permanent URL.
    pub url: String,
    /// MIME type of the original file.
    pub content_type: String,
    /// Width of the original in pixels (after EXIF rotation); absent until the image is processed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Height of the original in pixels; present under the same conditions as `width`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// AVIF and WebP renditions, smallest width first; absent when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<MediaVariant>,
}

/// Answer of the (re)build request.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct VariantsQueued {
    /// Always true: the rebuild runs as a job.
    pub queued: bool,
}

/// Staff library filters. Without `status`, deleted rows are hidden.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(bound = "P: MediaPurpose")]
#[schemars(rename = "MediaQuery", bound = "P: MediaPurpose")]
pub struct MediaQuery<P> {
    /// Page number and page size.
    #[serde(flatten)]
    pub page: kit_api::PageQuery,
    /// Only files of this purpose.
    pub purpose: Option<P>,
    /// Only files uploaded by this user.
    pub owner_id: Option<Uuid>,
    /// Only files in this state; `deleted` lists removed files.
    pub status: Option<MediaStatus>,
}

const ID: &str = "0193a5c2-7a3e-7c10-9d2e-5f6a1b2c3d4e";
const OWNER: &str = "0193a5c2-1111-7c10-9d2e-5f6a1b2c3d4e";

pub(crate) fn upload_example() -> Value {
    json!({
        "id": ID, "status": "pending", "method": "PUT",
        "url": "https://s3.example.com/media-public/cms_image/2026/12/0193a5c2-7a3e-7c10-9d2e-5f6a1b2c3d4e.png?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature=...",
        "headers": {"Content-Type": "image/png"},
        "expires_at": "2026-12-14T10:10:00Z"
    })
}

fn media_json() -> Value {
    json!({
        "id": ID, "purpose": "cms_image", "visibility": "public", "status": "ready",
        "filename": "banner.png", "content_type": "image/png", "size": 183204,
        "owner_id": OWNER,
        "url": "https://cdn.example.com/cms_image/2026/12/0193a5c2-7a3e-7c10-9d2e-5f6a1b2c3d4e.png",
        "url_expires_at": null,
        "created_at": "2026-12-14T10:00:00Z", "ready_at": "2026-12-14T10:00:08Z"
    })
}

pub(crate) fn media_example() -> Value {
    media_json()
}

pub(crate) fn public_media_example() -> Value {
    json!({
        "id": ID,
        "url": "https://cdn.example.com/cms_image/2026/12/0193a5c2-7a3e-7c10-9d2e-5f6a1b2c3d4e.png",
        "content_type": "image/png", "width": 1920, "height": 1080,
        "variants": [{
            "format": "avif", "content_type": "image/avif", "width": 960, "height": 540, "size": 21440,
            "url": "https://cdn.example.com/cms_image/2026/12/0193a5c2-7a3e-7c10-9d2e-5f6a1b2c3d4e_960w.avif"
        }]
    })
}

pub(crate) fn queued_example() -> Value {
    json!({"queued": true})
}

pub(crate) fn media_page_example() -> Value {
    json!({"results": [media_json()], "count": 1})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_shows_no_url_and_no_name() {
        let now = Utc::now();
        let ticket = UploadTicket {
            id: Uuid::nil(),
            status: MediaStatus::Pending,
            method: "PUT".to_owned(),
            url: "https://s3.test/k?X-Amz-Signature=secret".to_owned(),
            headers: BTreeMap::from([("If-None-Match".to_owned(), "secret".to_owned())]),
            expires_at: now,
        };
        let request = UploadRequest {
            purpose: "ticket",
            filename: "secret.pdf".to_owned(),
            content_type: "application/pdf".to_owned(),
            size: 1,
        };
        let shown = format!("{ticket:?} {request:?}");
        assert!(
            shown.contains("Pending") && !shown.contains("secret"),
            "{shown}"
        );
    }
}
