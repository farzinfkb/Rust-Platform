//! `SettingsPort`: read-only switches and limits for other modules.

use async_trait::async_trait;
use ports::PortError;
use ports::settings::{CommerceFlags, MailSenderPort, SettingsPort, TopupLimits};
use sqlx::PgConnection;

use crate::core::load_group;
use crate::model::{LocalizedText, SiteBrand, SiteCommerce, SiteGroup};

/// Stateless: reads inside the caller's connection or transaction.
#[derive(Debug, Clone, Copy, Default)]
pub struct SettingsService;

async fn commerce(conn: &mut PgConnection) -> Result<SiteCommerce, PortError> {
    Ok(load_group::<SiteCommerce>(conn, SiteGroup::Commerce, false)
        .await?
        .value)
}

#[async_trait]
impl SettingsPort for SettingsService {
    async fn commerce_flags(&self, conn: &mut PgConnection) -> Result<CommerceFlags, PortError> {
        let c = commerce(conn).await?;
        Ok(CommerceFlags {
            maintenance: c.maintenance.enabled,
            orders_paused: c.orders_paused.enabled,
        })
    }

    async fn topup_limits(&self, conn: &mut PgConnection) -> Result<TopupLimits, PortError> {
        let c = commerce(conn).await?;
        Ok(TopupLimits {
            min: c.min_topup.map(|m| m.minor),
            max: c.max_topup.map(|m| m.minor),
        })
    }
}

/// The name for `locale`, else the first non-empty one in `fa`, `en`, `ar` order.
pub(crate) fn pick_name(t: &LocalizedText, locale: &str) -> Option<String> {
    let own = match locale {
        "en" => &t.en,
        "ar" => &t.ar,
        _ => &t.fa,
    };
    [own, &t.fa, &t.en, &t.ar]
        .into_iter()
        .find(|s| !s.trim().is_empty())
        .cloned()
}

#[async_trait]
impl MailSenderPort for SettingsService {
    async fn sender_name(
        &self,
        conn: &mut PgConnection,
        locale: &str,
    ) -> Result<Option<String>, PortError> {
        let brand = load_group::<SiteBrand>(conn, SiteGroup::Brand, false)
            .await?
            .value;
        Ok(pick_name(&brand.email_sender_name, locale))
    }
}
