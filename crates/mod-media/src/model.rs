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
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(bound = "P: MediaPurpose")]
#[schemars(rename = "UploadRequest", bound = "P: MediaPurpose")]
pub struct UploadRequest<P> {
    pub purpose: P,
    /// The user's file name, kept for display only (1..=255 characters); the stored object key
    /// never contains it.
    pub filename: String,
    /// MIME type the browser will send; must be allowed for the purpose.
    pub content_type: String,
    /// Exact size of the file in bytes; the presigned request only accepts a body of this size.
    pub size: i64,
}

/// A presigned upload: send the file with one HTTP request, then call `complete`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct UploadTicket {
    pub id: Uuid,
    pub status: MediaStatus,
    /// Always `PUT`.
    pub method: String,
    /// Presigned URL on the storage endpoint; the body is the raw file.
    pub url: String,
    /// Headers the request must carry exactly (`Content-Type`). `Content-Length` is signed too;
    /// browsers set it from the body.
    pub headers: BTreeMap<String, String>,
    /// The URL stops working after this time (10 minutes).
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(bound = "P: MediaPurpose")]
#[schemars(rename = "MediaView", bound = "P: MediaPurpose")]
pub struct MediaView<P> {
    pub id: Uuid,
    pub purpose: P,
    pub visibility: Visibility,
    pub status: MediaStatus,
    /// The uploader's file name (display only).
    pub filename: String,
    pub content_type: String,
    /// Bytes.
    pub size: i64,
    pub owner_id: Uuid,
    /// Public objects: the permanent URL. Private objects: a presigned GET URL, only for people
    /// allowed to read them. `null` until the object is `ready`.
    pub url: Option<String>,
    /// When a presigned `url` stops working; `null` for permanent URLs.
    pub url_expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub ready_at: Option<DateTime<Utc>>,
    /// Pixel size of a decoded image (after EXIF rotation); absent until the variant job has
    /// looked at the file, and for files that are not decodable images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// AVIF / WebP renditions of a public image, smallest first; absent when there are none
    /// (private files, uploads not processed yet, images no rendition of which is smaller).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<MediaVariant>,
}

/// One AVIF or WebP rendition of an image. The original stays the fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MediaVariant {
    pub format: crate::VariantFormat,
    /// `image/avif` or `image/webp`.
    pub content_type: String,
    pub width: u32,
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
    pub id: Uuid,
    /// The original file's permanent URL.
    pub url: String,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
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
    #[serde(flatten)]
    pub page: kit_api::PageQuery,
    pub purpose: Option<P>,
    pub owner_id: Option<Uuid>,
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
