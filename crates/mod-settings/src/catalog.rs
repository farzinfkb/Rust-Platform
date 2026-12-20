//! What an app supplies: its settings groups, their typed documents and the views built from them.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_http::ApiError;
use schemars::JsonSchema;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use sqlx::PgConnection;

/// One stored group as the module hands it to the catalog.
#[derive(Debug, Clone)]
pub struct GroupDoc {
    pub key: &'static str,
    /// The stored document (`{}` until the first save: the catalog applies its defaults).
    pub value: Value,
    /// Starts at 1; the `ETag` / `If-Match` token of the group.
    pub version: i32,
    pub updated_at: DateTime<Utc>,
    /// The staff member who saved it last; `None` until the first save.
    pub updated_by: Option<Uuid>,
    /// Display name of `updated_by` (staff views only, when the directory is wired in).
    pub updated_by_name: Option<String>,
}

impl GroupDoc {
    /// The document as the app's type. A stored document that no longer fits is an error, never
    /// silently defaulted (a maintenance switch must not flip off because of a bad row).
    pub fn typed<T: DeserializeOwned>(&self) -> Result<T, ApiError> {
        serde_json::from_value(self.value.clone()).map_err(|e| {
            tracing::error!(group = self.key, error = %e, "settings: stored document does not fit its type");
            ApiError::internal()
        })
    }
}

/// Every group of the catalog, in [`SettingsCatalog::groups`] order.
#[derive(Debug, Clone)]
pub struct GroupDocs(pub Vec<GroupDoc>);

impl GroupDocs {
    /// The group with this key.
    ///
    /// # Panics
    /// When `key` is not one of the catalog's groups (a programming error in the catalog).
    #[must_use]
    pub fn get(&self, key: &str) -> &GroupDoc {
        self.0
            .iter()
            .find(|d| d.key == key)
            .unwrap_or_else(|| panic!("settings group {key} is not in the catalog"))
    }

    /// Shorthand for `get(key).typed()`.
    pub fn typed<T: DeserializeOwned>(&self, key: &str) -> Result<T, ApiError> {
        self.get(key).typed()
    }
}

/// The public view and its `ETag`. The tag must change whenever the body would, including data
/// the catalog pulls from other modules (resolved media URLs, rates).
pub struct PublicView<P> {
    pub body: P,
    pub etag: String,
}

/// The app's settings: groups, validation and views. The module stores one JSON document per
/// group with a version, audits every change and serves the routes; the catalog owns the types.
///
/// Implementations keep their own ports (media, rates, ...) as fields.
#[async_trait]
pub trait SettingsCatalog: Send + Sync + 'static {
    /// The group as it appears in paths and the audit trail (a string enum).
    type Group: Copy + Eq + Send + Sync + JsonSchema + Serialize + DeserializeOwned + 'static;
    /// The `PUT` body as documented (usually an untagged enum of the group documents).
    type Body: JsonSchema;
    /// `GET /admin/settings` and the `PUT` answer.
    type Admin: JsonSchema + Serialize + Send;
    /// `GET /settings/public`.
    type Public: JsonSchema + Serialize + Send;

    fn groups() -> &'static [Self::Group];
    fn key(group: Self::Group) -> &'static str;

    fn parse(key: &str) -> Option<Self::Group> {
        Self::groups()
            .iter()
            .copied()
            .find(|g| Self::key(*g) == key)
    }

    /// The stored document as its type serialises it (defaults filled in), so an unchanged save
    /// is recognised and the audit trail shows whole documents. Usually
    /// `serde_json::to_value(serde_json::from_value::<T>(stored)?)`.
    fn normalize(group: Self::Group, stored: Value) -> Result<Value, ApiError>;

    /// Checks and normalises a `PUT` body for `group`; returns the document to store. Runs before
    /// the row lock, inside the saving transaction. A body that does not fit is 422.
    async fn validate(
        &self,
        conn: &mut PgConnection,
        group: Self::Group,
        body: Value,
    ) -> Result<Value, ApiError>;

    /// The staff view of every group.
    async fn admin(
        &self,
        conn: &mut PgConnection,
        docs: GroupDocs,
    ) -> Result<Self::Admin, ApiError>;

    /// The public view and its `ETag`.
    async fn public(
        &self,
        conn: &mut PgConnection,
        docs: GroupDocs,
    ) -> Result<PublicView<Self::Public>, ApiError>;

    fn admin_example() -> Value;
    fn public_example() -> Value;
    /// One page of the audit trail (`Page<SiteAuditEntry>`).
    fn audit_example() -> Value;
}
