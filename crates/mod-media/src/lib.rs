//! Media library: files live in S3-compatible storage (Garage), and browsers send and fetch them
//! there with presigned URLs. The server itself moves whole files only for renditions and
//! [`Media::import_image`]. Private files can also pass through the server into a store of its own.
//!
//! * Upload: `POST /api/v1/media/uploads` validates the purpose's rules (MIME types, size,
//!   permission), records a `pending` row and returns a presigned `PUT` (10 minutes, content type
//!   and length signed). The browser sends the file straight to storage, then
//!   `POST /api/v1/media/{id}/complete` checks the object and marks it `ready`: size and content
//!   type (HEAD), then the first bytes, which must be of an image or a PDF when that was
//!   announced (skipped when the store has no [`ObjectStore::first_bytes`]). A mismatching object
//!   is removed. What an upload URL can do after that: [`MediaConfig::conditional_put`].
//! * Read: `GET /api/v1/media/{id}`: public objects have a permanent URL, private ones a 5-minute
//!   presigned GET for the uploader, staff with the purpose's view permission, and whoever a
//!   registered [`ports::media::MediaAccessPort`] allows.
//! * Staff library `media.manage`: list with filters, soft delete. A job removes the object
//!   ([`PURGE_JOB`]); another ([`CLEANUP_JOB`], scheduled hourly) retires uploads still pending
//!   after 24 hours and removes files the first one could not.
//! * Object keys are `<purpose>/<yyyy>/<mm>/<uuidv7>.<ext>` (extension from the checked MIME
//!   type); the user's file name is display metadata only. Logs carry ids and error text only.
//! * Without a store the module is disabled: uploads and reads answer 503
//!   `media_unavailable` and `features.media` of the public config is `false`.
//!
//! * Files of the server ([`Media::with_files`]): what the host receives itself goes through
//!   [`Media::put_file`] into a [`kit_files::FileStore`], and [`Media::file`] and [`Media::read_file`]
//!   give it back. Only for private purposes. The rows are in the same library, with the same
//!   deletion and clean-up, but without a URL: the host has a route of its own that sends them.
//!   They can count against a quota ([`Media::set_quota`]); presigned uploads do not.
//! * Deleting what nobody needs: [`Media::delete_unused`] asks the records of the other modules
//!   first, [`Media::claim`] keeps a file for a record that is being written, and
//!   [`Media::preview_deletion`] shows a person what would go before they confirm it.
//! * Image variants: a job makes AVIF and WebP renditions of public site
//!   images; see `variants`.
//!
//! TODO: owner-initiated delete, moving files to cold storage after 30 days.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )
)]

mod account;
mod admin;
mod config;
mod core;
mod files;
mod import;
mod lookup;
mod messages;
mod model;
mod purpose;
mod quota;
mod sigv4;
mod store;
#[cfg(test)]
mod toy;
mod transcode;
mod unused;
mod uploads;
mod util;
mod variants;

use std::sync::Arc;

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations};
use kit_files::FileStore;
use ports::media::{MediaAccessPort, MediaReferencePort};

pub use account::AccountDataService;
pub use config::MediaConfig;
pub use core::{CLEANUP_JOB, MediaJobError, PURGE_JOB};
pub use files::{FileError, FileInfo, NewFile};
pub use import::{ImportedImage, check_image_file, sniff_png_or_webp};
pub use lookup::MediaLookup;
pub use messages::MESSAGES;
pub use model::{
    MediaQuery, MediaStatus, MediaVariant, MediaView, PublicMediaView, UploadRequest, UploadTicket,
    VariantsQueued,
};
pub use purpose::{
    ATTACHMENTS, AVATARS, BRAND_IMAGES, DEFAULT_WIDTHS, DOCUMENTS, IMAGES, MIB, MediaPurpose,
    Rules, VIDEOS, Visibility, check_purposes, normalize_mime,
};
pub use quota::Usage;
pub use store::{ObjectHead, ObjectStore, S3Store, StoreError};
pub use transcode::{
    EncodedVariant, ImageCrateTranscoder, ImageTranscoder, MAX_RENDITION_WIDTH, MAX_SOURCE_PIXELS,
    MAX_SOURCE_SIDE, TranscodeError, Transcoded, VariantFormat,
};
pub use unused::{Candidate, DeletionPreview, MAX_DELETION, Unused};
pub use variants::{RENDITION_POLICY, VARIANTS_JOB, VARIANTS_SWEEP_JOB, VariantsOutcome};

/// Forward-only migrations of the `media` Postgres schema, for the app to run through `kit_db`.
pub static MIGRATIONS: ModuleMigrations = ModuleMigrations {
    schema: "media",
    baseline: None,
    items: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "brand_image",
            sql: include_str!("../migrations/0002_brand_image.sql"),
        },
        Migration {
            version: 3,
            name: "kyc_document",
            sql: include_str!("../migrations/0003_kyc_document.sql"),
        },
        Migration {
            version: 4,
            name: "variants",
            sql: include_str!("../migrations/0004_variants.sql"),
        },
        Migration {
            version: 5,
            name: "catalog_video",
            sql: include_str!("../migrations/0005_catalog_video.sql"),
        },
        Migration {
            version: 6,
            name: "chat_attachment",
            sql: include_str!("../migrations/0006_chat_attachment.sql"),
        },
        Migration {
            version: 7,
            name: "catalog_icon_sizes",
            sql: include_str!("../migrations/0007_catalog_icon_sizes.sql"),
        },
        Migration {
            version: 8,
            name: "purpose_free",
            sql: include_str!("../migrations/0008_purpose_free.sql"),
        },
        Migration {
            version: 9,
            name: "rendition_policy_v2",
            sql: include_str!("../migrations/0009_rendition_policy_v2.sql"),
        },
        Migration {
            version: 10,
            name: "live_index",
            sql: include_str!("../migrations/0010_live_index.sql"),
        },
        Migration {
            version: 11,
            name: "owner_erased",
            sql: include_str!("../migrations/0011_owner_erased.sql"),
        },
        Migration {
            version: 12,
            name: "removing_keys",
            sql: include_str!("../migrations/0012_removing_keys.sql"),
        },
        Migration {
            version: 13,
            name: "removing_index",
            sql: include_str!("../migrations/0013_removing_index.sql"),
        },
        Migration {
            version: 14,
            name: "server_files",
            sql: include_str!("../migrations/0014_server_files.sql"),
        },
        Migration {
            version: 15,
            name: "delete_previews",
            sql: include_str!("../migrations/0015_delete_previews.sql"),
        },
    ],
};

/// Permissions this module declares. The upload and view permissions of the purposes belong to
/// the modules that own them.
pub const PERMISSIONS: &[&str] = &["media.manage"];

#[derive(Clone)]
struct Storage {
    config: MediaConfig,
    store: Arc<dyn ObjectStore>,
}

#[derive(Clone)]
struct Inner<P> {
    db: Db,
    storage: Option<Storage>,
    files: Option<Arc<dyn FileStore>>,
    access: Vec<(P, Arc<dyn MediaAccessPort>)>,
    references: Vec<Arc<dyn MediaReferencePort>>,
    transcoder: Option<Arc<dyn ImageTranscoder>>,
    /// One image load and encode at a time (`make_variants`).
    encode_slot: Arc<tokio::sync::Semaphore>,
}

/// Module state over the app's purposes `P`: the database, the storage (when configured) and the
/// extra read-access rules.
///
/// # Examples
///
/// ```no_run
/// use std::sync::Arc;
///
/// use kit_db::Db;
/// use kit_egress::Egress;
/// use mod_media::{ImageCrateTranscoder, Media, MediaConfig, MediaPurpose, S3Store};
///
/// /// `P` is the app's purpose enum.
/// fn media<P: MediaPurpose>(db: Db, egress: Arc<Egress>) -> Result<Media<P>, String> {
///     let media = Media::new(db);
///     let var = |name: &str| std::env::var(name).ok();
///     let Some(config) = MediaConfig::from_lookup(&var, true)? else {
///         return Ok(media); // no storage configured: the module stays disabled
///     };
///     let store = Arc::new(S3Store::new(config.clone(), egress));
///     Ok(media
///         .with_storage(config, store)
///         .with_transcoder(Arc::new(ImageCrateTranscoder)))
/// }
/// ```
#[derive(Clone)]
pub struct Media<P: MediaPurpose>(Arc<Inner<P>>);

impl<P: MediaPurpose> Media<P> {
    /// A disabled module (no storage). Add storage with [`Media::with_storage`].
    pub fn new(db: Db) -> Self {
        Media(Arc::new(Inner {
            db,
            storage: None,
            files: None,
            access: Vec::new(),
            references: Vec::new(),
            transcoder: None,
            encode_slot: Arc::new(tokio::sync::Semaphore::new(1)),
        }))
    }

    /// Turns the module on: presigned URLs come from `config`, the server's own calls
    /// go through `store` ([`S3Store`] in production, a fake in tests).
    #[must_use]
    pub fn with_storage(mut self, config: MediaConfig, store: Arc<dyn ObjectStore>) -> Self {
        Arc::make_mut(&mut self.0).storage = Some(Storage { config, store });
        self
    }

    /// Lets the server keep files itself in `files` ([`Media::put_file`]), with or without an object
    /// storage. Do this once every process of the app is of version 0.9 or later: an earlier one would
    /// hand out URLs for these files, and its jobs would take a deleted one for removed.
    #[must_use]
    pub fn with_files(mut self, files: Arc<dyn FileStore>) -> Self {
        Arc::make_mut(&mut self.0).files = Some(files);
        self
    }

    /// Lets `port` allow more people than the uploader and staff to read private objects of
    /// `purpose` (e.g. the participants of a ticket).
    #[must_use]
    pub fn with_access(mut self, purpose: P, port: Arc<dyn MediaAccessPort>) -> Self {
        Arc::make_mut(&mut self.0).access.push((purpose, port));
        self
    }

    /// Asks `port` which records hold a file before [`Media::delete_unused`] deletes it. Register one for every module that
    /// stores ids of media files: what is not registered is not seen.
    #[must_use]
    pub fn with_references(mut self, port: Arc<dyn MediaReferencePort>) -> Self {
        Arc::make_mut(&mut self.0).references.push(port);
        self
    }

    /// True when the object storage is configured, so that browsers can upload (`features.media` in the public config).
    pub fn enabled(&self) -> bool {
        self.0.storage.is_some()
    }

    /// The database that holds the `media` schema.
    pub fn db(&self) -> &Db {
        &self.0.db
    }

    pub(crate) fn storage(&self) -> Result<&Storage, kit_http::ApiError> {
        self.0.storage.as_ref().ok_or_else(util::unavailable)
    }

    pub(crate) fn access_ports(
        &self,
        purpose: P,
    ) -> impl Iterator<Item = &Arc<dyn MediaAccessPort>> {
        self.0
            .access
            .iter()
            .filter(move |(p, _)| *p == purpose)
            .map(|(_, port)| port)
    }
}

const fn err(status: u16, code: &'static str) -> ErrorSpec {
    ErrorSpec { status, code }
}

const UPLOAD_ERRORS: &[ErrorSpec] = &[
    err(403, "permission_denied"),
    err(422, "validation_failed"),
    err(429, "rate_limited"),
    err(503, "media_unavailable"),
];
const COMPLETE_ERRORS: &[ErrorSpec] = &[
    err(404, "not_found"),
    err(409, "media_not_uploaded"),
    err(422, "media_size_mismatch"),
    err(422, "media_type_mismatch"),
    err(502, "media_storage_error"),
    err(503, "media_unavailable"),
];
const GET_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(503, "media_unavailable")];
const LIST_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(422, "validation_failed")];
const REBUILD_ERRORS: &[ErrorSpec] = &[
    err(404, "not_found"),
    err(409, "media_variants_unavailable"),
    err(503, "media_unavailable"),
];
const PUBLIC_GET_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(503, "media_unavailable")];
const DELETE_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(503, "media_unavailable")];

/// The module's routes.
pub fn routes<S, P>() -> Vec<Route<S>>
where
    P: MediaPurpose,
    Media<P>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{delete, get, post};
    vec![
        Route::new(
            Method::Post,
            "/api/v1/media/uploads",
            "createMediaUpload",
            Access::Authenticated,
            post(uploads::create::<S, P>),
        )
        .doc(
            "media",
            P::upload_doc(),
        )
        .body::<UploadRequest<P>>()
        .returns::<UploadTicket>(201, model::upload_example)
        .errors(UPLOAD_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Post,
            "/api/v1/media/{id}/complete",
            "completeMediaUpload",
            Access::Authenticated,
            post(uploads::complete::<S, P>),
        )
        .doc(
            "media",
            "Confirm the upload (the server checks the stored object's size and type); idempotent. A private file has no URL in this answer: read it through GET /media/{id}",
        )
        .returns::<MediaView<P>>(200, model::media_example)
        .errors(COMPLETE_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/media/{id}",
            "getMedia",
            Access::Authenticated,
            get(uploads::get_one::<S, P>),
        )
        .doc(
            "media",
            "A file's metadata and URL: permanent for public files, a short-lived presigned URL for private ones (uploader, permitted staff)",
        )
        .returns::<MediaView<P>>(200, model::media_example)
        .errors(GET_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/admin/media",
            "adminListMedia",
            Access::Perm("media.manage"),
            get(admin::list::<S, P>),
        )
        .doc(
            "admin-media",
            "The media library; filters purpose, owner_id, status (deleted rows are hidden unless asked for)",
        )
        .query::<MediaQuery<P>>()
        .returns::<kit_api::Page<MediaView<P>>>(200, model::media_page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Delete,
            "/api/v1/admin/media/{id}",
            "adminDeleteMedia",
            Access::Perm("media.manage"),
            delete(admin::delete_one::<S, P>),
        )
        .doc(
            "admin-media",
            "Delete a file: the row is soft-deleted at once, the stored object is removed by a job",
        )
        .no_content()
        .errors(DELETE_ERRORS)
        .dangerous(true),
        Route::new(
            Method::Post,
            "/api/v1/admin/media/{id}/variants",
            "adminRebuildMediaVariants",
            Access::Perm("media.manage"),
            post(variants::rebuild::<S, P>),
        )
        .doc(
            "admin-media",
            "Queue a rebuild of a public image's AVIF/WebP renditions (for images uploaded before renditions existed, or after the encoder settings changed); 409 media_variants_unavailable for private files, other types or when no transcoder is configured",
        )
        .returns::<VariantsQueued>(202, model::queued_example)
        .errors(REBUILD_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/public/media/{id}",
            "getPublicMedia",
            Access::Public,
            get(variants::public_get::<S, P>),
        )
        .doc(
            "media",
            P::public_doc(),
        )
        .returns::<PublicMediaView>(200, model::public_media_example)
        .errors(PUBLIC_GET_ERRORS)
        .no_mcp(),
    ]
}
