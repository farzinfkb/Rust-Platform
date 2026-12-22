//! Order lookup as other modules (support tickets) need it: by reference, owner-checked.

use std::collections::BTreeMap;

use async_trait::async_trait;
use kit_money::Money;

use crate::catalog::VariantQuote;
use crate::{PgConnection, PortError, Uuid};

/// An order a customer may refer to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderRef {
    /// Id of the order.
    pub id: Uuid,
    /// Short human-readable order number.
    pub number: String,
}

/// Read access to single orders; implemented by orders.
#[async_trait]
pub trait OrderLookupPort: Send + Sync {
    /// Resolves `reference` (an order id or an order number) among the orders of `user`.
    /// `None` when there is no such order or it belongs to someone else: the two cases are
    /// deliberately indistinguishable.
    async fn find_owned(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        reference: &str,
    ) -> Result<Option<OrderRef>, PortError>;

    /// What the expiry-reminder consumer needs to know about the order right now.
    /// `None` when there is no such order or it is not `user`'s. Default: none, so existing
    /// implementations (and test fakes) keep working; every reminder is then discarded.
    async fn expiry_facts(
        &self,
        _conn: &mut PgConnection,
        _user: Uuid,
        _order: Uuid,
    ) -> Result<Option<ExpiryFacts>, PortError> {
        Ok(None)
    }

    /// The order's owner, number and product slug, but only while its status is `completed`;
    /// `None` otherwise. Default: none, so existing implementations keep working.
    async fn completed_facts(
        &self,
        _conn: &mut PgConnection,
        _order: Uuid,
    ) -> Result<Option<CompletedOrder>, PortError> {
        Ok(None)
    }
}

/// A completed order as the social event channel reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedOrder {
    /// The customer who placed the order.
    pub user_id: Uuid,
    /// Short human-readable order number.
    pub number: String,
    /// Slug of the ordered product.
    pub product_slug: String,
}

/// An order's state as the expiry-reminder consumer reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiryFacts {
    /// Short human-readable order number.
    pub number: String,
    /// Order status code (`completed`, `expired`, ...).
    pub status: String,
    /// When what was bought expires; `None` when the order has no expiry.
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The ordered product.
    pub product_id: Uuid,
    /// The order-line title as snapshotted when sold (Persian, includes the variant label).
    pub title: String,
}

/// A product name in the three site languages (Persian is the fallback of the others).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LocalizedName {
    /// Persian name.
    pub fa: String,
    /// English name; may be empty.
    pub en: String,
    /// Arabic name; may be empty.
    pub ar: String,
}

impl LocalizedName {
    /// The name in `locale` (`fa`, `en`, `ar`; anything else is Persian), Persian when empty.
    pub fn get(&self, locale: &str) -> &str {
        let t = match locale {
            "en" => &self.en,
            "ar" => &self.ar,
            _ => &self.fa,
        };
        if t.trim().is_empty() { &self.fa } else { t }
    }
}

/// The reminder a customer is told about: shared by the in-app item and the e-mail so both say the
/// same thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiryReminder {
    /// The order that is about to expire.
    pub order_id: Uuid,
    /// Short human-readable order number.
    pub number: String,
    /// Name of the ordered product.
    pub product: LocalizedName,
    /// When it expires.
    pub expires_at: chrono::DateTime<chrono::Utc>,
    /// Whole days left when the reminder was handled (rounded up, at least 1).
    pub days_left: i64,
}

/// Tehran has had no daylight saving since 2022: a fixed UTC+03:30.
const TEHRAN_OFFSET_SECS: i32 = 3 * 3600 + 1800;

impl ExpiryReminder {
    /// Whole days from `now` to `expires_at`, rounded up, at least 1.
    pub fn days_between(
        now: chrono::DateTime<chrono::Utc>,
        expires_at: chrono::DateTime<chrono::Utc>,
    ) -> i64 {
        let left = expires_at - now;
        let whole = left.num_days();
        let rounded = whole + i64::from(left > chrono::Duration::days(whole));
        rounded.max(1)
    }

    /// The expiry date as a Tehran calendar date: Jalali `YYYY/MM/DD` for `fa`, ISO
    /// `YYYY-MM-DD` (Gregorian) for `en` and `ar`.
    pub fn date_text(&self, locale: &str) -> String {
        date_text(self.expires_at, locale)
    }

    /// "N days" in `locale` (Arabic plural forms).
    pub fn days_text(&self, locale: &str) -> String {
        days_text(self.days_left, locale)
    }
}

/// See [`ExpiryReminder::date_text`]. Shared by the in-app renderer, which only has stored params.
pub fn date_text(at: chrono::DateTime<chrono::Utc>, locale: &str) -> String {
    use chrono::{Datelike, FixedOffset};
    let Some(tz) = FixedOffset::east_opt(TEHRAN_OFFSET_SECS) else {
        return at.format("%Y-%m-%d").to_string();
    };
    let day = at.with_timezone(&tz).date_naive();
    if locale == "fa"
        && let Some(j) = kit_db::jalali::from_gregorian(day)
    {
        return format!("{:04}/{:02}/{:02}", j.year, j.month, j.day);
    }
    format!("{:04}-{:02}-{:02}", day.year(), day.month(), day.day())
}

/// See [`ExpiryReminder::days_text`].
pub fn days_text(n: i64, locale: &str) -> String {
    match locale {
        "en" => format!("{n} day{}", if n == 1 { "" } else { "s" }),
        // The form follows the last two digits: 103 counts like 3, and 100 to 102 take the singular.
        "ar" => match (n, n.rem_euclid(100)) {
            (1, _) => "يوم واحد".to_owned(),
            (2, _) => "يومان".to_owned(),
            (_, 3..=10) => format!("{n} أيام"),
            (0, _) | (_, 11..=99) => format!("{n} يومًا"),
            _ => format!("{n} يوم"),
        },
        _ => format!("{n} روز"),
    }
}

/// Whether a customer really bought a product (implemented by orders). Reviews use it to accept
/// feedback from verified buyers only.
#[async_trait]
pub trait PurchasePort: Send + Sync {
    /// True when `user` owns at least one order for `product_id` in status `completed`
    /// (delivered and not refunded, rejected or expired). Read-only.
    async fn has_completed_purchase(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        product_id: Uuid,
    ) -> Result<bool, PortError>;
}

/// A paid invoice as the referral programme needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaidInvoice {
    /// Id of the invoice.
    pub id: Uuid,
    /// Amount paid in IRR (0 for free invoices).
    pub total: i64,
    /// How it was settled: `free`, `wallet` or `payment` (gateway).
    pub via: String,
    /// How much of `total` came out of the customer's wallet: all of it when `via` is `wallet`,
    /// the wallet part of a split payment, else 0.
    pub wallet_part: i64,
    /// When the invoice was paid.
    pub paid_at: chrono::DateTime<chrono::Utc>,
}

/// A customer's payment history; implemented by orders.
#[async_trait]
pub trait PurchaseHistoryPort: Send + Sync {
    /// The user's earliest paid invoice (by `paid_at`, then id), if any.
    async fn first_paid_invoice(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
    ) -> Result<Option<PaidInvoice>, PortError>;
}

/// Which of a set of customers paid an invoice recently (implemented by orders). Marketing
/// campaigns narrow their audience with it; it returns ids only.
#[async_trait]
pub trait PaidCustomersPort: Send + Sync {
    /// The users among `users` with at least one invoice paid at or after `since`. Read-only; an
    /// id with no such invoice is simply absent.
    async fn with_paid_invoice_since(
        &self,
        conn: &mut PgConnection,
        users: &[Uuid],
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Uuid>, PortError>;
}

/// Replaces the unit prices of fresh catalog quotes for one customer (reseller tiers). Orders
/// calls it with every quote it is about to sell (cart views, checkout preview and checkout), on
/// the caller's connection, so the price shown is the price charged.
#[async_trait]
pub trait PriceOverridePort: Send + Sync {
    /// Reprices `quotes` in place for `user`; customers without a special price list are left
    /// untouched (retail). A repriced quote gets `channel = Some(..)`, a new `unit_price` and
    /// `list_price` (the retail price it replaces) and its `pricing` snapshot says how.
    async fn reprice(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        quotes: &mut [VariantQuote],
    ) -> Result<(), PortError>;
}

/// One line of a bulk cart import. `Debug` shows the input keys, never their values.
#[derive(Clone, PartialEq, Eq)]
pub struct CartImportLine {
    /// The variant to put in the cart.
    pub variant_id: Uuid,
    /// Number of units; the cart accepts 1 to 10.
    pub quantity: i64,
    /// Values of the product's input fields by key (secret ones included, sealed on storage).
    pub inputs: BTreeMap<String, String>,
}

impl std::fmt::Debug for CartImportLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CartImportLine")
            .field("variant_id", &self.variant_id)
            .field("quantity", &self.quantity)
            .field("inputs", &self.inputs.keys())
            .finish()
    }
}

/// What became of one imported line.
#[derive(Debug, Clone, PartialEq)]
pub struct CartImportLineResult {
    /// The unit price the cart will charge (after any price override); `None` when the variant
    /// cannot be sold.
    pub unit_price: Option<Money>,
    /// `(field, code)` pairs, field relative to the line (`quantity`, `variant_id`, `inputs.<key>`).
    pub errors: Vec<(String, String)>,
}

/// Outcome of [`CartPort::import_lines`].
#[derive(Debug, Clone, PartialEq)]
pub struct CartImportResult {
    /// One result per input line, in the same order.
    pub lines: Vec<CartImportLineResult>,
    /// The user's cart now holds exactly these lines. False for a dry run and when any line had errors.
    pub applied: bool,
}

/// Bulk cart changes for other modules (reseller CSV import); implemented by orders.
#[async_trait]
pub trait CartPort: Send + Sync {
    /// Validates and prices `lines` as the cart would (inputs, quantity 1..=10, orderable). With
    /// `apply` and no errors the user's cart lines are replaced by them in the caller's
    /// transaction; otherwise nothing is written.
    async fn import_lines(
        &self,
        conn: &mut PgConnection,
        user: Uuid,
        lines: &[CartImportLine],
        apply: bool,
    ) -> Result<CartImportResult, PortError>;
}

/// A user's order counts (dashboard).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OrderCounts {
    /// Paid and waiting for review or for the customer.
    pub waiting: i64,
    /// Orders being worked on.
    pub in_progress: i64,
    /// Delivered orders.
    pub completed: i64,
    /// Paid in the last 30 days (any status).
    pub paid_last_30_days: i64,
    /// Placed through the reseller price list, ever.
    pub reseller_orders: i64,
}

/// Per-customer order figures; implemented by orders.
#[async_trait]
pub trait OrderStatsPort: Send + Sync {
    /// The order counts of `user`.
    async fn counts(&self, conn: &mut PgConnection, user: Uuid) -> Result<OrderCounts, PortError>;
}

/// Units sold of one product in a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProductSales {
    /// The product sold.
    pub product_id: Uuid,
    /// Units sold in the window.
    pub units: i64,
}

/// Sales counts for ranking products (implemented by orders; the catalog's best-seller order).
#[async_trait]
pub trait SalesRankPort: Send + Sync {
    /// The `limit` products with the most units sold, most first, among orders **paid at or
    /// after** `since` and not refunded (one order row = one unit). Products without a sale are
    /// absent. Ties are broken by product id so the answer is stable. Read-only.
    async fn top_selling(
        &self,
        conn: &mut PgConnection,
        since: chrono::DateTime<chrono::Utc>,
        limit: i64,
    ) -> Result<Vec<ProductSales>, PortError>;
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )]
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn expiry_dates_use_the_tehran_day() {
        // 2026-12-17 21:00 UTC is 00:30 on the 18th in Tehran (UTC+03:30): 27 Azar 1405.
        let at = Utc.with_ymd_and_hms(2026, 12, 17, 21, 0, 0).unwrap();
        assert_eq!(date_text(at, "fa"), "1405/09/27");
        assert_eq!(date_text(at, "en"), "2026-12-18");
        assert_eq!(date_text(at, "ar"), "2026-12-18");
        // Just before the Tehran midnight it is still the 17th.
        let at = Utc.with_ymd_and_hms(2026, 12, 17, 20, 29, 59).unwrap();
        assert_eq!(date_text(at, "en"), "2026-12-17");
        assert_eq!(date_text(at, "fa"), "1405/09/26");
        // Nowruz: 2026-03-21 is 1 Farvardin 1405.
        let at = Utc.with_ymd_and_hms(2026, 3, 21, 9, 0, 0).unwrap();
        assert_eq!(date_text(at, "fa"), "1405/01/01");
    }

    #[test]
    fn days_are_rounded_up_and_worded_per_locale() {
        let now = Utc.with_ymd_and_hms(2026, 12, 14, 12, 0, 0).unwrap();
        let after = |h: i64| now + chrono::Duration::hours(h);
        assert_eq!(ExpiryReminder::days_between(now, after(1)), 1);
        assert_eq!(ExpiryReminder::days_between(now, after(24)), 1);
        assert_eq!(ExpiryReminder::days_between(now, after(25)), 2);
        assert_eq!(ExpiryReminder::days_between(now, after(72)), 3);
        assert_eq!(ExpiryReminder::days_between(now, after(-5)), 1);
        let just_over = after(24) + chrono::Duration::microseconds(1);
        assert_eq!(ExpiryReminder::days_between(now, just_over), 2);
        assert_eq!(days_text(1, "en"), "1 day");
        assert_eq!(days_text(3, "en"), "3 days");
        assert_eq!(days_text(3, "fa"), "3 روز");
        assert_eq!(days_text(1, "ar"), "يوم واحد");
        assert_eq!(days_text(2, "ar"), "يومان");
        assert_eq!(days_text(3, "ar"), "3 أيام");
        for (n, want) in [
            (0, "0 يومًا"),
            (10, "10 أيام"),
            (12, "12 يومًا"),
            (99, "99 يومًا"),
            (100, "100 يوم"),
            (102, "102 يوم"),
            (103, "103 أيام"),
            (111, "111 يومًا"),
        ] {
            assert_eq!(days_text(n, "ar"), want);
        }
    }

    #[test]
    fn localized_names_fall_back_to_persian() {
        let n = LocalizedName {
            fa: "اسپاتیفای".into(),
            en: "Spotify".into(),
            ar: " ".into(),
        };
        assert_eq!(n.get("en"), "Spotify");
        assert_eq!(n.get("ar"), "اسپاتیفای");
        assert_eq!(n.get("fa"), "اسپاتیفای");
        assert_eq!(n.get("de"), "اسپاتیفای");
    }
}
