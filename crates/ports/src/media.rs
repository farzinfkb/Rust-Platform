//! Who may read a private media object (implemented by the module that owns the context).
//!
//! `mod-media` lets the uploader and staff with the purpose's view permission read a private
//! object. A module whose records give others a legitimate reason to read it (the participants
//! of a ticket, say) implements this port; app-server registers it per purpose.

use std::collections::HashMap;

use async_trait::async_trait;

use crate::{PgConnection, PortError, Uuid};

/// Grants read access to private media beyond the uploader and permitted staff.
#[async_trait]
pub trait MediaAccessPort: Send + Sync {
    /// May `viewer` read the private object `media_id` that `owner` uploaded?
    async fn can_view(
        &self,
        conn: &mut PgConnection,
        viewer: Uuid,
        media_id: Uuid,
        owner: Uuid,
    ) -> Result<bool, PortError>;
}

/// A record that needs a media file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaHolder {
    /// The file.
    pub media_id: Uuid,
    /// What the record belongs to, if it can be left without the file when that is cleaned up: the conversation of a
    /// message, say. With `None` the record always keeps the file.
    pub group: Option<Uuid>,
}

/// Tells which records need a file, so that `mod-media` deletes none that is in use. App-server registers one for every table
/// with ids of media files, its own included; what is not registered is not seen. Here `mod-auth` has one, for the
/// pictures of accounts.
///
/// A record that keeps the URL of a public file instead of its id, as the content of `mod-cms` does, needs one that looks
/// for the URL, or its files must not be offered for deletion.
#[async_trait]
pub trait MediaReferencePort: Send + Sync {
    /// Every record of this module that holds one of `media_ids`. Read the records themselves, on `conn`, and no index of
    /// them that may lag behind. There can be several thousand ids: use one query.
    async fn holders(
        &self,
        conn: &mut PgConnection,
        media_ids: &[Uuid],
    ) -> Result<Vec<MediaHolder>, PortError>;
}

/// A ready public object as another module shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicMedia {
    /// Permanent public URL.
    pub url: String,
    /// The checked MIME type of the upload; `None` when the implementation does not know it.
    pub content_type: Option<String>,
    /// Pixel size, only when the implementation knows it (mod-media reports it once the variant
    /// job has decoded the image; before that, and for files that are not decodable
    /// images, it is `None`).
    pub width: Option<u32>,
    /// Height in pixels.
    pub height: Option<u32>,
    /// AVIF / WebP renditions, ordered by width then format; empty when there are none (or
    /// when the implementation does not know them). Filled by
    /// [`MediaLookupPort::public_media_by_urls`]; [`MediaLookupPort::public_media`] leaves it empty.
    pub variants: Vec<PublicMediaVariant>,
}

/// One AVIF or WebP rendition of a [`PublicMedia`] image (same shape as the upload view's `variants`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicMediaVariant {
    /// `avif` or `webp`.
    pub format: String,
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

/// Which uploads may be attached to another module's record (implemented by `mod-media`).
#[async_trait]
pub trait MediaLookupPort: Send + Sync {
    /// The subset of `ids` that `owner` uploaded for `purpose` and that finished uploading
    /// (status `ready`). Anything else (someone else's, pending, deleted, another purpose,
    /// unknown) is left out, so callers compare lengths. Call it in the transaction that writes the
    /// record: the files are kept from deletion until its end. If the same transaction also gives up other files, it
    /// locks the row of their record first, so that two of them do not wait for each other.
    async fn attachable(
        &self,
        conn: &mut PgConnection,
        owner: Uuid,
        purpose: &str,
        ids: &[Uuid],
    ) -> Result<Vec<Uuid>, PortError>;

    /// Is `id` an upload of `purpose` in status `ready`, whoever uploaded it? For records
    /// that point at shared staff content (a training lesson's video).
    async fn ready_of_purpose(
        &self,
        conn: &mut PgConnection,
        purpose: &str,
        id: Uuid,
    ) -> Result<bool, PortError>;

    /// Permanent public URLs of the objects among `ids` that are `ready` **and** public
    /// (stored in the public bucket). Private, pending, deleted, unknown ids and every id when
    /// the module has no public base URL (storage not configured) are left out. One query.
    async fn public_urls(
        &self,
        conn: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, String>, PortError>;

    /// Retires (soft-deletes) the upload `id` **only if** `owner` uploaded it for `purpose`, and
    /// queues the removal of its object, inside the caller's transaction. Returns whether a live
    /// row was retired: someone else's, another purpose, unknown and already deleted ids are left
    /// alone and answer `false`. The caller decides *when* (a grace period); this
    /// only guards *what*. The default retires nothing.
    async fn retire_owned(
        &self,
        _conn: &mut PgConnection,
        _owner: Uuid,
        _purpose: &str,
        _id: Uuid,
    ) -> Result<bool, PortError> {
        Ok(false)
    }

    /// Like [`public_urls`](Self::public_urls) with the type and, when known, the pixel size.
    /// The default derives it from `public_urls` with no type and no size.
    async fn public_media(
        &self,
        conn: &mut PgConnection,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, PublicMedia>, PortError> {
        Ok(self
            .public_urls(conn, ids)
            .await?
            .into_iter()
            .map(|(id, url)| {
                (
                    id,
                    PublicMedia {
                        url,
                        content_type: None,
                        width: None,
                        height: None,
                        variants: Vec::new(),
                    },
                )
            })
            .collect())
    }

    /// Looks up public media by the permanent URLs stored on other modules' records (product
    /// images are URLs, not ids). Returns, keyed by the URL string exactly as passed in, the id and
    /// [`PublicMedia`] (with `variants`) of every URL that is the permanent URL of a `ready`
    /// object in the public bucket. External URLs, unknown ones, private, pending and deleted
    /// objects are left out. One query for the objects (plus one for the renditions). The default
    /// knows no media and answers an empty map.
    async fn public_media_by_urls(
        &self,
        _conn: &mut PgConnection,
        _urls: &[String],
    ) -> Result<HashMap<String, (Uuid, PublicMedia)>, PortError> {
        Ok(HashMap::new())
    }
}
