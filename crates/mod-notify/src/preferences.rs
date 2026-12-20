//! Per-user notification preferences (NOT-10, decisions §77).
//!
//! A preference is `(user, category, channel) -> enabled`. Only explicit choices are stored; a
//! missing row means the default (in-app and e-mail on, SMS and Telegram off). Transactional
//! categories are locked on: they have no rows, `GET` shows them enabled and locked, and a
//! `PATCH` that switches one off is refused. The dispatcher asks [`decide`] before every customer
//! message: a channel without a configured provider is skipped before preferences are read.

use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{FromRef, State},
    http::StatusCode,
};
use kit_db::Uuid;
use kit_http::{ApiError, JsonBody};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::Notify;
use crate::catalog::{NotifyCatalog, Text};
use crate::util::{Caller, db_err};

/// Where a message can be delivered to a customer.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryChannel {
    InApp,
    Email,
    Sms,
    /// Shown only to users who linked Telegram.
    Telegram,
}

impl DeliveryChannel {
    pub const ALL: [DeliveryChannel; 4] = [
        DeliveryChannel::InApp,
        DeliveryChannel::Email,
        DeliveryChannel::Sms,
        DeliveryChannel::Telegram,
    ];

    pub fn key(self) -> &'static str {
        match self {
            DeliveryChannel::InApp => "in_app",
            DeliveryChannel::Email => "email",
            DeliveryChannel::Sms => "sms",
            DeliveryChannel::Telegram => "telegram",
        }
    }

    /// Default of an unlocked category that is on by default: the channels that exist today are
    /// on, the rest opt in. A category that is opt-in everywhere ([`CategoryDef::opt_in`]) is off.
    fn default_enabled(self, def: &CategoryDef) -> bool {
        if def.opt_in {
            return false;
        }
        matches!(self, DeliveryChannel::InApp | DeliveryChannel::Email)
    }
}

/// A group of messages a user can switch as one.
pub struct CategoryDef {
    pub key: &'static str,
    /// Transactional: always delivered on every channel, cannot be switched off.
    pub locked: bool,
    pub description: Text,
    /// Off on every channel until the customer switches it on (marketing consent, decisions §100).
    pub opt_in: bool,
}

/// Account security (login codes, contact changes): the module's login-code mail uses it. Every
/// app catalog has it, locked.
pub const CAT_SECURITY: &str = "security";
/// Promotional e-mail (campaigns, decisions §100): the audience is who switched it on. Every app
/// catalog has it, opt-in and not locked.
pub const CAT_MARKETING: &str = "marketing";

/// Which delivery channels have a configured provider. In-app always has one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Providers {
    pub email: bool,
    pub sms: bool,
    pub telegram: bool,
}

impl Providers {
    pub fn has(self, channel: DeliveryChannel) -> bool {
        match channel {
            DeliveryChannel::InApp => true,
            DeliveryChannel::Email => self.email,
            DeliveryChannel::Sms => self.sms,
            DeliveryChannel::Telegram => self.telegram,
        }
    }
}

/// What the dispatcher does with one message on one channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Send,
    /// The user switched this category off on this channel.
    Disabled,
    /// No provider is configured for the channel.
    NoProvider,
}

/// Whether `user` wants `category` on `channel` (locked categories always do).
pub async fn is_enabled(
    pool: &PgPool,
    catalog: &NotifyCatalog,
    user: Uuid,
    category: &str,
    channel: DeliveryChannel,
) -> Result<bool, sqlx::Error> {
    let Some(def) = catalog.category(category) else {
        // Not a customer category: nothing to opt out of.
        return Ok(true);
    };
    if def.locked {
        return Ok(true);
    }
    let row: Option<(bool,)> = sqlx::query_as(
        "SELECT enabled FROM notify.notification_preferences
         WHERE user_id = $1 AND category = $2 AND channel = $3",
    )
    .bind(user)
    .bind(category)
    .bind(channel.key())
    .fetch_optional(pool)
    .await?;
    Ok(row.map_or_else(|| channel.default_enabled(def), |r| r.0))
}

/// The dispatcher's question before a customer message: a channel without a provider is skipped
/// first (no preference read), then the user's choice decides.
pub async fn decide(
    pool: &PgPool,
    catalog: &NotifyCatalog,
    user: Uuid,
    category: &str,
    channel: DeliveryChannel,
    provider_configured: bool,
) -> Result<Decision, sqlx::Error> {
    if !provider_configured {
        return Ok(Decision::NoProvider);
    }
    Ok(
        if is_enabled(pool, catalog, user, category, channel).await? {
            Decision::Send
        } else {
            Decision::Disabled
        },
    )
}

/// Claims `(dedupe_key, channel)` for delivery: `true` the first time, `false` for a replay.
/// Release it with [`release_delivery`] when sending failed and the job will retry.
pub async fn claim_delivery(
    pool: &PgPool,
    dedupe_key: &str,
    channel: DeliveryChannel,
) -> Result<bool, sqlx::Error> {
    let r = sqlx::query(
        "INSERT INTO notify.deliveries (dedupe_key, channel) VALUES ($1, $2)
         ON CONFLICT (dedupe_key, channel) DO NOTHING",
    )
    .bind(dedupe_key)
    .bind(channel.key())
    .execute(pool)
    .await?;
    Ok(r.rows_affected() == 1)
}

pub async fn release_delivery(
    pool: &PgPool,
    dedupe_key: &str,
    channel: DeliveryChannel,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM notify.deliveries WHERE dedupe_key = $1 AND channel = $2")
        .bind(dedupe_key)
        .bind(channel.key())
        .execute(pool)
        .await?;
    Ok(())
}

// ------------------------------------------------------------------ API

/// A channel and whether messages can be delivered on it right now.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ChannelInfo {
    pub channel: DeliveryChannel,
    /// False while no provider is configured (SMS today): choices are kept but nothing is sent.
    pub available: bool,
}

/// One cell of the matrix.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PreferenceCell {
    pub channel: DeliveryChannel,
    pub enabled: bool,
    /// True for transactional categories: always on, cannot be changed.
    pub locked: bool,
    /// False while the channel has no configured provider.
    pub available: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PreferenceCategory {
    /// `security`, `payment`, `kyc`, `orders`, `tickets`, `referral` or `marketing`.
    pub category: String,
    pub description: String,
    pub locked: bool,
    pub channels: Vec<PreferenceCell>,
}

/// The full matrix of categories x channels. Telegram is listed only for a user who linked it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PreferenceMatrix {
    pub channels: Vec<ChannelInfo>,
    pub categories: Vec<PreferenceCategory>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreferenceChange {
    pub category: String,
    pub channel: DeliveryChannel,
    pub enabled: bool,
}

/// Changes to apply together (at most 64). Setting a locked cell to `true` is accepted and does
/// nothing; `false` is refused with `notification_locked`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreferencesPatch {
    pub preferences: Vec<PreferenceChange>,
}

pub(crate) fn matrix_example() -> Value {
    json!({
        "channels": [
            {"channel": "in_app", "available": true},
            {"channel": "email", "available": true},
            {"channel": "sms", "available": false}
        ],
        "categories": [
            {"category": "security", "description": "Account security: sign-in codes and contact changes", "locked": true,
             "channels": [
                {"channel": "in_app", "enabled": true, "locked": true, "available": true},
                {"channel": "email", "enabled": true, "locked": true, "available": true},
                {"channel": "sms", "enabled": true, "locked": true, "available": false}
             ]},
            {"category": "orders", "description": "Orders: in progress, completed, delivery and expiry reminders", "locked": false,
             "channels": [
                {"channel": "in_app", "enabled": true, "locked": false, "available": true},
                {"channel": "email", "enabled": false, "locked": false, "available": true},
                {"channel": "sms", "enabled": false, "locked": false, "available": false}
             ]}
        ]
    })
}

async fn telegram_linked(n: &Notify, user: Uuid) -> Result<bool, ApiError> {
    let Some(port) = n.users() else {
        return Ok(false);
    };
    let mut conn = n.db().pool().acquire().await.map_err(db_err)?;
    port.has_telegram(&mut conn, user).await.map_err(|e| {
        tracing::error!(error = %e, "notify telegram link lookup failed");
        ApiError::internal()
    })
}

async fn stored(
    pool: &PgPool,
    user: Uuid,
) -> Result<BTreeMap<(String, DeliveryChannel), bool>, sqlx::Error> {
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT category, channel, enabled FROM notify.notification_preferences WHERE user_id = $1",
    )
    .bind(user)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(c, ch, e)| {
            let ch = DeliveryChannel::ALL.into_iter().find(|d| d.key() == ch)?;
            Some(((c, ch), e))
        })
        .collect())
}

async fn build_matrix(n: &Notify, user: Uuid) -> Result<PreferenceMatrix, ApiError> {
    let linked = telegram_linked(n, user).await?;
    let chosen = stored(n.db().pool(), user).await.map_err(db_err)?;
    let providers = n.providers();
    let channels: Vec<DeliveryChannel> = DeliveryChannel::ALL
        .into_iter()
        .filter(|c| *c != DeliveryChannel::Telegram || linked)
        .collect();
    let locale = kit_http::i18n::current();
    Ok(PreferenceMatrix {
        channels: channels
            .iter()
            .map(|c| ChannelInfo {
                channel: *c,
                available: providers.has(*c),
            })
            .collect(),
        categories: n
            .catalog()
            .categories
            .iter()
            .map(|def| PreferenceCategory {
                category: def.key.to_owned(),
                description: def.description.get(locale).to_owned(),
                locked: def.locked,
                channels: channels
                    .iter()
                    .map(|c| PreferenceCell {
                        channel: *c,
                        enabled: def.locked
                            || chosen
                                .get(&(def.key.to_owned(), *c))
                                .copied()
                                .unwrap_or_else(|| c.default_enabled(def)),
                        locked: def.locked,
                        available: providers.has(*c),
                    })
                    .collect(),
            })
            .collect(),
    })
}

pub(crate) async fn get<S>(
    State(s): State<S>,
    caller: Caller,
) -> Result<Json<PreferenceMatrix>, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let user = caller.user()?;
    Ok(Json(build_matrix(&n, user).await?))
}

pub(crate) async fn patch<S>(
    State(s): State<S>,
    caller: Caller,
    JsonBody(body): JsonBody<PreferencesPatch>,
) -> Result<Json<PreferenceMatrix>, ApiError>
where
    Notify: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let n = Notify::from_ref(&s);
    let user = caller.user()?;
    if body.preferences.len() > 64 {
        return Err(ApiError::validation().field("preferences", "field_too_long"));
    }
    let linked = telegram_linked(&n, user).await?;
    // Validate everything first so a refused change applies nothing; the last entry per cell wins.
    let mut changes: BTreeMap<(&'static str, DeliveryChannel), bool> = BTreeMap::new();
    for c in &body.preferences {
        let Some(def) = n.catalog().category(&c.category) else {
            return Err(ApiError::validation().field("preferences", "field_invalid"));
        };
        if c.channel == DeliveryChannel::Telegram && !linked {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "notification_channel_not_linked",
                "Link Telegram first",
            ));
        }
        if def.locked {
            if !c.enabled {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "notification_locked",
                    "This category cannot be switched off",
                ));
            }
            continue;
        }
        changes.insert((def.key, c.channel), c.enabled);
    }
    if !changes.is_empty() {
        let mut tx = n.db().pool().begin().await.map_err(db_err)?;
        for ((cat, ch), enabled) in changes {
            sqlx::query(
                "INSERT INTO notify.notification_preferences (user_id, category, channel, enabled)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (user_id, category, channel)
                 DO UPDATE SET enabled = EXCLUDED.enabled, updated_at = now()",
            )
            .bind(user)
            .bind(cat)
            .bind(ch.key())
            .bind(enabled)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
    }
    Ok(Json(build_matrix(&n, user).await?))
}
