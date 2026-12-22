//! Site settings other modules may need to read (implemented by `mod-settings`).
//!
//! Read-only and secret-free by construction: the settings module stores no secrets. Callers
//! pass their own connection so the read joins their transaction.

use async_trait::async_trait;

use crate::{PgConnection, PortError};

/// Operational switches staff can flip without a deploy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommerceFlags {
    /// Maintenance mode is on: customer-facing writes should be refused.
    pub maintenance: bool,
    /// New orders are paused (browsing and paying open invoices stay possible).
    pub orders_paused: bool,
}

/// Wallet top-up bounds in IRR rials (`None` = no bound configured).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TopupLimits {
    /// Smallest amount a customer may top up.
    pub min: Option<i64>,
    /// Largest amount a customer may top up.
    pub max: Option<i64>,
}

/// Read access to the site settings.
#[async_trait]
pub trait SettingsPort: Send + Sync {
    /// Current maintenance and orders-paused switches (both off on an unconfigured site).
    async fn commerce_flags(&self, conn: &mut PgConnection) -> Result<CommerceFlags, PortError>;

    /// Current top-up bounds (both `None` on an unconfigured site).
    async fn topup_limits(&self, conn: &mut PgConnection) -> Result<TopupLimits, PortError>;
}

/// The e-mail sender name staff chose in the brand settings, for the mailer.
///
/// Only the display name is read from settings. The address stays in the environment because
/// SPF and DKIM are bound to it.
#[async_trait]
pub trait MailSenderPort: Send + Sync {
    /// The `From` display name for `locale` (`fa`, `en` or `ar`; anything else counts as `fa`).
    /// Falls back to the other locales in the order `fa`, `en`, `ar` when this one is empty.
    /// `None` when no locale has a name: the caller keeps its own default.
    async fn sender_name(
        &self,
        conn: &mut PgConnection,
        locale: &str,
    ) -> Result<Option<String>, PortError>;
}
