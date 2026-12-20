//! Typed site settings (parity SEO-17/18/20, CRM-12; decisions §42). **Never secrets.**
//!
//! * Three groups, each its own typed struct with validation and an empty default (nothing is
//!   invented): `brand` (names, tagline, logo and favicon media ids), `contact` (support e-mail
//!   and phone, address, hours, up to 12 https social links) and `commerce` (maintenance, orders
//!   paused, announcement bar, wallet top-up bounds, optional display currency per locale).
//! * Storage: one row per group in `settings.groups` (`key`, `value` jsonb, `version`,
//!   `updated_at`, `updated_by`) and `settings.audit` (group, actor, before, after, at).
//! * Public: `GET /api/v1/settings/public` (cacheable, `ETag` from the versions and the resolved
//!   logo and favicon URLs, 304).
//! * Staff: `settings.view` reads all groups with versions and the audit trail;
//!   `settings.manage` replaces one group with `If-Match` (428 absent, 412 stale), audited, and
//!   queues the outbox event [`CHANGED_EVENT`] `settings.changed` `{group}`.
//! * [`SettingsService`] implements [`ports::settings::SettingsPort`] for other modules.
//!   TODO(follow-up): orders and wallet do not read it yet (maintenance, orders paused, top-up
//!   bounds are stored and served but not enforced).
//! * Logs carry group keys and actor ids only, never setting values.

mod audit_source;
pub use audit_source::AuditService;
mod admin;
mod core;
mod messages;
mod model;
mod port;
mod public;
mod saved_filters;
mod util;
mod validate;

use std::sync::Arc;

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations};
use ports::media::MediaLookupPort;
use ports::rates::RatePort;
use ports::users::UserDirectoryPort;

pub use messages::MESSAGES;
pub use model::{
    AdminSiteSettings, LocaleCurrencies, LocalizedText, PublicCommerce, PublicSiteSettings,
    SiteAuditEntry, SiteAuditQuery, SiteBrand, SiteBrandOut, SiteBrandView, SiteCommerce,
    SiteCommerceView, SiteContact, SiteContactView, SiteGroup, SiteGroupBody, SiteNotice,
    SocialKind, SocialLink,
};
pub use port::SettingsService;
pub use saved_filters::{
    FilterValue, SavedFilter, SavedFilterCreate, SavedFilterQuery, SavedFilterUpdate, SavedList,
};

/// Outbox event after a group changed: `{group}` (the key only, no values, no actor), dedupe
/// `settings.changed:<group>:<new version>`.
pub const CHANGED_EVENT: &str = "settings.changed";

pub static MIGRATIONS: ModuleMigrations = ModuleMigrations {
    schema: "settings",
    items: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "saved_filters",
            sql: include_str!("../migrations/0002_saved_filters.sql"),
        },
    ],
    baseline: None,
};

/// Permissions this module checks.
pub const PERMISSIONS: &[&str] = &["settings.view", "settings.manage"];

/// Module state: the database and the optional staff-name lookup.
#[derive(Clone)]
pub struct Settings(
    Arc<Db>,
    Option<Arc<dyn UserDirectoryPort>>,
    Option<Arc<dyn MediaLookupPort>>,
    Option<Arc<dyn RatePort>>,
);

impl Settings {
    pub fn new(db: Db) -> Self {
        Settings(Arc::new(db), None, None, None)
    }

    /// Adds the lookup that fills `actor_name` (audit) and `updated_by_name` (groups) in staff
    /// views. Without it those fields are simply absent.
    #[must_use]
    pub fn with_user_directory(mut self, users: Arc<dyn UserDirectoryPort>) -> Self {
        self.1 = Some(users);
        self
    }

    /// Adds the media lookup: `logo_url` / `favicon_url` are derived from the brand's media ids,
    /// and a `PUT` of the brand checks that those ids are ready public images. Without it the
    /// URLs are absent and the ids are stored unchecked.
    #[must_use]
    pub fn with_media(mut self, media: Arc<dyn MediaLookupPort>) -> Self {
        self.2 = Some(media);
        self
    }

    /// Adds the pricing rate lookup that decides which display currencies may be saved in
    /// `locale_currencies` (decisions §92). Without it only `IRR` is accepted.
    #[must_use]
    pub fn with_rates(mut self, rates: Arc<dyn RatePort>) -> Self {
        self.3 = Some(rates);
        self
    }

    pub fn db(&self) -> &Db {
        &self.0
    }

    pub(crate) fn media(&self) -> Option<&dyn MediaLookupPort> {
        self.2.as_deref()
    }

    pub(crate) fn rates(&self) -> Option<&dyn RatePort> {
        self.3.as_deref()
    }

    pub(crate) fn users(&self) -> Option<&dyn UserDirectoryPort> {
        self.1.as_deref()
    }
}

const fn err(status: u16, code: &'static str) -> ErrorSpec {
    ErrorSpec { status, code }
}

const GET_ERRORS: &[ErrorSpec] = &[];
const PUT_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(422, "validation_failed")];
const FILTER_LIST_ERRORS: &[ErrorSpec] =
    &[err(403, "permission_denied"), err(422, "validation_failed")];
const FILTER_WRITE_ERRORS: &[ErrorSpec] = &[
    err(403, "permission_denied"),
    err(404, "not_found"),
    err(409, "saved_filter_name_taken"),
    err(422, "validation_failed"),
];
const FILTER_DELETE_ERRORS: &[ErrorSpec] = &[err(404, "not_found")];
const AUDIT_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(422, "validation_failed")];

/// The module's routes. Register last in the app-server list (the TS generator numbers clashing
/// type names in route order).
pub fn routes<S>() -> Vec<Route<S>>
where
    Settings: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{delete, post};
    use axum::routing::{get, put};
    vec![
        Route::new(
            Method::Get,
            "/api/v1/settings/public",
            "getPublicSiteSettings",
            Access::Public,
            get(public::get::<S>),
        )
        .doc(
            "settings",
            "Brand, contact and the public commerce switches (maintenance, orders paused, announcement); cacheable, ETag from the versions, 304 on If-None-Match",
        )
        .returns::<PublicSiteSettings>(200, model::public_example),
        Route::new(
            Method::Get,
            "/api/v1/admin/settings",
            "adminGetSiteSettings",
            Access::Perm("settings.view"),
            get(admin::get_all::<S>),
        )
        .doc(
            "admin-settings",
            "Every settings group with its version (send it as If-Match when saving)",
        )
        .returns::<AdminSiteSettings>(200, model::admin_example)
        .errors(GET_ERRORS),
        // Registered before `{group}`: the literal path wins either way, this keeps it readable.
        Route::new(
            Method::Get,
            "/api/v1/admin/settings/audit",
            "adminListSiteSettingsAudit",
            Access::Perm("settings.view"),
            get(admin::audit::<S>),
        )
        .doc(
            "admin-settings",
            "Settings change trail (group, actor, before and after); filters group, actor_id",
        )
        .query::<SiteAuditQuery>()
        .returns::<kit_api::Page<SiteAuditEntry>>(200, model::audit_example)
        .errors(AUDIT_ERRORS),
        Route::new(
            Method::Put,
            "/api/v1/admin/settings/{group}",
            "adminPutSiteSettingsGroup",
            Access::Perm("settings.manage"),
            put(admin::put_group::<S>),
        )
        .doc(
            "admin-settings",
            "Replace one group (brand, contact or commerce) with its whole document; If-Match carries the group version; audited, queues settings.changed. The answer is every group, ETag is the new version",
        )
        .body::<SiteGroupBody>()
        .returns::<AdminSiteSettings>(200, model::admin_example)
        .errors(PUT_ERRORS)
        .if_match()
        .dangerous(true),
        // ---- per-staff saved list filters (decisions §95)
        Route::new(
            Method::Get,
            "/api/v1/admin/saved-filters",
            "adminListSavedFilters",
            Access::Perm("admin.access"),
            get(saved_filters::list::<S>),
        )
        .doc(
            "admin-saved-filters",
            "Your saved filters of one list plus other staff's shared ones (needs the list's view permission); query list = tickets, customers, products, orders or invoices",
        )
        .query::<SavedFilterQuery>()
        .returns::<Vec<SavedFilter>>(200, saved_filters::examples)
        .errors(FILTER_LIST_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Post,
            "/api/v1/admin/saved-filters",
            "adminCreateSavedFilter",
            Access::Perm("admin.access"),
            post(saved_filters::create::<S>),
        )
        .doc(
            "admin-saved-filters",
            "Save a list filter (name 1..60, flat query up to 4 KB, at most 50 per list per person; shared makes it visible to staff who may view the list)",
        )
        .body::<SavedFilterCreate>()
        .returns::<SavedFilter>(201, saved_filters::example)
        .errors(FILTER_WRITE_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Put,
            "/api/v1/admin/saved-filters/{id}",
            "adminUpdateSavedFilter",
            Access::Perm("admin.access"),
            put(saved_filters::update::<S>),
        )
        .doc(
            "admin-saved-filters",
            "Rename, replace the query or toggle shared on one of your own filters; fields left out stay; someone else's filter is 404",
        )
        .body::<SavedFilterUpdate>()
        .returns::<SavedFilter>(200, saved_filters::example)
        .errors(FILTER_WRITE_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Delete,
            "/api/v1/admin/saved-filters/{id}",
            "adminDeleteSavedFilter",
            Access::Perm("admin.access"),
            delete(saved_filters::delete::<S>),
        )
        .doc("admin-saved-filters", "Delete one of your own saved filters")
        .no_content()
        .dangerous(false)
        .errors(FILTER_DELETE_ERRORS)
        .no_mcp(),
    ]
}
