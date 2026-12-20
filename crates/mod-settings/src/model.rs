//! The module's own API types: the audit trail. Group documents and views are the app's
//! (see [`crate::SettingsCatalog`]).

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(rename = "SiteAuditQuery")]
pub struct SiteAuditQuery<G> {
    #[serde(flatten)]
    pub page: kit_api::PageQuery,
    pub group: Option<G>,
    pub actor_id: Option<Uuid>,
    /// `-at` (default, newest first) or `at`.
    pub ordering: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "SiteAuditEntry")]
pub struct SiteAuditEntry<G> {
    pub id: Uuid,
    pub group: G,
    pub actor_id: Uuid,
    /// Display name of `actor_id`; absent when it cannot be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
    /// The group's document before and after the change.
    pub before: Value,
    pub after: Value,
    pub at: DateTime<Utc>,
}
