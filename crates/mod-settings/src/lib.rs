//! Site settings engine (platform decisions §9). **Never secrets.**
//!
//! * The app supplies a [`SettingsCatalog`]: its groups, their typed documents, validation and
//!   the admin and public views. This module stores one JSON document per group in
//!   `settings.groups` (`key`, `value`, `version`, `updated_at`, `updated_by`), keeps the change
//!   trail in `settings.audit` and serves the routes.
//! * Public: `GET /api/v1/settings/public` (cacheable for a minute, the catalog's `ETag`, 304).
//! * Staff: `settings.view` reads all groups with versions and the audit trail;
//!   `settings.manage` replaces one group with `If-Match` (428 absent, 412 stale), audited, and
//!   queues the outbox event [`CHANGED_EVENT`] `settings.changed` `{group}`.
//! * Per-staff saved list filters over the lists the app registers ([`SavedLists`]).
//! * [`read_group`] lets the app implement read ports (`ports::settings`) over its documents.
//! * Logs carry group keys and actor ids only, never setting values.

mod audit_source;
pub use audit_source::AuditService;
mod admin;
mod catalog;
mod core;
mod messages;
mod model;
mod public;
mod saved_filters;
mod util;

use std::sync::Arc;

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations};
use ports::users::UserDirectoryPort;

pub use catalog::{GroupDoc, GroupDocs, PublicView, SettingsCatalog};
pub use core::read_group;
pub use messages::MESSAGES;
pub use model::{SiteAuditEntry, SiteAuditQuery};
pub use saved_filters::{
    FilterValue, SavedFilter, SavedFilterCreate, SavedFilterQuery, SavedFilterUpdate, SavedList,
    SavedListMeta, SavedLists,
};

/// Outbox event after a group changed: `{group}` (the key only, no values, no actor), dedupe
/// `settings.changed:<group>:<new version>`.
pub const CHANGED_EVENT: &str = "settings.changed";

/// Migrations of the `settings` schema. New databases are built from a baseline that has no fixed
/// group keys or list names.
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
        Migration {
            version: 3,
            name: "audit_append_only",
            sql: include_str!("../migrations/0003_audit_append_only.sql"),
        },
    ],
    // New databases skip the source app's group keys, seeded rows and list CHECKs.
    baseline: Some(kit_db::Baseline {
        upto: 2,
        sql: include_str!("../migrations/baseline_0002.sql"),
    }),
};

/// Permissions this module checks.
pub const PERMISSIONS: &[&str] = &["settings.view", "settings.manage"];

/// Module state: the database, the app's catalog, its saved-filter lists and the optional
/// staff-name lookup.
pub struct Settings<C>(Arc<Inner<C>>);

struct Inner<C> {
    db: Db,
    catalog: C,
    lists: SavedLists,
    users: Option<Arc<dyn UserDirectoryPort>>,
}

impl<C> Clone for Settings<C> {
    fn clone(&self) -> Self {
        Settings(Arc::clone(&self.0))
    }
}

impl<C: SettingsCatalog> Settings<C> {
    /// `lists` are the lists saved filters may belong to; pass the same registry to
    /// `Api::key_component` when the app documents them as a closed enum.
    pub fn new(db: Db, catalog: C, lists: SavedLists) -> Self {
        Settings(Arc::new(Inner {
            db,
            catalog,
            lists,
            users: None,
        }))
    }

    pub(crate) fn keys(&self) -> Vec<&'static str> {
        C::groups().iter().map(|g| C::key(*g)).collect()
    }
}

impl<C> Settings<C> {
    /// Adds the lookup that fills `actor_name` (audit) and `updated_by_name` (groups) in staff
    /// views. Without it those fields are simply absent. Call before cloning.
    ///
    /// # Panics
    /// When the state was already cloned.
    #[must_use]
    pub fn with_user_directory(mut self, users: Arc<dyn UserDirectoryPort>) -> Self {
        #[allow(clippy::expect_used, reason = "a wiring mistake must stop the start")]
        let inner = Arc::get_mut(&mut self.0).expect("with_user_directory before cloning");
        inner.users = Some(users);
        self
    }

    /// The database the module was built with.
    pub fn db(&self) -> &Db {
        &self.0.db
    }

    /// The app's catalog.
    pub fn catalog(&self) -> &C {
        &self.0.catalog
    }

    pub(crate) fn lists(&self) -> &SavedLists {
        &self.0.lists
    }

    pub(crate) fn users(&self) -> Option<&dyn UserDirectoryPort> {
        self.0.users.as_deref()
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
pub fn routes<S, C>() -> Vec<Route<S>>
where
    C: SettingsCatalog,
    Settings<C>: FromRef<S>,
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
            get(public::get::<S, C>),
        )
        .doc(
            "settings",
            "The public part of the site settings; cacheable for a minute, ETag from the versions, 304 on If-None-Match",
        )
        .conditional_get()
        .returns::<C::Public>(200, C::public_example),
        Route::new(
            Method::Get,
            "/api/v1/admin/settings",
            "adminGetSiteSettings",
            Access::Perm("settings.view"),
            get(admin::get_all::<S, C>),
        )
        .doc(
            "admin-settings",
            "Every settings group with its version (send it as If-Match when saving)",
        )
        .describe("Needs settings.view. Read-only; each group carries its `version` and who saved it last (`updated_by_name`). A group whose stored document no longer fits its type is shown with its defaults and named in `broken_groups`; save it with its `version` to repair it.")
        .returns::<admin::AdminView<C::Admin, C::Group>>(200, C::admin_example)
        .errors(GET_ERRORS),
        // Registered before `{group}`: the literal path wins either way, this keeps it readable.
        Route::new(
            Method::Get,
            "/api/v1/admin/settings/audit",
            "adminListSiteSettingsAudit",
            Access::Perm("settings.view"),
            get(admin::audit::<S, C>),
        )
        .doc(
            "admin-settings",
            "Settings change trail (group, actor, before and after); filters group, actor_id",
        )
        .query::<SiteAuditQuery<C::Group>>()
        .returns::<kit_api::Page<SiteAuditEntry<C::Group>>>(200, C::audit_example)
        .errors(AUDIT_ERRORS),
        Route::new(
            Method::Put,
            "/api/v1/admin/settings/{group}",
            "adminPutSiteSettingsGroup",
            Access::Perm("settings.manage"),
            put(admin::put_group::<S, C>),
        )
        .doc(
            "admin-settings",
            "Replace one of the groups the application defines with its whole document; If-Match carries the group version; audited, queues settings.changed. The answer is every group (as in the list, with `broken_groups` when others need a repair), ETag is the new version",
        )
        .body::<C::Body>()
        .returns::<admin::AdminView<C::Admin, C::Group>>(200, C::admin_example)
        .errors(PUT_ERRORS)
        .if_match()
        .dangerous(true),
        // ---- per-staff saved list filters
        Route::new(
            Method::Get,
            "/api/v1/admin/saved-filters",
            "adminListSavedFilters",
            Access::Perm("admin.access"),
            get(saved_filters::list::<S, C>),
        )
        .doc(
            "admin-saved-filters",
            "Your saved filters of one list plus other staff's shared ones (needs the list's view permission); query list = one of the lists the application registers; at most 1,000, your own first",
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
            post(saved_filters::create::<S, C>),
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
            put(saved_filters::update::<S, C>),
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
            delete(saved_filters::delete::<S, C>),
        )
        .doc("admin-saved-filters", "Delete one of your own saved filters")
        .describe("Needs admin.access. Only the owner deletes a filter: another staff member's filter is 404 not_found, the same as an unknown id. The delete is immediate.")
        .no_content()
        .dangerous(false)
        .errors(FILTER_DELETE_ERRORS)
        .no_mcp(),
    ]
}
