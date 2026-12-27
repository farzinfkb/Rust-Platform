//! Content management: articles, pages, FAQ groups, authors, banners and redirects.
//!
//! * Entries of kind `article`, `page`, `faq_group` per locale (`fa`, `ar`, `en`), slug unique
//!   per kind and locale, translations grouped by `translation_group`. Body is raw Markdown:
//!   the API never renders HTML. Every save stores a revision; any revision can be restored.
//! * Status `draft`, `scheduled`, `published`, `archived`. Public: published, or scheduled once
//!   `publish_at` has passed. Going live, leaving live and editing live content need
//!   `cms.publish`, and so do active banners and all redirects, which are live at once, an author of
//!   live content, and a new slug for an entry that has been public; drafts need `cms.edit`; reads
//!   `cms.view`. Updates carry `version` (409).
//! * Authors (E-E-A-T pages), banners per placement and locale, redirects (manual, and created
//!   automatically when the slug of an entry that was public changes). Staff writes to authors,
//!   banners and redirects are audited with the fields before and after ([`AuditService`]), and so are
//!   status changes and the new address of an entry that has been public. The path of an author page
//!   is the site's own, so a new author slug leaves no redirect: enter one by hand.
//! * Public endpoints are cacheable (`ETag`, `If-None-Match`, `Cache-Control`).
//! * Outbox events (kit-jobs): [`PUBLISHED_EVENT`] `cms.published` and [`UNPUBLISHED_EVENT`]
//!   `cms.unpublished`, payload `{entry_id, kind, locale, slug, noindex, version}`, dedupe
//!   `<event>:<id>:<version>`. `cms.published` also has `previous_slug` when a public entry moved.
//!   Scheduled entries enqueue `cms.published` with `run_at = publish_at`, again after every change.
//!   A queued event is not taken back, so a handler asks [`Cms::is_public`] before it acts. For
//!   the host's own consumers (cache purge, search engine notices).
//! * Logs carry database error text only, never content.

mod admin;
mod audit_source;
mod core;
mod entries;
mod messages;
mod model;
mod problems;
mod proposals;
mod public;
mod read;
mod redirects;
mod store;
mod url;
mod util;

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations};

pub use audit_source::AuditService;
pub use messages::MESSAGES;
pub use model::{
    AdminTranslation, AuthorInput, AuthorRef, AuthorUpdate, AuthorView, BannerInput,
    BannerListQuery, BannerUpdate, BannerView, Content, CreateEntry, EntryDetail, EntryListQuery,
    EntrySummary, FaqItem, Kind, Locale, PageOnly, PublicAuthor, PublicBanner, PublicBannerQuery,
    PublicEntry, PublicListQuery, PublicLocaleQuery, PublicMeta, PublicRedirect,
    PublicRedirectQuery, PublicSummary, RedirectInput, RedirectListQuery, RedirectUpdate,
    RedirectView, RestoreRequest, RevisionDetail, RevisionSummary, Sitemap, SitemapItem,
    SitemapQuery, Status, StatusRequest, TranslationRef, UpdateEntry, path_for,
};
pub use proposals::{ARTICLE_DRAFT_KIND, ARTICLE_TEXT_KIND, ProposalService};
pub use read::{ArticleBody, ArticleHead};

/// Outbox event: an entry is public, will be public at `run_at`, or changed while public.
pub const PUBLISHED_EVENT: &str = "cms.published";
/// Outbox event: a public entry went offline (unpublished or archived).
pub const UNPUBLISHED_EVENT: &str = "cms.unpublished";

/// Forward-only migrations of the `cms` Postgres schema, for the app to run through `kit_db`.
pub static MIGRATIONS: ModuleMigrations = ModuleMigrations {
    schema: "cms",
    baseline: None,
    items: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "cover",
            sql: include_str!("../migrations/0002_cover.sql"),
        },
        Migration {
            version: 3,
            name: "cover_alt",
            sql: include_str!("../migrations/0003_cover_alt.sql"),
        },
        Migration {
            version: 4,
            name: "audit",
            sql: include_str!("../migrations/0004_audit.sql"),
        },
        Migration {
            version: 5,
            name: "audit_actor_indexes",
            sql: include_str!("../migrations/0005_audit_actor_indexes.sql"),
        },
        Migration {
            version: 6,
            name: "history_and_order",
            sql: include_str!("../migrations/0006_history_and_order.sql"),
        },
    ],
};

/// Permissions this module checks.
pub const PERMISSIONS: &[&str] = &["cms.view", "cms.edit", "cms.publish"];

/// Module state: the database.
#[derive(Clone)]
pub struct Cms {
    db: Db,
}

impl Cms {
    /// Module state over `db`.
    pub fn new(db: Db) -> Self {
        Cms { db }
    }

    /// The database that holds the `cms` schema.
    pub fn db(&self) -> &Db {
        &self.db
    }
}

const fn err(status: u16, code: &'static str) -> ErrorSpec {
    ErrorSpec { status, code }
}

const LIST_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(422, "validation_failed")];
const NOT_FOUND: &[ErrorSpec] = &[err(404, "not_found")];
const ENTRY_CREATE_ERRORS: &[ErrorSpec] = &[
    err(422, "validation_failed"),
    err(409, "slug_taken"),
    err(409, "translation_exists"),
];
const ENTRY_UPDATE_ERRORS: &[ErrorSpec] = &[
    err(403, "permission_denied"),
    err(404, "not_found"),
    err(409, "version_conflict"),
    err(409, "slug_taken"),
    err(422, "validation_failed"),
];
const STATUS_ERRORS: &[ErrorSpec] = &[
    err(403, "permission_denied"),
    err(404, "not_found"),
    err(409, "version_conflict"),
    err(409, "invalid_status_change"),
    err(422, "validation_failed"),
];
const AUTHOR_CREATE_ERRORS: &[ErrorSpec] = &[err(409, "slug_taken"), err(422, "validation_failed")];
const AUTHOR_UPDATE_ERRORS: &[ErrorSpec] = &[
    err(403, "permission_denied"),
    err(404, "not_found"),
    err(409, "slug_taken"),
    err(409, "version_conflict"),
    err(422, "validation_failed"),
];
const AUTHOR_DELETE_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(409, "author_in_use")];
const BODY_ERRORS: &[ErrorSpec] = &[err(422, "validation_failed")];
const BANNER_CREATE_ERRORS: &[ErrorSpec] =
    &[err(403, "permission_denied"), err(422, "validation_failed")];
/// Deletes of banners and redirects.
const LIVE_DELETE_ERRORS: &[ErrorSpec] = &[err(403, "permission_denied"), err(404, "not_found")];
const BANNER_UPDATE_ERRORS: &[ErrorSpec] = &[
    err(403, "permission_denied"),
    err(404, "not_found"),
    err(409, "version_conflict"),
    err(422, "validation_failed"),
];
const REDIRECT_CREATE_ERRORS: &[ErrorSpec] = &[
    err(403, "permission_denied"),
    err(409, "redirect_exists"),
    err(409, "redirect_loop"),
    err(422, "validation_failed"),
];
const REDIRECT_UPDATE_ERRORS: &[ErrorSpec] = &[
    err(403, "permission_denied"),
    err(404, "not_found"),
    err(409, "redirect_exists"),
    err(409, "redirect_loop"),
    err(409, "version_conflict"),
    err(422, "validation_failed"),
];
const REDIRECT_LOOKUP_ERRORS: &[ErrorSpec] =
    &[err(404, "not_found"), err(422, "validation_failed")];

const ADMIN: &str = "admin-cms";
const PUBLIC: &str = "public-cms";

/// The module's routes.
pub fn routes<S>() -> Vec<Route<S>>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    [
        entry_routes(),
        author_routes(),
        banner_routes(),
        redirect_routes(),
        public_entry_routes(),
        public_site_routes(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Staff: entries and their revisions.
fn entry_routes<S>() -> Vec<Route<S>>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{get, post, put};
    vec![
        // ---- staff: entries
        Route::new(
            Method::Get,
            "/api/v1/admin/cms/entries",
            "adminListCmsEntries",
            Access::Perm("cms.view"),
            get(entries::list::<S>),
        )
        .doc(
            ADMIN,
            "List entries: filter by kind, locale, status, author, translation group, search",
        )
        .query::<EntryListQuery>()
        .returns::<kit_api::Page<EntrySummary>>(200, model::entry_page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Post,
            "/api/v1/admin/cms/entries",
            "adminCreateCmsEntry",
            Access::Perm("cms.edit"),
            post(entries::create_entry::<S>),
        )
        .doc(
            ADMIN,
            "Create a draft entry (optionally as a translation of another entry)",
        )
        .describe(concat!(
            "Requires `cms.edit`. Creates an article, static page or FAQ group as a draft and ",
            "stores its first revision. The content is validated per kind and a slug already used ",
            "in that kind and locale is 409 `slug_taken`. Give `translation_of` (an entry of the ",
            "same kind) to join its translation group; a locale already present there is 409 ",
            "`translation_exists`. Answers 201 with a `Location` header.",
        ))
        .body::<CreateEntry>()
        .returns::<EntryDetail>(201, model::entry_detail_example)
        .errors(ENTRY_CREATE_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/admin/cms/entries/{id}",
            "adminGetCmsEntry",
            Access::Perm("cms.view"),
            get(entries::get::<S>),
        )
        .doc(ADMIN, "One entry with its content, version and translations")
        .describe(concat!(
            "Requires `cms.view`. Returns one entry with its full content, status, current ",
            "version (needed to save or change status) and its translations.",
        ))
        .returns::<EntryDetail>(200, model::entry_detail_example)
        .errors(NOT_FOUND),
        Route::new(
            Method::Put,
            "/api/v1/admin/cms/entries/{id}",
            "adminUpdateCmsEntry",
            Access::Perm("cms.edit"),
            put(entries::update::<S>),
        )
        .doc(
            ADMIN,
            "Save content (stores a revision; a changed slug of a public entry adds a 301); live entries need cms.publish",
        )
        .body::<UpdateEntry>()
        .returns::<EntryDetail>(200, model::entry_detail_example)
        .errors(ENTRY_UPDATE_ERRORS)
        // Reaches a customer or goes public: a person's act.
        .no_mcp(),
        Route::new(
            Method::Post,
            "/api/v1/admin/cms/entries/{id}/status",
            "adminSetCmsEntryStatus",
            Access::Perm("cms.edit"),
            post(entries::set_status::<S>),
        )
        .doc(
            ADMIN,
            "Change status (draft, scheduled with publish_at, published, archived); going live or leaving live needs cms.publish",
        )
        .body::<StatusRequest>()
        .returns::<EntryDetail>(200, model::entry_detail_example)
        .errors(STATUS_ERRORS)
        // Reaches a customer or goes public: a person's act.
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/admin/cms/entries/{id}/revisions",
            "adminListCmsRevisions",
            Access::Perm("cms.view"),
            get(entries::revisions::<S>),
        )
        .doc(ADMIN, "Revisions of an entry, newest first")
        .describe(concat!(
            "Requires `cms.view`. Returns the paged revision history of an entry, newest first, ",
            "with number, title, slug, author of the change and, for a restore, the revision it ",
            "came from.",
        ))
        .query::<PageOnly>()
        .returns::<kit_api::Page<RevisionSummary>>(200, model::revision_page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/admin/cms/entries/{id}/revisions/{number}",
            "adminGetCmsRevision",
            Access::Perm("cms.view"),
            get(entries::revision::<S>),
        )
        .doc(ADMIN, "One revision with its full content")
        .describe(concat!(
            "Requires `cms.view`. Returns one numbered revision of an entry with its full ",
            "content; an unknown entry or number is 404.",
        ))
        .returns::<RevisionDetail>(200, model::revision_detail_example)
        .errors(NOT_FOUND),
        Route::new(
            Method::Post,
            "/api/v1/admin/cms/entries/{id}/revisions/{number}/restore",
            "adminRestoreCmsRevision",
            Access::Perm("cms.edit"),
            post(entries::restore::<S>),
        )
        .doc(
            ADMIN,
            "Restore a revision's content as a new save (status unchanged); live entries need cms.publish",
        )
        .body::<RestoreRequest>()
        .returns::<EntryDetail>(200, model::entry_detail_example)
        .errors(ENTRY_UPDATE_ERRORS)
        // Reaches a customer or goes public: a person's act.
        .no_mcp(),
    ]
}

/// Staff: authors.
fn author_routes<S>() -> Vec<Route<S>>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{delete, get, post, put};
    vec![
        // ---- staff: authors
        Route::new(
            Method::Get,
            "/api/v1/admin/cms/authors",
            "adminListCmsAuthors",
            Access::Perm("cms.view"),
            get(admin::authors::authors_list::<S>),
        )
        .doc(ADMIN, "List authors")
        .describe(concat!(
            "Requires `cms.view`. Returns the paged list of content authors ordered by name. A ",
            "page past the end is 404.",
        ))
        .query::<PageOnly>()
        .returns::<kit_api::Page<AuthorView>>(200, model::author_page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Post,
            "/api/v1/admin/cms/authors",
            "adminCreateCmsAuthor",
            Access::Perm("cms.edit"),
            post(admin::authors::author_create::<S>),
        )
        .doc(ADMIN, "Create an author (name, bio, avatar, slug)")
        .describe(concat!(
            "Requires `cms.edit`. Creates an author with a unique slug, a name (at most 120 ",
            "characters), a bio (at most 2000 characters) and an optional avatar URL. Answers 201 ",
            "with a `Location` header; a slug already used is 409 `slug_taken`. The action is audited.",
        ))
        .body::<AuthorInput>()
        .returns::<AuthorView>(201, model::author_example)
        .errors(AUTHOR_CREATE_ERRORS)
        // Reaches a customer or goes public: a person's act.
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/admin/cms/authors/{id}",
            "adminGetCmsAuthor",
            Access::Perm("cms.view"),
            get(admin::authors::author_get::<S>),
        )
        .doc(ADMIN, "One author")
        .describe(concat!(
            "Requires `cms.view`. Returns one author with its version, which the update call ",
            "needs.",
        ))
        .returns::<AuthorView>(200, model::author_example)
        .errors(NOT_FOUND),
        Route::new(
            Method::Put,
            "/api/v1/admin/cms/authors/{id}",
            "adminUpdateCmsAuthor",
            Access::Perm("cms.edit"),
            put(admin::authors::author_update::<S>),
        )
        .doc(ADMIN, "Update an author")
        .describe(concat!(
            "Requires `cms.edit`, and `cms.publish` for an author of published or scheduled entries. ",
            "Replaces all author fields. The body must carry the current ",
            "`version`; a stale version is 409 `version_conflict` and a slug already used is 409 ",
            "`slug_taken`. Increments the version. The action is audited.",
        ))
        .body::<AuthorUpdate>()
        .returns::<AuthorView>(200, model::author_example)
        .errors(AUTHOR_UPDATE_ERRORS)
        // Reaches a customer or goes public: a person's act.
        .no_mcp(),
        Route::new(
            Method::Delete,
            "/api/v1/admin/cms/authors/{id}",
            "adminDeleteCmsAuthor",
            Access::Perm("cms.edit"),
            delete(admin::authors::author_delete::<S>),
        )
        .doc(ADMIN, "Delete an author who has no entries")
        .describe(concat!(
            "Requires `cms.edit`. Deletes an author. An author who is still set on any entry is ",
            "409 `author_in_use`; an unknown author is 404. The action is audited. Returns 204.",
        ))
        .no_content()
        .errors(AUTHOR_DELETE_ERRORS),
    ]
}

/// Staff: banners.
fn banner_routes<S>() -> Vec<Route<S>>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{delete, get, post, put};
    vec![
        // ---- staff: banners
        Route::new(
            Method::Get,
            "/api/v1/admin/cms/banners",
            "adminListCmsBanners",
            Access::Perm("cms.view"),
            get(admin::banners::banners_list::<S>),
        )
        .doc(ADMIN, "List banners (filter by placement and locale)")
        .describe(concat!(
            "Requires `cms.view`. Returns the paged list of banners of all states, ordered by ",
            "placement, locale and sort order, optionally filtered by `placement` and `locale`.",
        ))
        .query::<BannerListQuery>()
        .returns::<kit_api::Page<BannerView>>(200, model::banner_page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Post,
            "/api/v1/admin/cms/banners",
            "adminCreateCmsBanner",
            Access::Perm("cms.edit"),
            post(admin::banners::banner_create::<S>),
        )
        .doc(ADMIN, "Create a banner")
        .describe(concat!(
            "Requires `cms.edit`. Creates a banner for a placement and locale with an image URL, ",
            "an optional mobile image and link, alt text (at most 200 characters), a sort order ",
            "(0 to 10000), an active flag and an optional active window; `active_until` must be ",
            "after `active_from`. An active banner (the default) also needs `cms.publish`. The ",
            "action is audited. Answers 201 with a `Location` header.",
        ))
        .body::<BannerInput>()
        .returns::<BannerView>(201, model::banner_example)
        .errors(BANNER_CREATE_ERRORS)
        // Reaches a customer or goes public: a person's act.
        .no_mcp(),
        Route::new(
            Method::Get,
            "/api/v1/admin/cms/banners/{id}",
            "adminGetCmsBanner",
            Access::Perm("cms.view"),
            get(admin::banners::banner_get::<S>),
        )
        .doc(ADMIN, "One banner")
        .describe(concat!(
            "Requires `cms.view`. Returns one banner with its version, which the update call ",
            "needs.",
        ))
        .returns::<BannerView>(200, model::banner_example)
        .errors(NOT_FOUND),
        Route::new(
            Method::Put,
            "/api/v1/admin/cms/banners/{id}",
            "adminUpdateCmsBanner",
            Access::Perm("cms.edit"),
            put(admin::banners::banner_update::<S>),
        )
        .doc(ADMIN, "Update a banner")
        .describe(concat!(
            "Requires `cms.edit`. Replaces all banner fields under the same rules as creation. ",
            "The body must carry the current `version`; a stale version is 409 ",
            "`version_conflict`. Increments the version. A banner that is active before or after ",
            "the change also needs `cms.publish`. The action is audited.",
        ))
        .body::<BannerUpdate>()
        .returns::<BannerView>(200, model::banner_example)
        .errors(BANNER_UPDATE_ERRORS)
        // Reaches a customer or goes public: a person's act.
        .no_mcp(),
        Route::new(
            Method::Delete,
            "/api/v1/admin/cms/banners/{id}",
            "adminDeleteCmsBanner",
            Access::Perm("cms.edit"),
            delete(admin::banners::banner_delete::<S>),
        )
        .doc(ADMIN, "Delete a banner")
        .describe(concat!(
            "Requires `cms.edit`, and `cms.publish` for an active banner. Permanently deletes a ",
            "banner; an unknown banner is 404. The action is audited. Returns 204.",
        ))
        .no_content()
        .errors(LIVE_DELETE_ERRORS),
    ]
}

/// Staff: redirects.
fn redirect_routes<S>() -> Vec<Route<S>>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{delete, get, post, put};
    vec![
        // ---- staff: redirects
        Route::new(
            Method::Get,
            "/api/v1/admin/cms/redirects",
            "adminListCmsRedirects",
            Access::Perm("cms.view"),
            get(admin::redirects::redirects_list::<S>),
        )
        .doc(ADMIN, "List redirects (manual and slug-history ones)")
        .describe(concat!(
            "Requires `cms.view`. Returns the paged list of redirects, newest first. `auto` ",
            "selects only the ones created by slug changes (true) or only manual ones (false) and ",
            "`search` matches either path.",
        ))
        .query::<RedirectListQuery>()
        .returns::<kit_api::Page<RedirectView>>(200, model::redirect_page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/admin/cms/redirects/{id}",
            "adminGetCmsRedirect",
            Access::Perm("cms.view"),
            get(admin::redirects::redirect_get::<S>),
        )
        .doc(ADMIN, "One redirect")
        .describe(concat!(
            "Requires `cms.view`. Returns one redirect with its version, which the update call ",
            "needs.",
        ))
        .returns::<RedirectView>(200, model::redirect_example)
        .errors(NOT_FOUND),
        Route::new(
            Method::Post,
            "/api/v1/admin/cms/redirects",
            "adminCreateCmsRedirect",
            Access::Perm("cms.edit"),
            post(admin::redirects::redirect_create::<S>),
        )
        .doc(ADMIN, "Create a manual redirect (301 or 302)")
        .describe(concat!(
            "Requires `cms.edit` and `cms.publish` (a redirect is live at once). Creates a manual ",
            "redirect from a site path to a site path or an https URL with status 301 (default) or 302. The source path is normalized without ",
            "trailing slash. A source that already redirects is 409 `redirect_exists` and a chain ",
            "that would loop is 409 `redirect_loop`. The action is audited. Answers 201 ",
            "with a `Location` header.",
        ))
        .body::<RedirectInput>()
        .returns::<RedirectView>(201, model::redirect_example)
        .errors(REDIRECT_CREATE_ERRORS)
        // Reaches a customer or goes public: a person's act.
        .no_mcp(),
        Route::new(
            Method::Put,
            "/api/v1/admin/cms/redirects/{id}",
            "adminUpdateCmsRedirect",
            Access::Perm("cms.edit"),
            put(admin::redirects::redirect_update::<S>),
        )
        .doc(ADMIN, "Update a redirect (it becomes manual)")
        .describe(concat!(
            "Requires `cms.edit` and `cms.publish`. Replaces source, target and status of a ",
            "redirect under the creation rules, including loop detection, and marks it manual. The body must carry ",
            "the current `version`; a stale version is 409 `version_conflict`. The action is ",
            "audited.",
        ))
        .body::<RedirectUpdate>()
        .returns::<RedirectView>(200, model::redirect_example)
        .errors(REDIRECT_UPDATE_ERRORS)
        // Reaches a customer or goes public: a person's act.
        .no_mcp(),
        Route::new(
            Method::Delete,
            "/api/v1/admin/cms/redirects/{id}",
            "adminDeleteCmsRedirect",
            Access::Perm("cms.edit"),
            delete(admin::redirects::redirect_delete::<S>),
        )
        .doc(ADMIN, "Delete a redirect")
        .describe(concat!(
            "Requires `cms.edit` and `cms.publish`. Permanently deletes a redirect, manual or ",
            "automatic; an unknown redirect is 404. The action is audited. Returns 204.",
        ))
        .no_content()
        .errors(LIVE_DELETE_ERRORS),
    ]
}

/// The entries the public site reads.
fn public_entry_routes<S>() -> Vec<Route<S>>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::get;
    vec![
        Route::new(
            Method::Get,
            "/api/v1/public/articles",
            "publicListArticles",
            Access::Public,
            get(public::articles::<S>),
        )
        .conditional_get()
        .doc(
            PUBLIC,
            "Published articles of a locale, newest first (cacheable, ETag)",
        )
        .describe(concat!(
            "Public, no sign-in. Returns published articles (and scheduled ones whose time has ",
            "passed) of a locale (default `fa`), newest first and paged, optionally only those of ",
            "one author slug. Drafts and archived entries never appear. The answer carries an ",
            "ETag and a short Cache-Control, and a matching `If-None-Match` gives 304.",
        ))
        .query::<PublicListQuery>()
        .returns::<kit_api::Page<PublicSummary>>(200, model::public_page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/public/articles/{slug}",
            "publicGetArticle",
            Access::Public,
            get(public::article::<S>),
        )
        .conditional_get()
        .doc(
            PUBLIC,
            "A published article by slug and locale; drafts are 404 (cacheable, ETag)",
        )
        .query::<PublicLocaleQuery>()
        .returns::<PublicEntry>(200, model::public_entry_example)
        .errors(NOT_FOUND),
        Route::new(
            Method::Get,
            "/api/v1/public/pages/{slug}",
            "publicGetPage",
            Access::Public,
            get(public::page::<S>),
        )
        .conditional_get()
        .doc(
            PUBLIC,
            "A published static page by slug and locale (cacheable, ETag)",
        )
        .describe(concat!(
            "Public, no sign-in. Returns one visible static page by slug and locale (default ",
            "`fa`) with its body, SEO meta and links to its other visible translations. A draft, ",
            "archived or unknown page is 404. Carries an ETag, and `If-None-Match` gives 304.",
        ))
        .query::<PublicLocaleQuery>()
        .returns::<PublicEntry>(200, model::public_entry_example)
        .errors(NOT_FOUND),
        Route::new(
            Method::Get,
            "/api/v1/public/faq-groups",
            "publicListFaqGroups",
            Access::Public,
            get(public::faq_groups::<S>),
        )
        .conditional_get()
        .doc(
            PUBLIC,
            "Published FAQ groups of a locale with their questions (cacheable, ETag)",
        )
        .describe(concat!(
            "Public, no sign-in. Returns the visible FAQ groups of a locale (default `fa`) with ",
            "their questions, ordered by slug and paged. The answer carries an ETag and a short ",
            "Cache-Control, and a matching `If-None-Match` gives 304.",
        ))
        .query::<PublicListQuery>()
        .returns::<kit_api::Page<PublicEntry>>(200, model::public_faq_page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/public/faq-groups/{slug}",
            "publicGetFaqGroup",
            Access::Public,
            get(public::faq_group::<S>),
        )
        .conditional_get()
        .doc(
            PUBLIC,
            "One published FAQ group by slug and locale (cacheable, ETag)",
        )
        .describe(concat!(
            "Public, no sign-in. Returns one visible FAQ group by slug and locale (default `fa`) ",
            "with its questions, SEO meta and links to its other visible translations. A draft, ",
            "archived or unknown group is 404. Carries an ETag, and `If-None-Match` gives 304.",
        ))
        .query::<PublicLocaleQuery>()
        .returns::<PublicEntry>(200, model::public_entry_example)
        .errors(NOT_FOUND),
    ]
}

/// What else the public site reads.
fn public_site_routes<S>() -> Vec<Route<S>>
where
    Cms: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::get;
    vec![
        Route::new(
            Method::Get,
            "/api/v1/public/banners",
            "publicListBanners",
            Access::Public,
            get(public::banners::<S>),
        )
        .conditional_get()
        .doc(
            PUBLIC,
            "Active banners of a placement and locale, in order (cacheable, ETag)",
        )
        .describe(concat!(
            "Public, no sign-in. Returns the banners of one required `placement` and a locale ",
            "(default `fa`) that are active and inside their active window, ordered by sort ",
            "order. The answer carries an ETag and a short Cache-Control, and a matching ",
            "`If-None-Match` gives 304.",
        ))
        .query::<PublicBannerQuery>()
        .returns::<kit_api::Page<PublicBanner>>(200, model::public_banners_example)
        .errors(BODY_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/public/authors",
            "publicListAuthors",
            Access::Public,
            get(public::authors::<S>),
        )
        .conditional_get()
        .doc(
            PUBLIC,
            "Authors with their published article count (cacheable, ETag)",
        )
        .describe(concat!(
            "Public, no sign-in. Returns the paged list of authors ordered by name, each with its ",
            "number of visible articles. The answer carries an ETag and a short Cache-Control, ",
            "and a matching `If-None-Match` gives 304.",
        ))
        .query::<PageOnly>()
        .returns::<kit_api::Page<PublicAuthor>>(200, model::public_authors_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/public/authors/{slug}",
            "publicGetAuthor",
            Access::Public,
            get(public::author::<S>),
        )
        .conditional_get()
        .doc(
            PUBLIC,
            "An author page (cacheable, ETag); list their articles with ?author=",
        )
        .returns::<PublicAuthor>(200, model::public_author_example)
        .errors(NOT_FOUND),
        Route::new(
            Method::Get,
            "/api/v1/public/redirects",
            "publicLookupRedirect",
            Access::Public,
            get(public::redirect::<S>),
        )
        .conditional_get()
        .doc(
            PUBLIC,
            "Where an old path now lives (404 when nowhere; cacheable, ETag)",
        )
        .describe(concat!(
            "Public, no sign-in. Returns where a site path lives now and the status to answer with. ",
            "404 when nothing redirects from it, when a public page answers there itself, or when ",
            "the target is an entry that is not public.",
        ))
        .query::<PublicRedirectQuery>()
        .returns::<PublicRedirect>(200, model::public_redirect_example)
        .errors(REDIRECT_LOOKUP_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/public/sitemap",
            "publicSitemapFeed",
            Access::Public,
            get(public::sitemap::<S>),
        )
        .conditional_get()
        .doc(
            PUBLIC,
            "Slug and lastmod of every public, indexable entry per locale (cacheable, ETag)",
        )
        .describe(concat!(
            "Public, no sign-in. Returns path, slug and last-modified time of every visible entry ",
            "that is not marked noindex, for articles and pages unless `kind` selects one kind, ",
            "optionally for one locale, up to 50000 items. Carries an ETag, and `If-None-Match` ",
            "gives 304.",
        ))
        .query::<SitemapQuery>()
        .returns::<Sitemap>(200, model::sitemap_example)
        .errors(BODY_ERRORS),
    ]
}
