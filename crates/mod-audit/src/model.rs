//! API types of the audit viewer.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Filters and paging of `GET /admin/audit`.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct AuditQuery {
    /// Rows at or after this instant (RFC 3339).
    #[serde(default)]
    pub from: Option<DateTime<Utc>>,
    /// Rows before this instant (RFC 3339, exclusive).
    #[serde(default)]
    pub to: Option<DateTime<Utc>>,
    /// The user who acted.
    #[serde(default)]
    pub actor: Option<Uuid>,
    /// Module names, comma separated (`orders`, `auth`, `settings`, ...); default all.
    #[serde(default)]
    pub source: Option<String>,
    /// Action prefix (`orders.`, `auth.user.`, `inventory.item_reveal`); lowercase, digits, `_`
    /// and `.` only.
    #[serde(default)]
    pub action: Option<String>,
    /// `kind` or `kind:<uuid>` (for example `order:0193...`).
    #[serde(default)]
    pub object: Option<String>,
    /// The `next_cursor` of the previous page; opaque.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Page size, 1 to 200 (default 50).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Filters of `GET /admin/audit/export` (no paging: the export is capped at 50 000 rows).
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct AuditExportQuery {
    #[serde(default)]
    pub from: Option<DateTime<Utc>>,
    #[serde(default)]
    pub to: Option<DateTime<Utc>>,
    #[serde(default)]
    pub actor: Option<Uuid>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub object: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AuditItem {
    /// The source row's id (unique across modules).
    pub id: Uuid,
    /// The module the row came from.
    pub source: String,
    pub at: DateTime<Utc>,
    /// Absent for system actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<Uuid>,
    /// Display name (never e-mail or phone); `#<8 hex>` when unnamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
    /// Namespaced action such as `orders.transition`.
    pub action: String,
    pub object_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_id: Option<Uuid>,
    /// One masked line: allow-listed facts (statuses, field names, ids, counts), never values,
    /// reasons, notes or contact data.
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AuditPage {
    pub results: Vec<AuditItem>,
    /// Pass as `cursor` for the next page; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One user in the actor picker.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AuditActor {
    pub id: Uuid,
    /// Display name (never e-mail or phone); `#<8 hex>` when unnamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AuditActorList {
    /// At most 500, ordered by name.
    pub results: Vec<AuditActor>,
}

/// What the `source` and `object` filters accept.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AuditKinds {
    /// Module names for the `source` filter.
    pub sources: Vec<String>,
    /// Object kinds for the `object` filter (`kind` or `kind:<uuid>`).
    pub object_kinds: Vec<String>,
}

pub(crate) fn actors_example() -> Value {
    json!({"results": [{"id": "0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c05", "name": "Sara"}]})
}

pub(crate) fn kinds_example() -> Value {
    json!({"sources": ["auth", "orders"], "object_kinds": ["order", "user"]})
}

pub(crate) fn page_example() -> Value {
    json!({
        "results": [{
            "id": "0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c10",
            "source": "orders",
            "at": "2026-12-15T09:30:00Z",
            "actor_id": "0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c05",
            "actor_name": "Sara",
            "action": "orders.transition",
            "object_kind": "order",
            "object_id": "0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c01",
            "summary": "from=in_progress to=completed"
        }],
        "next_cursor": "MTc2NTc4ODYwMDAwMDAwMC4wMTkzYTFkMi03YTQwLTdjM2UtOWEyZi01ZjFkMWEyYjNjMTA"
    })
}

pub(crate) fn csv_example() -> Value {
    json!(
        "id,source,at,actor_id,actor_name,action,object_kind,object_id,summary\r\n0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c10,orders,2026-12-15T09:30:00Z,0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c05,Sara,orders.transition,order,0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c01,from=in_progress to=completed\r\n"
    )
}

/// Filters and paging of `GET /admin/audit/http`.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct HttpLogQuery {
    /// Rows at or after this instant (RFC 3339).
    #[serde(default)]
    pub from: Option<DateTime<Utc>>,
    /// Rows before this instant (RFC 3339, exclusive).
    #[serde(default)]
    pub to: Option<DateTime<Utc>>,
    /// The user (or token owner) who made the call.
    #[serde(default)]
    pub principal: Option<Uuid>,
    /// `staff`, `customer` or `token`.
    #[serde(default)]
    pub kind: Option<String>,
    /// Route template prefix, for example `/api/v1/admin/orders`.
    #[serde(default)]
    pub route: Option<String>,
    /// `POST`, `PUT`, `PATCH` or `DELETE`.
    #[serde(default)]
    pub method: Option<String>,
    /// One status (`404`) or a class (`5xx`).
    #[serde(default)]
    pub status: Option<String>,
    /// The `next_cursor` of the previous page; opaque.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Page size, 1 to 200 (default 50).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// One authenticated mutating call. No body, query string or header is ever stored.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct HttpLogItem {
    pub id: Uuid,
    pub at: DateTime<Utc>,
    pub principal_id: Uuid,
    /// Display name (never e-mail or phone); `#<8 hex>` when unnamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal_name: Option<String>,
    /// `staff`, `customer` or `token`.
    pub principal_kind: String,
    pub method: String,
    /// The matched route template (`/api/v1/admin/orders/{id}`), never the raw path.
    pub route: String,
    pub status: u16,
    pub duration_ms: u32,
    pub request_id: String,
    /// Caller network: IPv4 `/24` or IPv6 `/48`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_prefix: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct HttpLogPage {
    pub results: Vec<HttpLogItem>,
    /// Pass as `cursor` for the next page; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

pub(crate) fn http_page_example() -> Value {
    json!({
        "results": [{
            "id": "0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c20",
            "at": "2026-12-19T09:30:00Z",
            "principal_id": "0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c05",
            "principal_name": "Sara",
            "principal_kind": "staff",
            "method": "PATCH",
            "route": "/api/v1/admin/orders/{id}",
            "status": 200,
            "duration_ms": 42,
            "request_id": "0193a1d2-7a40-7c3e-9a2f-5f1d1a2b3c21",
            "ip_prefix": "203.0.113.0/24"
        }],
        "next_cursor": "MTc2NTc4ODYwMDAwMDAwMC4wMTkzYTFkMi03YTQwLTdjM2UtOWEyZi01ZjFkMWEyYjNjMTA"
    })
}
