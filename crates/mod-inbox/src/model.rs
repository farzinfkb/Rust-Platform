//! API types and the notification kinds.

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    InvoicePaid,
    OrderStatusChanged,
    OrderDelivered,
    OrderRefunded,
    WalletTopupSucceeded,
    TicketReplied,
    FxPaid,
    FxDone,
    FxFailed,
    /// A completed order is about to expire (decisions §58).
    OrderExpiryReminder,
    /// You invited someone and their first purchase earned you a reward.
    ReferralInviterRewarded,
    /// Your first purchase earned you a referral reward.
    ReferralRefereeRewarded,
    /// The welcome voucher was granted to you.
    WelcomeVoucher,
    /// Support replaced your phone number or e-mail (decisions §64).
    ContactChangedByStaff,
    /// A staff broadcast (title and body are the author's text, not localized).
    Broadcast,
    /// A staff message to chosen users (decisions §90). `params` holds the author's plain-text
    /// `title` and `body`; they are shown as written, not localized, and are never HTML.
    StaffMessage,
    /// A staff member asked for leave; told to the approvers (decisions §101).
    HrLeaveRequested,
    /// A pending leave request was withdrawn by its owner; told to the approvers (decisions §101).
    HrLeaveCancelled,
    /// A manager approved or rejected your leave request (decisions §101).
    HrLeaveDecided,
    /// An HR announcement was posted; `params` holds the author's `title` (decisions §101).
    HrAnnouncement,
    /// A proposal you made was decided or expired (decisions §107). `params` holds the
    /// `proposal_id`, the final `status` and the `proposal_kind` token.
    ProposalDecided,
}

impl NotificationKind {
    pub const ALL: [NotificationKind; 21] = [
        NotificationKind::InvoicePaid,
        NotificationKind::OrderStatusChanged,
        NotificationKind::OrderDelivered,
        NotificationKind::OrderRefunded,
        NotificationKind::WalletTopupSucceeded,
        NotificationKind::TicketReplied,
        NotificationKind::FxPaid,
        NotificationKind::FxDone,
        NotificationKind::FxFailed,
        NotificationKind::OrderExpiryReminder,
        NotificationKind::ReferralInviterRewarded,
        NotificationKind::ReferralRefereeRewarded,
        NotificationKind::WelcomeVoucher,
        NotificationKind::ContactChangedByStaff,
        NotificationKind::Broadcast,
        NotificationKind::StaffMessage,
        NotificationKind::HrLeaveRequested,
        NotificationKind::HrLeaveCancelled,
        NotificationKind::HrLeaveDecided,
        NotificationKind::HrAnnouncement,
        NotificationKind::ProposalDecided,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            NotificationKind::InvoicePaid => "invoice_paid",
            NotificationKind::OrderStatusChanged => "order_status_changed",
            NotificationKind::OrderDelivered => "order_delivered",
            NotificationKind::OrderRefunded => "order_refunded",
            NotificationKind::WalletTopupSucceeded => "wallet_topup_succeeded",
            NotificationKind::TicketReplied => "ticket_replied",
            NotificationKind::FxPaid => "fx_paid",
            NotificationKind::FxDone => "fx_done",
            NotificationKind::FxFailed => "fx_failed",
            NotificationKind::OrderExpiryReminder => "order_expiry_reminder",
            NotificationKind::ReferralInviterRewarded => "referral_inviter_rewarded",
            NotificationKind::ReferralRefereeRewarded => "referral_referee_rewarded",
            NotificationKind::WelcomeVoucher => "welcome_voucher",
            NotificationKind::ContactChangedByStaff => "contact_changed_by_staff",
            NotificationKind::Broadcast => "broadcast",
            NotificationKind::StaffMessage => "staff_message",
            NotificationKind::HrLeaveRequested => "hr_leave_requested",
            NotificationKind::HrLeaveCancelled => "hr_leave_cancelled",
            NotificationKind::HrLeaveDecided => "hr_leave_decided",
            NotificationKind::HrAnnouncement => "hr_announcement",
            NotificationKind::ProposalDecided => "proposal_decided",
        }
    }

    pub fn parse(s: &str) -> Option<NotificationKind> {
        NotificationKind::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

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
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Notification {
    pub id: Uuid,
    pub kind: NotificationKind,
    /// Always sent by the server; typed optional in the schema so existing client mocks keep
    /// compiling (absent is read as `personal`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<NotificationSource>,
    pub title: String,
    pub body: String,
    /// Panel-relative path (always starts with `/panel/`).
    pub link: Option<String>,
    pub created_at: DateTime<Utc>,
    pub read_at: Option<DateTime<Utc>>,
    /// Raw event parameters (amounts are rial decimal strings).
    pub params: Value,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ListQuery {
    /// `true`: only unread; `false`: only read; absent: all.
    pub unread: Option<bool>,
    pub page: Option<u32>,
    pub page_size: Option<u32>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct UnreadCount {
    pub count: i64,
    /// Time of the newest notification of the user (a broadcast counts from its start), read or
    /// not (null when none).
    pub latest_at: Option<DateTime<Utc>>,
}

/// The `type` of an [`InboxStreamEvent`] (also the SSE `event:` name).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
pub enum InboxStreamEventType {
    #[serde(rename = "notifications.unread")]
    NotificationsUnread,
}

/// One event of `GET /notifications/stream`, the JSON of its `data:` line (decisions §6
/// "Realtime via SSE": `{type, id, at, data}`).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct InboxStreamEvent {
    #[serde(rename = "type")]
    pub kind: InboxStreamEventType,
    /// Unique event id (UUID v7).
    pub id: Uuid,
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

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ReadAllResult {
    /// Notifications that were unread and are now read.
    pub updated: i64,
}

pub(crate) fn notification_example() -> Value {
    json!({
        "id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a60",
        "kind": "invoice_paid",
        "source": "personal",
        "title": "Invoice paid",
        "body": "Invoice INV-1042 for 1,250,000 toman was paid.",
        "link": "/panel/invoices/0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a61",
        "created_at": "2026-12-13T10:15:00Z",
        "read_at": null,
        "params": {"invoice_id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a61", "number": "INV-1042", "total": "12500000"}
    })
}

pub(crate) fn page_example() -> Value {
    json!({"results": [notification_example()], "count": 1})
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

pub const MAX_TITLE: usize = 150;
pub const MAX_BODY: usize = 2000;
pub const MAX_LINK: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    /// Every signed-in user.
    All,
    /// Users without the reseller permission.
    Customers,
    /// Users with the reseller permission.
    Resellers,
}

impl Audience {
    pub fn as_str(self) -> &'static str {
        match self {
            Audience::All => "all",
            Audience::Customers => "customers",
            Audience::Resellers => "resellers",
        }
    }

    pub fn parse(s: &str) -> Option<Audience> {
        [Audience::All, Audience::Customers, Audience::Resellers]
            .into_iter()
            .find(|a| a.as_str() == s)
    }
}

/// A broadcast as staff see it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Broadcast {
    pub id: Uuid,
    pub audience: Audience,
    pub title: String,
    pub body: String,
    /// Panel-relative path (always starts with `/panel/`).
    pub link: Option<String>,
    pub active: bool,
    pub starts_at: DateTime<Utc>,
    pub ends_at: Option<DateTime<Utc>>,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Users who marked it read.
    pub read_count: i64,
}

/// Same JSON as `kit_api::Page`, but a named type: the generic `Page<T>` schemas are numbered by
/// registration order, so one more instantiation would renumber the ones the apps reference.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct BroadcastPage {
    pub results: Vec<Broadcast>,
    pub count: i64,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CreateBroadcast {
    pub audience: Audience,
    /// 1..=150 characters, plain text.
    pub title: String,
    /// 1..=2000 characters, plain text.
    pub body: String,
    /// Panel-relative path starting with `/panel/`.
    pub link: Option<String>,
    /// Default: now (and `active` default: true).
    pub active: Option<bool>,
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
}

/// Partial update: absent keeps, `null` clears `link` and `ends_at`.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct UpdateBroadcast {
    pub audience: Option<Audience>,
    pub title: Option<String>,
    pub body: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub link: Option<Option<String>>,
    pub active: Option<bool>,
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

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct BroadcastListQuery {
    /// `true`: only active; `false`: only deactivated; absent: all.
    pub active: Option<bool>,
    pub page: Option<u32>,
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
// Staff messages to chosen users (decisions §90)
// ---------------------------------------------------------------------------------------------

/// At most this many distinct recipients per send.
pub const MAX_RECIPIENTS: usize = 500;
pub const MIN_REASON: usize = 3;
pub const MAX_REASON: usize = 500;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendNotification {
    /// 1..=500 user ids (duplicates are folded). Each is checked against the user directory.
    pub user_ids: Vec<Uuid>,
    /// 1..=150 characters, plain text (markup such as `<b>` is refused).
    pub title: String,
    /// 1..=2000 characters, plain text (markup is refused).
    pub body: String,
    /// Why staff send this, 3..=500 characters. Kept in the audit row, never shown to users.
    pub reason: String,
}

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
    /// Erased accounts (decisions §79), skipped.
    pub skipped_deleted: i64,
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
