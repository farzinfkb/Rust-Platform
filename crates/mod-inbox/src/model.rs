//! API types and the notification kinds.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Where a list item comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotificationSource {
    /// Written for this user by an event.
    Personal,
    /// A staff broadcast merged in at read time.
    Broadcast,
}

/// A notification as the customer sees it. For personal items `title` and `body` are rendered in
/// the request locale; for broadcasts (`source = broadcast`, `kind = broadcast`) they are the
/// author's text as stored and `params` is empty.
#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "Notification")]
pub struct Notification<K> {
    /// Id of the notification or broadcast; used to mark it as read.
    pub id: Uuid,
    /// What the notification is about.
    pub kind: K,
    /// Always sent by the server; typed optional in the schema so existing client mocks keep
    /// compiling (absent is read as `personal`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<NotificationSource>,
    /// Short headline, plain text.
    pub title: String,
    /// Message text, plain text.
    pub body: String,
    /// Path inside the panel; starts with the application's link prefix.
    pub link: Option<String>,
    /// When it was created; for a broadcast, when it started.
    pub created_at: DateTime<Utc>,
    /// When the caller first read it; `null` while unread.
    pub read_at: Option<DateTime<Utc>>,
    /// Raw event parameters (amounts are rial decimal strings).
    pub params: Value,
}

/// Leaves out the text and the event data: they are personal.
impl<K: std::fmt::Debug> std::fmt::Debug for Notification<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notification")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("source", &self.source)
            .field("created_at", &self.created_at)
            .field("read_at", &self.read_at)
            .finish_non_exhaustive()
    }
}

/// Filter and paging of the caller's notification list.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ListQuery {
    /// `true`: only unread; `false`: only read; absent: all.
    pub unread: Option<bool>,
    /// 1-based page number (default 1). A page past the end is 404.
    pub page: Option<u32>,
    /// Items per page, default 20; larger than 100 is reduced to 100.
    pub page_size: Option<u32>,
}

/// The caller's unread total and newest notification time.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct UnreadCount {
    /// Unread personal notifications plus unread broadcasts the caller can see.
    pub count: i64,
    /// Time of the newest notification of the user (a broadcast counts from its start), read or
    /// not (null when none).
    pub latest_at: Option<DateTime<Utc>>,
}

/// The `type` of an [`InboxStreamEvent`] (also the SSE `event:` name).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
pub enum InboxStreamEventType {
    /// The unread count or the newest notification time of the caller.
    #[serde(rename = "notifications.unread")]
    NotificationsUnread,
}

/// One event of `GET /notifications/stream`, the JSON of its `data:` line: `{type, id, at, data}`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct InboxStreamEvent {
    /// Which event this is.
    #[serde(rename = "type")]
    pub kind: InboxStreamEventType,
    /// Unique event id (UUID v7).
    pub id: Uuid,
    /// When the event was built.
    pub at: DateTime<Utc>,
    /// The caller's unread count, same as `GET /notifications/unread-count`.
    pub data: UnreadCount,
}

impl InboxStreamEvent {
    pub(crate) fn unread(data: UnreadCount) -> Self {
        InboxStreamEvent {
            kind: InboxStreamEventType::NotificationsUnread,
            id: kit_db::new_id(),
            at: Utc::now(),
            data,
        }
    }
}

/// Outcome of marking everything as read.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ReadAllResult {
    /// Notifications that were unread and are now read.
    pub updated: i64,
}

impl<A> Default for UpdateBroadcast<A> {
    fn default() -> Self {
        UpdateBroadcast {
            audience: None,
            title: None,
            body: None,
            link: None,
            active: None,
            ends_at: None,
        }
    }
}

pub(crate) fn page_example<C: crate::InboxCatalog>() -> Value {
    json!({"results": [C::notification_example()], "count": 1})
}

pub(crate) fn unread_example() -> Value {
    json!({"count": 3, "latest_at": "2026-12-13T10:15:00Z"})
}

pub(crate) fn stream_event_example() -> Value {
    json!({
        "type": "notifications.unread",
        "id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a62",
        "at": "2026-12-13T10:15:01Z",
        "data": {"count": 3, "latest_at": "2026-12-13T10:15:00Z"}
    })
}

pub(crate) fn read_all_example() -> Value {
    json!({"updated": 3})
}

// ---------------------------------------------------------------------------------------------
// Staff broadcasts
// ---------------------------------------------------------------------------------------------

/// Longest broadcast or staff message title, in characters.
pub const MAX_TITLE: usize = 150;
/// Longest broadcast or staff message body, in characters.
pub const MAX_BODY: usize = 2000;
/// Longest notification link, in characters.
pub const MAX_LINK: usize = 500;

/// A broadcast as staff see it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "Broadcast")]
pub struct Broadcast<A> {
    /// Id of the broadcast.
    pub id: Uuid,
    /// Who sees the broadcast.
    pub audience: A,
    /// Headline, plain text as written.
    pub title: String,
    /// Message text, plain text as written.
    pub body: String,
    /// Path inside the panel; starts with the application's link prefix.
    pub link: Option<String>,
    /// `false` hides the broadcast from all users.
    pub active: bool,
    /// Users see it from this time. Without `ends_at`, users who joined after this time do not see
    /// it.
    pub starts_at: DateTime<Utc>,
    /// Users stop seeing it at this time; `null` means no end.
    pub ends_at: Option<DateTime<Utc>>,
    /// Staff user who created it.
    pub created_by: Uuid,
    /// When it was created.
    pub created_at: DateTime<Utc>,
    /// When it was last changed.
    pub updated_at: DateTime<Utc>,
    /// Users who marked it read.
    pub read_count: i64,
}

/// Same JSON as `kit_api::Page`, but a named type: the generic `Page<T>` schemas are numbered by
/// registration order, so one more instantiation would renumber the ones the apps reference.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "BroadcastPage")]
pub struct BroadcastPage<A> {
    /// Broadcasts of this page, latest start first.
    pub results: Vec<Broadcast<A>>,
    /// Number of broadcasts matching the filter, over all pages.
    pub count: i64,
}

/// A new broadcast.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "CreateBroadcast")]
pub struct CreateBroadcast<A> {
    /// Who sees the broadcast.
    pub audience: A,
    /// 1..=150 characters, plain text.
    pub title: String,
    /// 1..=2000 characters, plain text.
    pub body: String,
    /// Path inside the panel; must start with the application's link prefix, for example `/panel/`.
    pub link: Option<String>,
    /// `false` creates it hidden. Default: true.
    pub active: Option<bool>,
    /// Users see it from this time (default: now).
    pub starts_at: Option<DateTime<Utc>>,
    /// Users stop seeing it at this time; must be after `starts_at`. Absent or `null`: no end.
    pub ends_at: Option<DateTime<Utc>>,
}

/// Partial update: absent keeps, `null` clears `link` and `ends_at`. An update that changes nothing
/// is answered with the broadcast as it is and leaves no trace in the audit trail.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "UpdateBroadcast")]
pub struct UpdateBroadcast<A> {
    /// New audience; absent keeps the current one.
    pub audience: Option<A>,
    /// New title, 1..=150 characters, plain text; absent keeps the current one.
    pub title: Option<String>,
    /// New body, 1..=2000 characters, plain text; absent keeps the current one.
    pub body: Option<String>,
    /// New app-relative link; `null` or an empty string removes it, absent keeps it.
    #[serde(default, deserialize_with = "double_option")]
    pub link: Option<Option<String>>,
    /// `false` hides the broadcast, `true` shows it again; absent keeps the current value.
    pub active: Option<bool>,
    /// New end time, after `starts_at`; `null` removes the end, absent keeps it.
    #[serde(default, deserialize_with = "double_option")]
    pub ends_at: Option<Option<DateTime<Utc>>>,
}

fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// Filter and paging of the staff broadcast list.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct BroadcastListQuery {
    /// `true`: only active; `false`: only deactivated; absent: all.
    pub active: Option<bool>,
    /// 1-based page number (default 1). A page past the end is 404.
    pub page: Option<u32>,
    /// Items per page, default 20; larger than 100 is reduced to 100.
    pub page_size: Option<u32>,
}

pub(crate) fn broadcast_example() -> Value {
    json!({
        "id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a70",
        "audience": "all",
        "title": "Scheduled maintenance",
        "body": "The panel will be unavailable on Friday from 02:00 to 03:00.",
        "link": null,
        "active": true,
        "starts_at": "2026-12-13T10:00:00Z",
        "ends_at": null,
        "created_by": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a01",
        "created_at": "2026-12-13T10:00:00Z",
        "updated_at": "2026-12-13T10:00:00Z",
        "read_count": 12
    })
}

pub(crate) fn broadcast_page_example() -> Value {
    json!({"results": [broadcast_example()], "count": 1})
}

// ---------------------------------------------------------------------------------------------
// Staff messages to chosen users
// ---------------------------------------------------------------------------------------------

/// At most this many ids in `user_ids` per send, duplicates included.
pub const MAX_RECIPIENTS: usize = 500;
pub(crate) const MIN_REASON: usize = 3;
pub(crate) const MAX_REASON: usize = 500;

/// A plain-text message from staff to chosen users.
#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendNotification {
    /// 1..=500 user ids, duplicates included; a user listed twice gets the message once. Each is checked against the user directory.
    pub user_ids: Vec<Uuid>,
    /// 1..=150 characters, plain text (markup such as `<b>` is refused).
    pub title: String,
    /// 1..=2000 characters, plain text (markup is refused).
    pub body: String,
    /// Why staff send this, 3..=500 characters. Kept in the audit row, never shown to users.
    pub reason: String,
}

/// Leaves out the message and the reason: they are personal.
impl std::fmt::Debug for SendNotification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendNotification")
            .field("recipients", &self.user_ids.len())
            .finish_non_exhaustive()
    }
}

/// What one send did. The three outcome counts add up to `requested`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SendResult {
    /// Id of this send (the audit row). A replay with the same `Idempotency-Key` returns it again.
    pub id: Uuid,
    /// Distinct user ids in the request.
    pub requested: i64,
    /// Users who got the notification in their inbox.
    pub delivered: i64,
    /// Ids the user directory does not know.
    pub skipped_unknown: i64,
    /// Erased accounts, skipped.
    pub skipped_deleted: i64,
    /// When the message was first sent.
    pub created_at: DateTime<Utc>,
}

pub(crate) fn send_result_example() -> Value {
    json!({
        "id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a80",
        "requested": 3,
        "delivered": 2,
        "skipped_unknown": 1,
        "skipped_deleted": 0,
        "created_at": "2026-12-15T10:00:00Z"
    })
}
