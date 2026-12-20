//! API types: the three setting groups, their staff and public views, the audit trail.
//!
//! Every optional value defaults to empty (empty text, `None`, `false`, no links): the module
//! never invents a business value. Requests reject unknown fields.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_money::Money;
use ports::media::PublicMedia;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A text in the three site locales. Empty means "not set" (clients fall back to another
/// locale).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct LocalizedText {
    pub fa: String,
    pub en: String,
    pub ar: String,
}

impl LocalizedText {
    pub fn is_empty(&self) -> bool {
        self.fa.is_empty() && self.en.is_empty() && self.ar.is_empty()
    }
}

/// Where a social link points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SocialKind {
    Telegram,
    Instagram,
    Whatsapp,
    X,
    Youtube,
    Linkedin,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SocialLink {
    pub kind: SocialKind,
    /// `https://` only, at most 500 characters, no credentials.
    pub url: String,
}

// ------------------------------------------------------------------ groups

/// Brand: names and tagline per locale, and the logo and favicon as media ids (must be ready
/// public images when saved, see decisions §42; the resolved URLs are in [`SiteBrandOut`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SiteBrand {
    /// Site name, at most 80 characters per locale, one line.
    pub site_name: LocalizedText,
    /// Short tagline, at most 160 characters per locale, one line.
    pub tagline: LocalizedText,
    pub logo_media_id: Option<Uuid>,
    pub favicon_media_id: Option<Uuid>,
    /// Legal (registered) name per locale, at most 160 characters, one line. Absent when unset.
    #[serde(skip_serializing_if = "LocalizedText::is_empty")]
    pub legal_name: LocalizedText,
    /// Public domains of the site, at most 10 lower-case host names (no scheme, port or path);
    /// the first is the canonical one (decisions §13). Absent when none are set.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    /// Display name of the e-mail sender per locale (`From` name), at most 80 characters, one
    /// line, none of `<`, `>`, `"`. Read by the mailer when set; else `MAIL_FROM_NAME`.
    #[serde(skip_serializing_if = "LocalizedText::is_empty")]
    pub email_sender_name: LocalizedText,
    /// Address the site's mail says it comes from (lower-cased). **Informational:** the mailer
    /// keeps using `MAIL_FROM`, because SPF and DKIM are bound to that address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_sender_address: Option<String>,
    /// Sign-off (the brand's SMS signature) appended to SMS texts per locale, at most 40 characters, one line.
    #[serde(skip_serializing_if = "LocalizedText::is_empty")]
    pub sms_sign_off: LocalizedText,
}

/// The brand as returned to clients: the stored document plus the URLs derived from the media ids
/// (read-only; never sent in a `PUT`). A URL is absent when the media module is not wired, the
/// id is unset, or the object is not a ready public one (private, pending, deleted, unknown).
///
/// `Deserialize` with defaults only so the generated schema keeps every field optional exactly
/// like [`SiteBrand`] (clients' existing brand types stay assignable).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SiteBrandOut {
    pub site_name: LocalizedText,
    pub tagline: LocalizedText,
    pub logo_media_id: Option<Uuid>,
    pub favicon_media_id: Option<Uuid>,
    /// Permanent URL of the logo; absent when it cannot be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo_url: Option<String>,
    /// Permanent URL of the favicon; absent when it cannot be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favicon_url: Option<String>,
    /// Pixel width of the logo; absent unless the media module knows it (it does not decode
    /// images today, so this is normally absent).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo_width: Option<u32>,
    /// Pixel height of the logo; absent unless known, like `logo_width`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo_height: Option<u32>,
    /// MIME type of the favicon (`image/png`, `image/x-icon`, ...); absent when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favicon_type: Option<String>,
    /// See [`SiteBrand::legal_name`]; absent when unset.
    #[serde(skip_serializing_if = "LocalizedText::is_empty")]
    pub legal_name: LocalizedText,
    /// See [`SiteBrand::domains`]; absent when none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    /// See [`SiteBrand::email_sender_name`]; absent when unset.
    #[serde(skip_serializing_if = "LocalizedText::is_empty")]
    pub email_sender_name: LocalizedText,
    /// See [`SiteBrand::email_sender_address`]; absent when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_sender_address: Option<String>,
    /// See [`SiteBrand::sms_sign_off`]; absent when unset.
    #[serde(skip_serializing_if = "LocalizedText::is_empty")]
    pub sms_sign_off: LocalizedText,
}

impl SiteBrandOut {
    pub(crate) fn new(
        b: SiteBrand,
        logo: Option<&PublicMedia>,
        favicon: Option<&PublicMedia>,
    ) -> Self {
        SiteBrandOut {
            logo_url: logo.map(|m| m.url.clone()),
            favicon_url: favicon.map(|m| m.url.clone()),
            logo_width: logo.and_then(|m| m.width),
            logo_height: logo.and_then(|m| m.height),
            favicon_type: favicon.and_then(|m| m.content_type.clone()),
            site_name: b.site_name,
            tagline: b.tagline,
            logo_media_id: b.logo_media_id,
            favicon_media_id: b.favicon_media_id,
            legal_name: b.legal_name,
            domains: b.domains,
            email_sender_name: b.email_sender_name,
            email_sender_address: b.email_sender_address,
            sms_sign_off: b.sms_sign_off,
        }
    }
}

/// Contact details shown in the footer and contact page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SiteContact {
    /// Lower-cased on save; at most 254 characters. Empty text is stored as null.
    pub support_email: Option<String>,
    /// E.164 (`+989121234567`). Empty text is stored as null.
    pub support_phone: Option<String>,
    /// At most 400 characters per locale; line breaks allowed.
    pub address: LocalizedText,
    /// Free text such as "Sat to Wed 9 to 18"; at most 200 characters per locale.
    pub working_hours: LocalizedText,
    /// At most 12 links, shown in the given order.
    pub social_links: Vec<SocialLink>,
}

/// A switch with a message customers see while it is on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SiteNotice {
    pub enabled: bool,
    /// At most 1000 characters per locale (the announcement bar: 300, one line).
    pub message: LocalizedText,
}

/// Display currency per site locale (decisions §92). Each value is a currency code (`IRR`, `USD`,
/// ...; case-insensitive on input, stored upper-case) that pricing can convert to today: `IRR`, or
/// a currency with an active rate. A locale left out (null or absent) keeps the site default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct LocaleCurrencies {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fa: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ar: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub en: Option<String>,
}

impl LocaleCurrencies {
    pub fn is_empty(&self) -> bool {
        self.fa.is_none() && self.ar.is_none() && self.en.is_none()
    }

    /// `(locale, code)` of every set entry, in `fa`, `ar`, `en` order.
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&'static str, &str)> {
        [("fa", &self.fa), ("ar", &self.ar), ("en", &self.en)]
            .into_iter()
            .filter_map(|(l, c)| c.as_deref().map(|c| (l, c)))
    }
}

/// Commerce switches and wallet top-up bounds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SiteCommerce {
    /// Site-wide maintenance: shown to everyone; checkout and other writes may refuse.
    pub maintenance: SiteNotice,
    /// New orders paused; the rest of the site keeps working.
    pub orders_paused: SiteNotice,
    /// Announcement bar. Turning it on needs a text in at least one locale.
    pub announcement: SiteNotice,
    /// Smallest wallet top-up, IRR rials (greater than 0), or null for no minimum.
    pub min_topup: Option<Money>,
    /// Largest wallet top-up, IRR rials; not below `min_topup`; null for no maximum.
    pub max_topup: Option<Money>,
    /// Display currency per locale. Unset by default, and then absent from every answer. Only
    /// `IRR` and currencies with an active pricing rate may be chosen (422
    /// `setting_currency_unavailable` on `locale_currencies.<locale>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locale_currencies: Option<LocaleCurrencies>,
}

/// The groups, as they appear in paths and in the audit trail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SiteGroup {
    Brand,
    Contact,
    Commerce,
}

impl SiteGroup {
    pub const ALL: [SiteGroup; 3] = [SiteGroup::Brand, SiteGroup::Contact, SiteGroup::Commerce];

    pub fn key(self) -> &'static str {
        match self {
            SiteGroup::Brand => "brand",
            SiteGroup::Contact => "contact",
            SiteGroup::Commerce => "commerce",
        }
    }

    pub fn parse(s: &str) -> Option<SiteGroup> {
        SiteGroup::ALL.into_iter().find(|g| g.key() == s)
    }
}

/// Request body of `PUT /admin/settings/{group}`: the whole document of the named group
/// (`SiteBrand`, `SiteContact` or `SiteCommerce`). Missing fields take their defaults.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum SiteGroupBody {
    Brand(SiteBrand),
    Contact(SiteContact),
    Commerce(SiteCommerce),
}

// ------------------------------------------------------------------ staff views

macro_rules! group_view {
    ($name:ident, $value:ty, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Serialize, JsonSchema)]
        pub struct $name {
            /// Send as `If-Match` (`"<version>"`) when replacing the group.
            pub version: i32,
            pub updated_at: DateTime<Utc>,
            /// The staff member who saved it last; null until the first save.
            pub updated_by: Option<Uuid>,
            /// Display name of `updated_by`; absent when it cannot be resolved.
            #[serde(skip_serializing_if = "Option::is_none")]
            pub updated_by_name: Option<String>,
            pub value: $value,
        }
    };
}

group_view!(
    SiteBrandView,
    SiteBrandOut,
    "The brand group with its version."
);
group_view!(
    SiteContactView,
    SiteContact,
    "The contact group with its version."
);
group_view!(
    SiteCommerceView,
    SiteCommerce,
    "The commerce group with its version."
);

/// Every group with its version (staff, `settings.view`).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AdminSiteSettings {
    pub brand: SiteBrandView,
    pub contact: SiteContactView,
    pub commerce: SiteCommerceView,
}

// ------------------------------------------------------------------ public view

/// The commerce switches customers may see. Top-up bounds are not public here.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublicCommerce {
    pub maintenance: SiteNotice,
    pub orders_paused: SiteNotice,
    pub announcement: SiteNotice,
    /// Display currency per locale; absent until staff set one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locale_currencies: Option<LocaleCurrencies>,
    /// Rials for one whole unit of each non-IRR currency used in `locale_currencies`, from the
    /// pricing module's active rate (no FX selling margin). For display only ("≈"); a currency
    /// without an active rate is left out and the site falls back to toman. Absent when empty.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub display_rates: std::collections::BTreeMap<String, i64>,
}

/// `GET /settings/public`: brand, contact and the public part of commerce. No ids of staff, no
/// versions (the `ETag` carries them).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublicSiteSettings {
    pub brand: SiteBrandOut,
    pub contact: SiteContact,
    pub commerce: PublicCommerce,
}

// ------------------------------------------------------------------ audit

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SiteAuditQuery {
    #[serde(flatten)]
    pub page: kit_api::PageQuery,
    pub group: Option<SiteGroup>,
    pub actor_id: Option<Uuid>,
    /// `-at` (default, newest first) or `at`.
    pub ordering: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SiteAuditEntry {
    pub id: Uuid,
    pub group: SiteGroup,
    pub actor_id: Uuid,
    /// Display name of `actor_id`; absent when it cannot be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
    /// The group's document before and after the change.
    pub before: Value,
    pub after: Value,
    pub at: DateTime<Utc>,
}

// ------------------------------------------------------------------ examples

fn brand_example_value() -> Value {
    json!({
        "site_name": {"fa": "نام سایت", "en": "Site name", "ar": "اسم الموقع"},
        "tagline": {"fa": "", "en": "Digital accounts and subscriptions", "ar": ""},
        "logo_media_id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a60",
        "favicon_media_id": null,
        "legal_name": {"fa": "", "en": "Example Trading Ltd", "ar": ""},
        "domains": ["example.com", "mirror.example.org"],
        "email_sender_name": {"fa": "", "en": "Example Support", "ar": ""},
        "email_sender_address": "no-reply@example.com",
        "sms_sign_off": {"fa": "", "en": "Example", "ar": ""},
        "logo_url": "https://cdn.example.com/brand_image/2026/12/0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a60.png"
    })
}

fn contact_example_value() -> Value {
    json!({
        "support_email": "support@example.com",
        "support_phone": "+982112345678",
        "address": {"fa": "", "en": "Tehran, Example St. 1", "ar": ""},
        "working_hours": {"fa": "", "en": "Sat to Wed, 9:00 to 18:00", "ar": ""},
        "social_links": [{"kind": "telegram", "url": "https://t.me/example"}]
    })
}

fn notice_example(enabled: bool, en: &str) -> Value {
    json!({"enabled": enabled, "message": {"fa": "", "en": en, "ar": ""}})
}

fn commerce_example_value() -> Value {
    json!({
        "maintenance": notice_example(false, ""),
        "orders_paused": notice_example(false, ""),
        "announcement": notice_example(true, "Holiday schedule: replies may be slower."),
        "min_topup": {"amount": "500000", "currency": "IRR"},
        "max_topup": {"amount": "50000000", "currency": "IRR"},
        "locale_currencies": {"fa": "IRR", "ar": "USD", "en": "USD"}
    })
}

fn view(value: Value, version: i32) -> Value {
    json!({
        "version": version,
        "updated_at": "2026-12-14T09:30:00Z",
        "updated_by": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a61",
        "updated_by_name": "Sara Ahmadi",
        "value": value
    })
}

pub(crate) fn admin_example() -> Value {
    json!({
        "brand": view(brand_example_value(), 3),
        "contact": view(contact_example_value(), 2),
        "commerce": view(commerce_example_value(), 5)
    })
}

pub(crate) fn public_example() -> Value {
    let commerce = commerce_example_value();
    json!({
        "brand": brand_example_value(),
        "contact": contact_example_value(),
        "commerce": {
            "maintenance": commerce["maintenance"],
            "orders_paused": commerce["orders_paused"],
            "announcement": commerce["announcement"],
            "locale_currencies": commerce["locale_currencies"],
            "display_rates": {"USD": 2970000}
        }
    })
}

pub(crate) fn audit_example() -> Value {
    json!({"results": [{
        "id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a70",
        "group": "commerce",
        "actor_id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a61",
        "actor_name": "Sara Ahmadi",
        "before": {"maintenance": notice_example(false, "")},
        "after": {"maintenance": notice_example(true, "Back in one hour.")},
        "at": "2026-12-14T09:30:00Z"
    }], "count": 1})
}
