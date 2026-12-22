//! The module's own API types: the audit trail. Group documents and views are the app's
//! (see [`crate::SettingsCatalog`]).

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Filters and paging of the settings audit trail.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(rename = "SiteAuditQuery")]
pub struct SiteAuditQuery<G> {
    /// Which page to return.
    #[serde(flatten)]
    pub page: kit_api::PageQuery,
    /// Only changes to this group.
    pub group: Option<G>,
    /// Only changes made by this user.
    pub actor_id: Option<Uuid>,
    /// `-at` (default, newest first) or `at`.
    pub ordering: Option<String>,
}

/// One recorded change to a settings group.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "SiteAuditEntry")]
pub struct SiteAuditEntry<G> {
    /// Id of the audit entry.
    pub id: Uuid,
    /// The group that changed.
    pub group: G,
    /// The user who made the change.
    pub actor_id: Uuid,
    /// Display name of `actor_id`; absent when it cannot be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
    /// The group's document before the change.
    pub before: Value,
    /// The document after the change.
    pub after: Value,
    /// When the change was made.
    pub at: DateTime<Utc>,
}
