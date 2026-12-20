//! Storage: loading the groups and replacing one under a row lock with audit and outbox event.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::ApiError;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use sqlx::PgConnection;

use crate::model::{
    AdminSiteSettings, PublicCommerce, PublicSiteSettings, SiteBrand, SiteBrandOut, SiteBrandView,
    SiteCommerce, SiteCommerceView, SiteContact, SiteContactView, SiteGroup,
};
use crate::util::{db_err, precondition_failed};

/// A group as stored: the typed value plus its version and who saved it.
#[derive(Debug, Clone)]
pub(crate) struct Stored<T> {
    pub value: T,
    pub version: i32,
    pub updated_at: DateTime<Utc>,
    pub updated_by: Option<Uuid>,
}

#[derive(Debug, Clone)]
pub(crate) struct AllGroups {
    pub brand: Stored<SiteBrand>,
    pub contact: Stored<SiteContact>,
    pub commerce: Stored<SiteCommerce>,
}

#[derive(sqlx::FromRow)]
struct Row {
    key: String,
    value: serde_json::Value,
    version: i32,
    updated_at: DateTime<Utc>,
    updated_by: Option<Uuid>,
}

/// A stored document that no longer fits the type is a data error, never silently defaulted
/// (a maintenance switch must not flip off because of a bad row).
fn decode<T: DeserializeOwned>(row: Row) -> Result<Stored<T>, sqlx::Error> {
    let value = serde_json::from_value(row.value).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
    Ok(Stored {
        value,
        version: row.version,
        updated_at: row.updated_at,
        updated_by: row.updated_by,
    })
}

const COLS: &str = "key, value, version, updated_at, updated_by";

/// One group (optionally locking its row).
pub(crate) async fn load_group<T: DeserializeOwned>(
    conn: &mut PgConnection,
    group: SiteGroup,
    lock: bool,
) -> Result<Stored<T>, sqlx::Error> {
    let sql = if lock {
        format!("SELECT {COLS} FROM settings.groups WHERE key = $1 FOR UPDATE")
    } else {
        format!("SELECT {COLS} FROM settings.groups WHERE key = $1")
    };
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(group.key())
        .fetch_one(&mut *conn)
        .await?;
    decode(row)
}

/// Every group, from one statement (one consistent snapshot).
pub(crate) async fn load_all(conn: &mut PgConnection) -> Result<AllGroups, sqlx::Error> {
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM settings.groups"
    )))
    .fetch_all(&mut *conn)
    .await?;
    let (mut brand, mut contact, mut commerce) = (None, None, None);
    for row in rows {
        match SiteGroup::parse(&row.key) {
            Some(SiteGroup::Brand) => brand = Some(decode(row)?),
            Some(SiteGroup::Contact) => contact = Some(decode(row)?),
            Some(SiteGroup::Commerce) => commerce = Some(decode(row)?),
            None => {}
        }
    }
    match (brand, contact, commerce) {
        (Some(brand), Some(contact), Some(commerce)) => Ok(AllGroups {
            brand,
            contact,
            commerce,
        }),
        _ => Err(sqlx::Error::RowNotFound),
    }
}

impl AllGroups {
    pub(crate) fn admin_view(self, brand: SiteBrandOut) -> AdminSiteSettings {
        AdminSiteSettings {
            brand: SiteBrandView {
                version: self.brand.version,
                updated_at: self.brand.updated_at,
                updated_by: self.brand.updated_by,
                updated_by_name: None,
                value: brand,
            },
            contact: SiteContactView {
                version: self.contact.version,
                updated_at: self.contact.updated_at,
                updated_by: self.contact.updated_by,
                updated_by_name: None,
                value: self.contact.value,
            },
            commerce: SiteCommerceView {
                version: self.commerce.version,
                updated_at: self.commerce.updated_at,
                updated_by: self.commerce.updated_by,
                updated_by_name: None,
                value: self.commerce.value,
            },
        }
    }

    /// The `ETag` of the public view: the three versions plus, when the brand has resolved
    /// image URLs, a 64-bit FNV-1a hash of them and the image metadata (`"s2.1.4"` or `"s2.1.4.9f3c..."`). The URLs
    /// come from the media module, not from this module's versions, so they are part of the tag:
    /// it changes whenever the served body would.
    pub(crate) fn public_etag(
        &self,
        brand: &SiteBrandOut,
        rates: &std::collections::BTreeMap<String, i64>,
    ) -> String {
        let mut base = format!(
            "s{}.{}.{}",
            self.brand.version, self.contact.version, self.commerce.version
        );
        // Display rates come from the pricing module, so they are part of the tag.
        for (code, r) in rates {
            base.push_str(&format!(".{code}{r}"));
        }
        let width = brand.logo_width.map(|v| v.to_string());
        let height = brand.logo_height.map(|v| v.to_string());
        let parts = [
            &brand.logo_url,
            &brand.favicon_url,
            &width,
            &height,
            &brand.favicon_type,
        ];
        if parts.iter().all(|p| p.is_none()) {
            return format!("\"{base}\"");
        }
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for part in parts {
            for b in part.as_deref().unwrap_or("").bytes().chain([0u8]) {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
        format!("\"{base}.{h:x}\"")
    }

    /// Only what visitors may see: no top-up bounds, no actor ids, no versions.
    pub(crate) fn public_view(
        self,
        brand: SiteBrandOut,
        display_rates: std::collections::BTreeMap<String, i64>,
    ) -> PublicSiteSettings {
        PublicSiteSettings {
            brand,
            contact: self.contact.value,
            commerce: PublicCommerce {
                maintenance: self.commerce.value.maintenance,
                orders_paused: self.commerce.value.orders_paused,
                announcement: self.commerce.value.announcement,
                locale_currencies: self.commerce.value.locale_currencies,
                display_rates,
            },
        }
    }
}

/// Outcome of [`replace_group`].
pub(crate) struct Replaced {
    /// The group's version after the call.
    pub version: i32,
    /// False when the document equals the stored one (nothing written).
    pub changed: bool,
}

/// Replaces one group inside the caller's transaction: locks the row, checks the version
/// (412 when stale), writes the new document, bumps the version, adds the audit row and queues
/// `settings.changed`. An identical document is a no-op (no version bump, no audit, no event).
pub(crate) async fn replace_group<T>(
    conn: &mut PgConnection,
    group: SiteGroup,
    actor: Uuid,
    expected_version: i32,
    next: &T,
) -> Result<Replaced, ApiError>
where
    T: Serialize + DeserializeOwned,
{
    let current: Stored<T> = load_group(&mut *conn, group, true).await.map_err(db_err)?;
    if current.version != expected_version {
        return Err(precondition_failed());
    }
    let before = serde_json::to_value(&current.value).map_err(|e| {
        tracing::error!(error = %e, "settings serialization");
        ApiError::internal()
    })?;
    let after = serde_json::to_value(next).map_err(|e| {
        tracing::error!(error = %e, "settings serialization");
        ApiError::internal()
    })?;
    if before == after {
        return Ok(Replaced {
            version: current.version,
            changed: false,
        });
    }
    let version: i32 = sqlx::query_scalar(
        "UPDATE settings.groups
            SET value = $2, version = version + 1, updated_at = now(), updated_by = $3
          WHERE key = $1 RETURNING version",
    )
    .bind(group.key())
    .bind(&after)
    .bind(actor)
    .fetch_one(&mut *conn)
    .await
    .map_err(db_err)?;
    sqlx::query(
        "INSERT INTO settings.audit (id, group_key, actor_id, before, after)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(kit_db::new_id())
    .bind(group.key())
    .bind(actor)
    .bind(&before)
    .bind(&after)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    // Group key only: no values, no actor.
    kit_jobs::enqueue(
        &mut *conn,
        kit_jobs::Job::new(crate::CHANGED_EVENT, json!({"group": group.key()})).dedupe_key(
            format!("{}:{}:{version}", crate::CHANGED_EVENT, group.key()),
        ),
    )
    .await
    .map_err(db_err)?;
    Ok(Replaced {
        version,
        changed: true,
    })
}
