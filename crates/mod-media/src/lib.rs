//! Media library (decisions §7, §33): files live in S3-compatible storage (Garage), the API only
//! hands out presigned URLs and never carries file bytes.
//!
//! * Upload: `POST /api/v1/media/uploads` validates the purpose's rules (MIME types, size,
//!   permission), records a `pending` row and returns a presigned `PUT` (10 minutes, content type
//!   and length signed). The browser sends the file straight to storage, then
//!   `POST /api/v1/media/{id}/complete` checks the object (HEAD: size, content type) and marks it
//!   `ready`. A mismatching object is removed.
//! * Read: `GET /api/v1/media/{id}`: public objects have a permanent URL, private ones a 5-minute
//!   presigned GET for the uploader, staff with the purpose's view permission, and whoever a
//!   registered [`ports::media::MediaAccessPort`] allows.
//! * Staff library `media.manage`: list with filters, soft delete. A job removes the object
//!   ([`PURGE_JOB`]); another ([`CLEANUP_JOB`], scheduled hourly) retires uploads still pending
//!   after 24 hours.
//! * Object keys are `<purpose>/<yyyy>/<mm>/<uuidv7>.<ext>` (extension from the checked MIME
//!   type); the user's file name is display metadata only. Logs carry ids and error text only.
//! * Without storage configuration the module is disabled: uploads and reads answer 503
//!   `media_unavailable` and `features.media` of the public config is `false`.
//!
//! * Image variants (SEO-14, decisions §83): a job makes AVIF and WebP renditions of public site
//!   images; see [`variants`].
//!
//! TODO: owner-initiated delete, moving files to cold storage after 30 days.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod account;
mod admin;
mod config;
mod core;
mod import;
mod lookup;
mod messages;
mod model;
mod purpose;
mod sigv4;
mod store;
mod transcode;
mod uploads;
mod util;
mod variants;

use std::sync::Arc;

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations};
use ports::media::MediaAccessPort;

pub use account::AccountDataService;
pub use config::MediaConfig;
pub use core::{CLEANUP_JOB, PURGE_JOB};
pub use import::{ImportedImage, check_catalog_image, sniff_png_or_webp};
pub use lookup::MediaLookup;
pub use messages::MESSAGES;
pub use model::{
    MediaQuery, MediaStatus, MediaVariant, MediaView, PublicMediaView, UploadRequest, UploadTicket,
    VariantsQueued,
};
pub use purpose::{Purpose, Rules, Visibility, normalize_mime};
pub use store::{ObjectHead, ObjectStore, S3Store, StoreError};
pub use transcode::{
    EncodedVariant, ImageCrateTranscoder, ImageTranscoder, MAX_SOURCE_PIXELS, MAX_SOURCE_SIDE,
    TARGET_WIDTHS, TranscodeError, Transcoded, VariantFormat,
};
pub use variants::{VARIANTS_JOB, VARIANTS_SWEEP_JOB, VariantsOutcome};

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
    ],
};

/// Permissions this module declares. The upload permissions of the purposes (`cms.edit`,
/// `catalog.edit`, `training.manage`, `settings.manage`) belong to their own modules.
pub const PERMISSIONS: &[&str] = &["media.manage"];

#[derive(Clone)]
struct Storage {
    config: MediaConfig,
    store: Arc<dyn ObjectStore>,
}

#[derive(Clone)]
struct Inner {
    db: Db,
    storage: Option<Storage>,
    access: Vec<(Purpose, Arc<dyn MediaAccessPort>)>,
    transcoder: Option<Arc<dyn ImageTranscoder>>,
}

/// Module state: the database, the storage (when configured) and the extra read-access rules.
#[derive(Clone)]
pub struct Media(Arc<Inner>);

impl Media {
    /// A disabled module (no storage). Add storage with [`Media::with_storage`].
    pub fn new(db: Db) -> Self {
        Media(Arc::new(Inner {
            db,
            storage: None,
            access: Vec::new(),
            transcoder: None,
        }))
    }

    /// Turns the module on: presigned URLs come from `config`, the server's own HEAD and DELETE
    /// calls go through `store` ([`S3Store`] in production, a fake in tests).
    #[must_use]
    pub fn with_storage(mut self, config: MediaConfig, store: Arc<dyn ObjectStore>) -> Self {
        Arc::make_mut(&mut self.0).storage = Some(Storage { config, store });
        self
    }

    /// Lets `port` allow more people than the uploader and staff to read private objects of
    /// `purpose` (e.g. the participants of a ticket).
    #[must_use]
    pub fn with_access(mut self, purpose: Purpose, port: Arc<dyn MediaAccessPort>) -> Self {
        Arc::make_mut(&mut self.0).access.push((purpose, port));
        self
    }

    /// True when storage is configured (`features.media` in the public config).
    pub fn enabled(&self) -> bool {
        self.0.storage.is_some()
    }

    pub fn db(&self) -> &Db {
        &self.0.db
    }

    pub(crate) fn storage(&self) -> Result<&Storage, kit_http::ApiError> {
        self.0.storage.as_ref().ok_or_else(util::unavailable)
    }

    pub(crate) fn access_ports(
        &self,
        purpose: Purpose,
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
pub fn routes<S>() -> Vec<Route<S>>
where
    Media: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{delete, get, post};
    vec![
        Route::new(
            Method::Post,
            "/api/v1/media/uploads",
            "createMediaUpload",
            Access::Authenticated,
            post(uploads::create::<S>),
        )
        .doc(
            "media",
            "Ask for a presigned upload (PUT) for a purpose: cms_image, catalog_image and brand_image need cms.edit / catalog.edit / settings.manage, catalog_video needs catalog.edit, training_video needs training.manage, ticket_attachment, avatar and kyc_document any signed-in user (kyc_document is private: the uploader and staff with kyc.review read it), chat_attachment needs admin.access (private: the uploader and the chat channel's members read it)",
        )
        .body::<UploadRequest>()
        .returns::<UploadTicket>(201, model::upload_example)
        .errors(UPLOAD_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Post,
            "/api/v1/media/{id}/complete",
            "completeMediaUpload",
            Access::Authenticated,
            post(uploads::complete::<S>),
        )
        .doc(
            "media",
            "Confirm the upload (the server checks the stored object's size and type); idempotent",
        )
        .returns::<MediaView>(200, model::media_example)
        .errors(COMPLETE_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/media/{id}",
            "getMedia",
            Access::Authenticated,
            get(uploads::get_one::<S>),
        )
        .doc(
            "media",
            "A file's metadata and URL: permanent for public files, a short-lived presigned URL for private ones (uploader, permitted staff)",
        )
        .returns::<MediaView>(200, model::media_example)
        .errors(GET_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/admin/media",
            "adminListMedia",
            Access::Perm("media.manage"),
            get(admin::list::<S>),
        )
        .doc(
            "admin-media",
            "The media library; filters purpose, owner_id, status (deleted rows are hidden unless asked for)",
        )
        .query::<MediaQuery>()
        .returns::<kit_api::Page<MediaView>>(200, model::media_page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Delete,
            "/api/v1/admin/media/{id}",
            "adminDeleteMedia",
            Access::Perm("media.manage"),
            delete(admin::delete_one::<S>),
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
            post(variants::rebuild::<S>),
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
            get(variants::public_get::<S>),
        )
        .doc(
            "media",
            "A public site image (CMS, catalog or brand upload) with its permanent URL, pixel size and AVIF/WebP renditions, no sign-in; 404 for anything else; ETag, Cache-Control",
        )
        .returns::<PublicMediaView>(200, model::public_media_example)
        .errors(PUBLIC_GET_ERRORS)
        .no_mcp(),
    ]
}
