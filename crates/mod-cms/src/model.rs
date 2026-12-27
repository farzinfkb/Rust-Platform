//! API types: enums, requests and views, plus the examples the OpenAPI document carries.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The default of an `active` flag left out of a request.
fn yes() -> bool {
    true
}

macro_rules! string_enum {
    ($(#[$m:meta])* $name:ident $(as $schema:literal)? {
        $($(#[$vm:meta])* $var:ident => $s:literal),+ $(,)?
    }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "snake_case")]
        $(#[schemars(rename = $schema)])?
        pub enum $name { $($(#[$vm])* $var),+ }

        impl $name {
            /// Every value.
            pub const ALL: &'static [$name] = &[$($name::$var),+];

            /// The stored and serialized form.
            pub fn as_str(self) -> &'static str {
                match self { $($name::$var => $s),+ }
            }

            /// The value stored as `s`; `None` for anything else.
            pub fn parse(s: &str) -> Option<$name> {
                Self::ALL.iter().copied().find(|v| v.as_str() == s)
            }
        }
    };
}

string_enum! {
    /// What an entry is.
    Kind as "CmsEntryKind" {
        /// A dated text with an author.
        Article => "article",
        /// A standing page, such as "about us".
        Page => "page",
        /// A list of questions and answers.
        FaqGroup => "faq_group"
    }
}

string_enum! {
    /// Content locale; `fa` is served at the site root, `ar` and `en` under `/ar`, `/en`.
    Locale {
        /// Persian.
        Fa => "fa",
        /// Arabic.
        Ar => "ar",
        /// English.
        En => "en"
    }
}

string_enum! {
    /// Entry status. Visible on the public API: `published`, and `scheduled` once its
    /// `publish_at` has passed.
    Status {
        /// Being written; never public.
        Draft => "draft",
        /// Goes public at its `publish_at`.
        Scheduled => "scheduled",
        /// Public.
        Published => "published",
        /// Taken off the site and kept.
        Archived => "archived"
    }
}

impl Status {
    /// Statuses that are, or will without further action become, public.
    pub fn is_live(self) -> bool {
        matches!(self, Status::Published | Status::Scheduled)
    }
}

/// Site path of an entry, as the storefront routes it (decoded, no trailing slash).
pub fn path_for(kind: Kind, locale: Locale, slug: &str) -> String {
    let lang = match locale {
        Locale::Fa => "",
        Locale::Ar => "/ar",
        Locale::En => "/en",
    };
    let seg = match kind {
        Kind::Article => "blog",
        Kind::Page => "pages",
        Kind::FaqGroup => "faq",
    };
    format!("{lang}/{seg}/{slug}")
}

// ------------------------------------------------------------------ content

/// One question of a `faq_group`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CmsFaqItem")]
pub struct FaqItem {
    /// 1 to 300 characters.
    pub question: String,
    /// Markdown, 1 to 5000 characters.
    pub answer: String,
}

/// The editable part of an entry; revisions store exactly this.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Content {
    /// Unique per kind and locale. Lowercase Latin letters, digits, hyphen, Persian/Arabic
    /// letters; 1 to 120 characters; no leading, trailing or doubled hyphen.
    pub slug: String,
    /// 1 to 200 characters.
    pub title: String,
    /// Up to 500 characters.
    #[serde(default)]
    pub excerpt: String,
    /// Raw Markdown, up to 200000 characters. The API never renders it.
    #[serde(default)]
    pub body: String,
    /// `faq_group` only (up to 100 items); must be empty for other kinds.
    #[serde(default)]
    pub faq_items: Vec<FaqItem>,
    /// Up to 120 characters.
    #[serde(default)]
    pub meta_title: Option<String>,
    /// Up to 320 characters.
    #[serde(default)]
    pub meta_description: Option<String>,
    /// `https://...` or a site-relative path.
    #[serde(default)]
    pub canonical_url: Option<String>,
    /// Asks search engines not to list the page.
    #[serde(default)]
    pub noindex: bool,
    /// `https://...` or a site-relative path.
    #[serde(default)]
    pub og_image_url: Option<String>,
    /// Featured image: `https://...` or a site-relative path. Clients fall back to
    /// `og_image_url` when it is absent.
    #[serde(default)]
    pub cover_image_url: Option<String>,
    /// Alt text of the featured image (up to 200 characters).
    #[serde(default)]
    pub cover_image_alt: Option<String>,
    /// An existing author.
    #[serde(default)]
    pub author_id: Option<Uuid>,
}

// ------------------------------------------------------------------ requests

/// A new entry; it starts as a draft.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CreateEntry {
    /// What the entry is.
    pub kind: Kind,
    /// Content locale.
    pub locale: Locale,
    /// Id of an entry this one translates (same kind, other locale): joins its translation group.
    #[serde(default)]
    pub translation_of: Option<Uuid>,
    /// Its first content.
    pub content: Content,
}

/// A save of an entry.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct UpdateEntry {
    /// The version the client edited; another value answers 409 `version_conflict`.
    pub version: i32,
    /// Replaces the whole content.
    pub content: Content,
}

/// Moves an entry to another status.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(rename = "CmsStatusRequest")]
pub struct StatusRequest {
    /// The version the client read; another value answers 409 `version_conflict`.
    pub version: i32,
    /// The status to move to.
    pub status: Status,
    /// Required (in the future) for `scheduled`, ignored otherwise.
    #[serde(default)]
    pub publish_at: Option<DateTime<Utc>>,
}

/// Brings back the content of an older revision.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(rename = "CmsRestoreRequest")]
pub struct RestoreRequest {
    /// The entry's current version as the client read it; another value answers 409 `version_conflict`.
    pub version: i32,
}

/// Filters of the staff entry list.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct EntryListQuery {
    /// 1-based page number.
    pub page: Option<u32>,
    /// Items per page, 1 to 100 (default 20).
    pub page_size: Option<u32>,
    /// Only this kind.
    pub kind: Option<Kind>,
    /// Only this locale.
    pub locale: Option<Locale>,
    /// Only this status.
    pub status: Option<Status>,
    /// Only this author's.
    pub author_id: Option<Uuid>,
    /// Only the translations of one entry.
    pub translation_group: Option<Uuid>,
    /// Substring of the title or slug.
    pub search: Option<String>,
    /// `-updated_at` (default), `updated_at`, `-created_at`, `created_at`, `title`.
    pub ordering: Option<String>,
}

/// Paging without filters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(rename = "CmsPageOnly")]
pub struct PageOnly {
    /// 1-based page number.
    pub page: Option<u32>,
    /// Items per page, 1 to 100 (default 20).
    pub page_size: Option<u32>,
}

/// A new author.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct AuthorInput {
    /// Same charset as entry slugs.
    pub slug: String,
    /// 1 to 120 characters.
    pub name: String,
    /// Up to 2000 characters, plain text or Markdown (never rendered here).
    #[serde(default)]
    pub bio: String,
    /// `https://...` or a site-relative path.
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// Replaces every field of an author; the rules are those of a new one.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct AuthorUpdate {
    /// The version the client read; another value answers 409 `version_conflict`.
    pub version: i32,
    /// Same charset as entry slugs.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// Plain text or Markdown; may be empty.
    #[serde(default)]
    pub bio: String,
    /// Picture of the author.
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// A new banner.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct BannerInput {
    /// Lowercase letters, digits and underscore, e.g. `home_main`, `home_second`.
    pub placement: String,
    /// Content locale.
    pub locale: Locale,
    /// `https://...` or a site-relative path.
    pub image_url: String,
    /// Another picture for small screens; same rules as `image_url`.
    #[serde(default)]
    pub mobile_image_url: Option<String>,
    /// Where a click leads; same rules as `image_url`.
    #[serde(default)]
    pub link_url: Option<String>,
    /// Alternative text, up to 200 characters.
    #[serde(default)]
    pub alt: String,
    /// Ascending; 0 to 10000.
    #[serde(default)]
    pub sort_order: i32,
    /// Default `true`. An active banner needs `cms.publish`.
    #[serde(default = "yes")]
    pub active: bool,
    /// Not shown before this moment.
    #[serde(default)]
    pub active_from: Option<DateTime<Utc>>,
    /// Not shown from this moment on; after `active_from`.
    #[serde(default)]
    pub active_until: Option<DateTime<Utc>>,
}

/// Replaces every field of a banner; the rules are those of a new one.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct BannerUpdate {
    /// The version the client read; another value answers 409 `version_conflict`.
    pub version: i32,
    /// Where on the site it goes.
    pub placement: String,
    /// Content locale.
    pub locale: Locale,
    /// The picture.
    pub image_url: String,
    /// The picture for small screens; absent means `image_url`.
    #[serde(default)]
    pub mobile_image_url: Option<String>,
    /// Where a click leads.
    #[serde(default)]
    pub link_url: Option<String>,
    /// Alternative text.
    #[serde(default)]
    pub alt: String,
    /// Position within its placement, ascending.
    #[serde(default)]
    pub sort_order: i32,
    /// Default `true`. A banner that is or becomes active needs `cms.publish`.
    #[serde(default = "yes")]
    pub active: bool,
    /// Not shown before this moment.
    #[serde(default)]
    pub active_from: Option<DateTime<Utc>>,
    /// Not shown from this moment on.
    #[serde(default)]
    pub active_until: Option<DateTime<Utc>>,
}

impl BannerUpdate {
    pub(crate) fn input(self) -> (i32, BannerInput) {
        (
            self.version,
            BannerInput {
                placement: self.placement,
                locale: self.locale,
                image_url: self.image_url,
                mobile_image_url: self.mobile_image_url,
                link_url: self.link_url,
                alt: self.alt,
                sort_order: self.sort_order,
                active: self.active,
                active_from: self.active_from,
                active_until: self.active_until,
            },
        )
    }
}

/// Filters of the staff banner list.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct BannerListQuery {
    /// 1-based page number.
    pub page: Option<u32>,
    /// Items per page, 1 to 100 (default 20).
    pub page_size: Option<u32>,
    /// Only this placement.
    pub placement: Option<String>,
    /// Only this locale.
    pub locale: Option<Locale>,
}

/// A new redirect.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct RedirectInput {
    /// Site path starting with `/` (no query or fragment); stored without trailing slash.
    pub from_path: String,
    /// Site-relative path or an `https://` URL.
    pub to_path: String,
    /// 301 (default) or 302.
    #[serde(default)]
    pub status_code: Option<i32>,
}

/// Replaces every field of a redirect; the rules are those of a new one.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct RedirectUpdate {
    /// The version the client read; another value answers 409 `version_conflict`.
    pub version: i32,
    /// Site path starting with `/` (no query or fragment).
    pub from_path: String,
    /// Site-relative path or an `https://` URL.
    pub to_path: String,
    /// 301 (default) or 302.
    #[serde(default)]
    pub status_code: Option<i32>,
}

/// Filters of the staff redirect list.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct RedirectListQuery {
    /// 1-based page number.
    pub page: Option<u32>,
    /// Items per page, 1 to 100 (default 20).
    pub page_size: Option<u32>,
    /// `true`: only redirects created by slug changes; `false`: only manual ones.
    pub auto: Option<bool>,
    /// Substring of either path.
    pub search: Option<String>,
}

/// Public queries.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(rename = "CmsPublicListQuery")]
pub struct PublicListQuery {
    /// 1-based page number.
    pub page: Option<u32>,
    /// Items per page, 1 to 100 (default 20).
    pub page_size: Option<u32>,
    /// `fa` (default), `ar`, `en`.
    pub locale: Option<Locale>,
    /// Articles only: author slug.
    pub author: Option<String>,
}

/// Picks the locale of a public answer.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct PublicLocaleQuery {
    /// `fa` (default), `ar`, `en`.
    pub locale: Option<Locale>,
}

/// Picks the banners of one place on the site.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct PublicBannerQuery {
    /// Placement name, required.
    pub placement: String,
    /// `fa` (default), `ar`, `en`.
    pub locale: Option<Locale>,
}

/// Looks one path up.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct PublicRedirectQuery {
    /// The requested site path, e.g. `/blog/old-slug`.
    pub path: String,
}

/// Narrows the sitemap.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SitemapQuery {
    /// Only this locale; default all.
    pub locale: Option<Locale>,
    /// `article`, `page` or `faq_group`; default articles and pages.
    pub kind: Option<Kind>,
}

// ------------------------------------------------------------------ admin views

/// An entry in the staff list.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct EntrySummary {
    /// Stable id.
    pub id: Uuid,
    /// What the entry is.
    pub kind: Kind,
    /// Content locale.
    pub locale: Locale,
    /// Shared by the translations of one entry.
    pub translation_group: Uuid,
    /// Last part of the site path.
    pub slug: String,
    /// Site path (decoded, no trailing slash).
    pub path: String,
    /// Title.
    pub title: String,
    /// Entry status.
    pub status: Status,
    /// When a scheduled entry goes public.
    pub publish_at: Option<DateTime<Utc>>,
    /// When it first went public.
    pub published_at: Option<DateTime<Utc>>,
    /// The author shown with it.
    pub author_id: Option<Uuid>,
    /// Grows with every save; send it back with an update.
    pub version: i32,
    /// When it was created.
    pub created_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
}

/// Another locale of an entry, as staff see it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AdminTranslation {
    /// Stable id.
    pub id: Uuid,
    /// Content locale.
    pub locale: Locale,
    /// Last part of the site path.
    pub slug: String,
    /// Entry status.
    pub status: Status,
}

/// An entry with its content.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct EntryDetail {
    /// Stable id.
    pub id: Uuid,
    /// What the entry is.
    pub kind: Kind,
    /// Content locale.
    pub locale: Locale,
    /// Shared by the translations of one entry.
    pub translation_group: Uuid,
    /// Site path (decoded, no trailing slash).
    pub path: String,
    /// Entry status.
    pub status: Status,
    /// When a scheduled entry goes public.
    pub publish_at: Option<DateTime<Utc>>,
    /// When it first went public.
    pub published_at: Option<DateTime<Utc>>,
    /// Send back with every change (409 `version_conflict` when stale).
    pub version: i32,
    /// The staff member who created it.
    pub created_by: Uuid,
    /// The staff member who last changed it.
    pub updated_by: Uuid,
    /// When it was created.
    pub created_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
    /// The editable part.
    pub content: Content,
    /// The other locales of this entry.
    pub translations: Vec<AdminTranslation>,
}

/// One save of an entry.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "CmsRevisionSummary")]
pub struct RevisionSummary {
    /// Number of the revision within its entry, from 1.
    pub number: i32,
    /// Title at that save.
    pub title: String,
    /// Slug at that save.
    pub slug: String,
    /// Who saved it.
    pub created_by: Uuid,
    /// When it was saved.
    pub created_at: DateTime<Utc>,
    /// Set when this revision came from restoring an older one.
    pub restored_from: Option<i32>,
    /// A text proposed for a live article: kept to be restored, never the content of the entry.
    pub proposed: bool,
}

/// One save of an entry with its content.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "CmsRevisionDetail")]
pub struct RevisionDetail {
    /// Number of the revision within its entry, from 1.
    pub number: i32,
    /// Who saved it.
    pub created_by: Uuid,
    /// When it was saved.
    pub created_at: DateTime<Utc>,
    /// The revision this one brought back.
    pub restored_from: Option<i32>,
    /// A text proposed for a live article: kept to be restored, never the content of the entry.
    pub proposed: bool,
    /// The content as it was saved.
    pub content: Content,
}

/// An author, as staff see it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AuthorView {
    /// Stable id.
    pub id: Uuid,
    /// Part of the author page's path.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// Plain text or Markdown; may be empty.
    pub bio: String,
    /// Picture of the author.
    pub avatar_url: Option<String>,
    /// Grows with every save; send it back with an update.
    pub version: i32,
    /// When it was created.
    pub created_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
}

/// A banner, as staff see it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct BannerView {
    /// Stable id.
    pub id: Uuid,
    /// Where on the site it goes.
    pub placement: String,
    /// Content locale.
    pub locale: Locale,
    /// The picture.
    pub image_url: String,
    /// The picture for small screens; absent means `image_url`.
    pub mobile_image_url: Option<String>,
    /// Where a click leads.
    pub link_url: Option<String>,
    /// Alternative text.
    pub alt: String,
    /// Position within its placement, ascending.
    pub sort_order: i32,
    /// Switched on by staff.
    pub active: bool,
    /// Not shown before this moment.
    pub active_from: Option<DateTime<Utc>>,
    /// Not shown from this moment on.
    pub active_until: Option<DateTime<Utc>>,
    /// Grows with every save; send it back with an update.
    pub version: i32,
    /// When it was created.
    pub created_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
}

/// A redirect, as staff see it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RedirectView {
    /// Stable id.
    pub id: Uuid,
    /// The old site path.
    pub from_path: String,
    /// Site-relative path or an `https://` URL.
    pub to_path: String,
    /// 301 or 302.
    pub status_code: i32,
    /// True when created by a slug change.
    pub auto: bool,
    /// The entry whose slug change made it, also after an edit by hand; absent for one entered by hand.
    pub entry_id: Option<Uuid>,
    /// Grows with every save; send it back with an update.
    pub version: i32,
    /// When it was created.
    pub created_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
}

// ------------------------------------------------------------------ public views

/// The author shown with an entry.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AuthorRef {
    /// Part of the author page's path.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// Picture of the author.
    pub avatar_url: Option<String>,
}

/// An entry in a public list.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublicSummary {
    /// Stable id.
    pub id: Uuid,
    /// Content locale.
    pub locale: Locale,
    /// Last part of the site path.
    pub slug: String,
    /// Site path (decoded, no trailing slash).
    pub path: String,
    /// Title.
    pub title: String,
    /// Short summary; may be empty.
    pub excerpt: String,
    /// Who wrote it.
    pub author: Option<AuthorRef>,
    /// Picture for link previews.
    pub og_image_url: Option<String>,
    /// Featured image.
    pub cover_image_url: Option<String>,
    /// Alternative text of the featured image.
    pub cover_image_alt: Option<String>,
    /// When it first went public.
    pub published_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
}

/// What the head of a public page needs; an absent field has no value of its own.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublicMeta {
    /// Title for search engines.
    pub title: Option<String>,
    /// Description for search engines.
    pub description: Option<String>,
    /// The address search engines should list instead.
    pub canonical_url: Option<String>,
    /// Asks search engines not to list the page.
    pub noindex: bool,
    /// Picture for link previews.
    pub og_image_url: Option<String>,
    /// Featured image.
    pub cover_image_url: Option<String>,
    /// Alternative text of the featured image.
    pub cover_image_alt: Option<String>,
}

/// A published translation, for hreflang.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TranslationRef {
    /// Content locale.
    pub locale: Locale,
    /// Last part of the site path.
    pub slug: String,
    /// Site path (decoded, no trailing slash).
    pub path: String,
}

/// A public entry with its content.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublicEntry {
    /// Stable id.
    pub id: Uuid,
    /// What the entry is.
    pub kind: Kind,
    /// Content locale.
    pub locale: Locale,
    /// Last part of the site path.
    pub slug: String,
    /// Site path (decoded, no trailing slash).
    pub path: String,
    /// Title.
    pub title: String,
    /// Short summary; may be empty.
    pub excerpt: String,
    /// Raw Markdown: the site renders and sanitizes it.
    pub body: String,
    /// Questions of a `faq_group`; empty for other kinds.
    pub faq_items: Vec<FaqItem>,
    /// What the page head needs.
    pub meta: PublicMeta,
    /// Who wrote it.
    pub author: Option<AuthorRef>,
    /// When it first went public.
    pub published_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
    /// Other published locales of the same content.
    pub translations: Vec<TranslationRef>,
}

/// A banner shown right now.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublicBanner {
    /// Where on the site it goes.
    pub placement: String,
    /// Content locale.
    pub locale: Locale,
    /// The picture.
    pub image_url: String,
    /// The picture for small screens; absent means `image_url`.
    pub mobile_image_url: Option<String>,
    /// Where a click leads.
    pub link_url: Option<String>,
    /// Alternative text.
    pub alt: String,
    /// Position within its placement, ascending.
    pub sort_order: i32,
}

/// An author page.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublicAuthor {
    /// Part of the author page's path.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// Plain text or Markdown; may be empty.
    pub bio: String,
    /// Picture of the author.
    pub avatar_url: Option<String>,
    /// Published articles by this author, all locales.
    pub article_count: i64,
    /// The languages with at least one published article, sorted.
    pub locales: Vec<Locale>,
}

/// Where a path moved to.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublicRedirect {
    /// The old site path.
    pub from_path: String,
    /// Site-relative path or an `https://` URL.
    pub to_path: String,
    /// 301 or 302.
    pub status_code: i32,
}

/// One address of the sitemap.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SitemapItem {
    /// What the entry is.
    pub kind: Kind,
    /// Content locale.
    pub locale: Locale,
    /// Last part of the site path.
    pub slug: String,
    /// Site path (decoded, no trailing slash).
    pub path: String,
    /// Last content change (or the scheduled time, if later).
    pub lastmod: DateTime<Utc>,
    /// Entries sharing this id are translations of each other (hreflang).
    pub translation_group: Uuid,
}

/// The public addresses of the site.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Sitemap {
    /// The addresses.
    pub items: Vec<SitemapItem>,
}

// ------------------------------------------------------------------ examples

const E_ID: &str = "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b6a01";
const G_ID: &str = "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b6a02";
const A_ID: &str = "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b6a03";
const U_ID: &str = "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b6a04";
const B_ID: &str = "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b6a05";
const R_ID: &str = "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b6a06";

fn content_json() -> Value {
    json!({
        "slug": "how-to-buy-gift-cards", "title": "How to buy gift cards",
        "excerpt": "A short guide.", "body": "# Hello\n\nMarkdown **text**.", "faq_items": [],
        "meta_title": null, "meta_description": "Buying gift cards step by step.",
        "canonical_url": null, "noindex": false, "og_image_url": "https://cdn.example.com/og.png",
        "cover_image_url": "https://cdn.example.com/cover.webp",
        "cover_image_alt": "Cover", "author_id": A_ID
    })
}

pub(crate) fn entry_detail_example() -> Value {
    json!({
        "id": E_ID, "kind": "article", "locale": "en", "translation_group": G_ID,
        "path": "/en/blog/how-to-buy-gift-cards", "status": "draft", "publish_at": null,
        "published_at": null, "version": 1, "created_by": U_ID, "updated_by": U_ID,
        "created_at": "2026-12-13T10:00:00Z", "updated_at": "2026-12-13T10:00:00Z",
        "content": content_json(),
        "translations": [{"id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b6a07", "locale": "fa",
                          "slug": "خرید-گیفت-کارت", "status": "published"}]
    })
}

fn entry_summary_json() -> Value {
    json!({
        "id": E_ID, "kind": "article", "locale": "en", "translation_group": G_ID,
        "slug": "how-to-buy-gift-cards", "path": "/en/blog/how-to-buy-gift-cards",
        "title": "How to buy gift cards", "status": "published", "publish_at": null,
        "published_at": "2026-12-13T10:00:00Z", "author_id": A_ID, "version": 3,
        "created_at": "2026-12-13T09:00:00Z", "updated_at": "2026-12-13T10:30:00Z"
    })
}

pub(crate) fn entry_page_example() -> Value {
    json!({"results": [entry_summary_json()], "count": 1})
}

pub(crate) fn revision_page_example() -> Value {
    json!({"results": [{"number": 2, "title": "How to buy gift cards", "slug": "how-to-buy-gift-cards",
        "created_by": U_ID, "created_at": "2026-12-13T10:30:00Z", "restored_from": null, "proposed": false}],
        "count": 1})
}

pub(crate) fn revision_detail_example() -> Value {
    json!({"number": 2, "created_by": U_ID, "created_at": "2026-12-13T10:30:00Z",
           "restored_from": null, "proposed": false, "content": content_json()})
}

fn author_json() -> Value {
    json!({"id": A_ID, "slug": "sara-ahmadi", "name": "Sara Ahmadi", "bio": "Payments editor.",
           "avatar_url": "https://cdn.example.com/sara.jpg", "version": 1,
           "created_at": "2026-12-13T09:00:00Z", "updated_at": "2026-12-13T09:00:00Z"})
}

pub(crate) fn author_example() -> Value {
    author_json()
}

pub(crate) fn author_page_example() -> Value {
    json!({"results": [author_json()], "count": 1})
}

fn banner_json() -> Value {
    json!({"id": B_ID, "placement": "home_main", "locale": "fa",
           "image_url": "https://cdn.example.com/banner.webp",
           "mobile_image_url": "https://cdn.example.com/banner-m.webp", "link_url": "/shop",
           "alt": "Special offer", "sort_order": 0, "active": true, "active_from": null,
           "active_until": null, "version": 1, "created_at": "2026-12-13T09:00:00Z",
           "updated_at": "2026-12-13T09:00:00Z"})
}

pub(crate) fn banner_example() -> Value {
    banner_json()
}

pub(crate) fn banner_page_example() -> Value {
    json!({"results": [banner_json()], "count": 1})
}

fn redirect_json() -> Value {
    json!({"id": R_ID, "from_path": "/blog/old-slug", "to_path": "/blog/new-slug",
           "status_code": 301, "auto": true, "entry_id": E_ID, "version": 1,
           "created_at": "2026-12-13T09:00:00Z", "updated_at": "2026-12-13T09:00:00Z"})
}

pub(crate) fn redirect_example() -> Value {
    redirect_json()
}

pub(crate) fn redirect_page_example() -> Value {
    json!({"results": [redirect_json()], "count": 1})
}

fn public_summary_json() -> Value {
    json!({"id": E_ID, "locale": "en", "slug": "how-to-buy-gift-cards",
           "path": "/en/blog/how-to-buy-gift-cards", "title": "How to buy gift cards",
           "excerpt": "A short guide.",
           "author": {"slug": "sara-ahmadi", "name": "Sara Ahmadi", "avatar_url": null},
           "og_image_url": "https://cdn.example.com/og.png",
           "cover_image_url": "https://cdn.example.com/cover.webp",
           "published_at": "2026-12-13T10:00:00Z", "updated_at": "2026-12-13T10:30:00Z"})
}

pub(crate) fn public_page_example() -> Value {
    json!({"results": [public_summary_json()], "count": 1})
}

pub(crate) fn public_entry_example() -> Value {
    json!({"id": E_ID, "kind": "article", "locale": "en", "slug": "how-to-buy-gift-cards",
           "path": "/en/blog/how-to-buy-gift-cards", "title": "How to buy gift cards",
           "excerpt": "A short guide.", "body": "# Hello\n\nMarkdown **text**.", "faq_items": [],
           "meta": {"title": null, "description": "Buying gift cards step by step.",
                    "canonical_url": null, "noindex": false,
                    "og_image_url": "https://cdn.example.com/og.png",
                    "cover_image_url": "https://cdn.example.com/cover.webp"},
           "author": {"slug": "sara-ahmadi", "name": "Sara Ahmadi", "avatar_url": null},
           "published_at": "2026-12-13T10:00:00Z", "updated_at": "2026-12-13T10:30:00Z",
           "translations": [{"locale": "fa", "slug": "خرید-گیفت-کارت",
                             "path": "/blog/خرید-گیفت-کارت"}]})
}

pub(crate) fn public_faq_page_example() -> Value {
    json!({"results": [{"id": E_ID, "kind": "faq_group", "locale": "en", "slug": "payments",
        "path": "/en/faq/payments", "title": "Payments", "excerpt": "", "body": "",
        "faq_items": [{"question": "How do I pay?", "answer": "By card or from your wallet."}],
        "meta": {"title": null, "description": null, "canonical_url": null, "noindex": false,
                 "og_image_url": null, "cover_image_url": null, "cover_image_alt": null},
        "author": null, "published_at": "2026-12-13T10:00:00Z", "updated_at": "2026-12-13T10:30:00Z",
        "translations": []}], "count": 1})
}

pub(crate) fn public_banners_example() -> Value {
    json!({"results": [{"placement": "home_main", "locale": "fa",
        "image_url": "https://cdn.example.com/banner.webp",
        "mobile_image_url": "https://cdn.example.com/banner-m.webp", "link_url": "/shop",
        "alt": "Special offer", "sort_order": 0}], "count": 1})
}

fn public_author_json() -> Value {
    json!({"slug": "sara-ahmadi", "name": "Sara Ahmadi", "bio": "Payments editor.",
           "avatar_url": "https://cdn.example.com/sara.jpg", "article_count": 12,
           "locales": ["en", "fa"]})
}

pub(crate) fn public_author_example() -> Value {
    public_author_json()
}

pub(crate) fn public_authors_example() -> Value {
    json!({"results": [public_author_json()], "count": 1})
}

pub(crate) fn public_redirect_example() -> Value {
    json!({"from_path": "/blog/old-slug", "to_path": "/blog/new-slug", "status_code": 301})
}

pub(crate) fn sitemap_example() -> Value {
    json!({"items": [{"kind": "article", "locale": "en", "slug": "how-to-buy-gift-cards",
        "path": "/en/blog/how-to-buy-gift-cards", "lastmod": "2026-12-13T10:30:00Z",
        "translation_group": G_ID}]})
}
