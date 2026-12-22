//! Catalog → cart/orders: the price and orderability of variants, computed server-side.

use async_trait::async_trait;
use kit_money::Money;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{PgConnection, PortError, Uuid};

/// How a variant is delivered after payment (CAT-11).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryKind {
    /// Allocated automatically from inventory items at payment.
    Stock,
    /// An operator or supplier delivers it.
    Manual,
    /// A service that needs the customer's form before work starts.
    Service,
}

/// The type of an input field, which decides how a form renders it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    /// A single line of free text.
    Text,
    /// An e-mail address.
    Email,
    /// A phone number.
    Phone,
    /// A password; the form should hide what is typed.
    Password,
    /// Free text over several lines.
    Textarea,
    /// One of the choices listed in the field's `options`.
    Select,
}

/// A field the customer fills per order line (CAT-08).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct InputField {
    /// Stable key in the order line's `inputs` object.
    pub key: String,
    /// Label in the request's language.
    pub label: String,
    /// The type of the field.
    pub kind: InputKind,
    /// The customer must fill in this field.
    pub required: bool,
    /// Choices for `select`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// Secret values (passwords) are stored encrypted and masked in lists.
    pub secret: bool,
}

/// One variant as the cart sees it, priced now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VariantQuote {
    /// The quoted variant.
    pub variant_id: Uuid,
    /// The product the variant belongs to.
    pub product_id: Uuid,
    /// The product's slug.
    pub product_slug: String,
    /// The product's category (voucher scope, reports).
    pub category_id: Option<Uuid>,
    /// Product name + variant label in Persian (snapshot on the order line).
    pub title: String,
    /// Image to show for the line, if the product has one.
    pub image: Option<String>,
    /// What the customer pays per unit now (special price when active), IRR.
    pub unit_price: Money,
    /// Regular price before the special, IRR (equals `unit_price` when no special).
    pub list_price: Money,
    /// How the variant is delivered after payment.
    pub delivery: DeliveryKind,
    /// Promised delivery time after payment, in hours.
    pub eta_hours: Option<i32>,
    /// Fields the customer has to fill in for each order line.
    pub inputs: Vec<InputField>,
    /// False when the product or variant is hidden, unpriced or not orderable.
    pub orderable: bool,
    /// Formula inputs used for the price (rate, margin, rounding…), stored on the order line (PRI-05).
    pub pricing: serde_json::Value,
    /// The variant's reseller price (USD in the catalog) converted to IRR with the same rate and
    /// rounding as the retail price, before any tier discount. `None` when no reseller price is
    /// set or it cannot be converted (no active rate).
    pub reseller_price: Option<Money>,
    /// The product and the variant are both visible to resellers.
    pub visible_to_resellers: bool,
    /// Which price list `unit_price` comes from: `None` = retail; a
    /// [`crate::orders::PriceOverridePort`] sets e.g. `Some("reseller")`. The catalog always
    /// returns `None`.
    pub channel: Option<String>,
}

/// Server-side pricing of variants for carts and orders.
#[async_trait]
pub trait CatalogPort: Send + Sync {
    /// Quotes the given variants; unknown ids are missing from the result.
    async fn quote(
        &self,
        conn: &mut PgConnection,
        variant_ids: &[Uuid],
    ) -> Result<Vec<VariantQuote>, PortError>;
}

/// Display names of a variant for staff screens (Persian).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantName {
    /// The named variant.
    pub variant_id: Uuid,
    /// The product the variant belongs to.
    pub product_id: Uuid,
    /// Name of the product.
    pub product_name: String,
    /// Empty when the product has a single unlabelled variant.
    pub variant_label: String,
}

/// Names for admin lists in other modules (inventory). Batched by ids, any status (hidden and
/// inactive variants included). Implemented by mod-catalog.
#[async_trait]
pub trait VariantNamePort: Send + Sync {
    /// Unknown ids are simply absent.
    async fn names(
        &self,
        conn: &mut PgConnection,
        variant_ids: &[Uuid],
    ) -> Result<Vec<VariantName>, PortError>;
}

/// A product's display name and slug for lists in other modules (reviews).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductName {
    /// The named product.
    pub product_id: Uuid,
    /// In the request's language, falling back to Persian when that translation is empty.
    pub name: String,
    /// The product's slug.
    pub slug: String,
}

/// Product names for lists in other modules (reviews). Batched by ids, any status (draft and
/// archived products included). Implemented by mod-catalog.
#[async_trait]
pub trait ProductNamePort: Send + Sync {
    /// Unknown ids are simply absent.
    async fn product_names(
        &self,
        conn: &mut PgConnection,
        product_ids: &[Uuid],
    ) -> Result<Vec<ProductName>, PortError>;

    /// One product's name in each site language (Persian fills an empty translation), for
    /// consumers that run outside a request and so have no current locale (notification jobs).
    /// `None` when the product is gone. Default: none, so existing implementations keep working.
    async fn localized_name(
        &self,
        _conn: &mut PgConnection,
        _product: Uuid,
    ) -> Result<Option<crate::orders::LocalizedName>, PortError> {
        Ok(None)
    }
}

// ------------------------------------------------------------------ slug history

/// A storefront slug that resolved to a public item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlugMatch {
    /// The item's slug now. Equal to the asked slug when nothing moved.
    pub current: String,
    /// True when the asked slug is an old one (slug history), false when it is the live slug.
    pub moved: bool,
}

/// Where a product or category slug points now, for the redirect lookup of `mod-seo`.
/// Only **public** items are ever returned (an active product in an active category, an active
/// category); drafts, archived products and inactive categories answer `None`, whatever their
/// history says. Implemented by mod-catalog.
#[async_trait]
pub trait SlugResolvePort: Send + Sync {
    /// The public product that has, or once had, `slug`. A live slug wins over history.
    async fn product_slug(
        &self,
        conn: &mut PgConnection,
        slug: &str,
    ) -> Result<Option<SlugMatch>, PortError>;

    /// Same for categories.
    async fn category_slug(
        &self,
        conn: &mut PgConnection,
        slug: &str,
    ) -> Result<Option<SlugMatch>, PortError>;

    /// The slug of the active category whose Persian name equals `name` (case and ZWNJ
    /// insensitive, ambiguous names answer `None`). For the legacy `?category=<fa name>` URLs.
    async fn category_slug_by_name(
        &self,
        conn: &mut PgConnection,
        name: &str,
    ) -> Result<Option<String>, PortError>;
}

// ------------------------------------------------------------------ reseller catalog

/// The prices a reseller's tier is applied to: the variant's reseller price (IRR, before the tier
/// discount; `None` = fall back to retail) and what a retail customer pays now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResellerOffer {
    /// The offered variant.
    pub variant_id: Uuid,
    /// The reseller price in rials before the tier discount; `null` when the retail price applies
    /// instead.
    pub reseller_price: Option<Money>,
    /// What a retail customer pays now, in rials.
    pub retail_price: Money,
}

/// A product in the reseller catalog list: only offered variants (active, orderable, priced,
/// visible to resellers) are in `offers`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResellerProductCard {
    /// Product id.
    pub id: Uuid,
    /// Product slug.
    pub slug: String,
    /// Product name in the request's language.
    pub name: String,
    /// Image of the product; `null` when it has none.
    pub image: Option<String>,
    /// Slug of the product's category.
    pub category_slug: String,
    /// The variants of the product that are offered to resellers.
    pub offers: Vec<ResellerOffer>,
}

/// One choice on a variant axis of a product.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResellerAxisValue {
    /// Value id, as listed in a variant's `axis_value_ids`.
    pub id: Uuid,
    /// Name of the choice.
    pub name: String,
}

/// A dimension along which the variants of a product differ, used to build a selector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResellerAxis {
    /// Axis id.
    pub id: Uuid,
    /// Name of the axis.
    pub name: String,
    /// The choices on this axis.
    pub values: Vec<ResellerAxisValue>,
}

/// An offered variant of a product.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResellerVariant {
    /// Variant id.
    pub id: Uuid,
    /// Stock keeping unit, when the variant has one.
    pub sku: Option<String>,
    /// Display label of the variant.
    pub label: String,
    /// Axis value ids in axis priority order (cascading selector).
    pub axis_value_ids: Vec<Uuid>,
    /// Reseller and retail prices of the variant.
    pub offer: ResellerOffer,
    /// How the variant is delivered after payment.
    pub delivery: DeliveryKind,
    /// Promised delivery time after payment, in hours.
    pub eta_hours: Option<i32>,
    /// Free text about the delivery time.
    pub eta_note: String,
}

/// A product of the reseller catalog with its offered variants.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResellerProduct {
    /// Product id.
    pub id: Uuid,
    /// Product slug.
    pub slug: String,
    /// Product name.
    pub name: String,
    /// Short description of the product.
    pub short_description: String,
    /// Full description of the product.
    pub description: String,
    /// Images of the product.
    pub images: Vec<String>,
    /// Slug of the product's category.
    pub category_slug: String,
    /// Name of the product's category.
    pub category_name: String,
    /// Variant axes, in the order used by each variant's `axis_value_ids`.
    pub axes: Vec<ResellerAxis>,
    /// The variants offered to resellers.
    pub variants: Vec<ResellerVariant>,
    /// Fields to fill in for each order line of this product.
    pub input_fields: Vec<InputField>,
}

/// Filters and paging for [`ResellerCatalogPort::list`].
#[derive(Debug, Clone, Default)]
pub struct ResellerListQuery {
    /// Words matched against names, labels and SKUs.
    pub search: Option<String>,
    /// Category slug (its children included).
    pub category: Option<String>,
    /// Only these products (e.g. the starred ones).
    pub only: Option<Vec<Uuid>>,
    /// These products come first (e.g. the starred ones), then the catalog order.
    pub first: Vec<Uuid>,
    /// Maximum number of products to return.
    pub limit: i64,
    /// Number of matching products to skip.
    pub offset: i64,
}

/// One page of the reseller catalog list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResellerPage {
    /// Number of products matching the query, across all pages.
    pub total: i64,
    /// The products on this page.
    pub items: Vec<ResellerProductCard>,
}

/// The catalog as resellers see it: active products visible to resellers with their offered
/// variants. Texts come in the request's language. Implemented by mod-catalog.
#[async_trait]
pub trait ResellerCatalogPort: Send + Sync {
    /// The offered products that match `q`, one page at a time.
    async fn list(
        &self,
        conn: &mut PgConnection,
        q: &ResellerListQuery,
    ) -> Result<ResellerPage, PortError>;

    /// One product by slug; `None` when it is missing, hidden from resellers or has no offered variant.
    async fn product(
        &self,
        conn: &mut PgConnection,
        slug: &str,
    ) -> Result<Option<ResellerProduct>, PortError>;

    /// `(sku, variant id)` for the offered variants whose SKU is among `skus` (exact match).
    async fn variants_by_sku(
        &self,
        conn: &mut PgConnection,
        skus: &[String],
    ) -> Result<Vec<(String, Uuid)>, PortError>;
}
