//! In-app notifications (the bell): decisions, "In-app notifications: mod-inbox".
//!
//! * Only `kind` + `params` are stored; title and body are rendered at read time in the request
//!   locale (`Accept-Language`, fa default), so wording fixes and new locales apply to old rows.
//! * Notifications come from outbox events ([`handle_event`], registered by the app-server for
//!   each of [`EVENT_KINDS`]); `dedupe_key` makes replays harmless.
//! * Every endpoint is scoped to the caller; another user's id answers 404.
//! * `link` is always a panel-relative path (`/panel/...`), built in one place ([`link_for`]).

mod audit_source;
pub use audit_source::AuditService;
mod admin;
mod api;
mod events;
mod messages;
mod model;
mod render;
mod send;
mod stream;

use std::sync::Arc;

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations};
use ports::users::UserDirectoryPort;

pub use events::{
    CONTACT_CHANGED_BY_STAFF_EVENT, DELIVERY_UPDATED_EVENT, EVENT_KINDS, FX_DONE_EVENT,
    FX_EVENT_KINDS, FX_FAILED_EVENT, FX_PAID_EVENT, HR_ANNOUNCEMENT_POSTED_EVENT,
    HR_LEAVE_CANCELLED_EVENT, HR_LEAVE_DECIDED_EVENT, HR_LEAVE_REQUESTED_EVENT, INVOICE_PAID_EVENT,
    NewNotification, ORDER_EXPIRY_REMINDER_EVENT, ORDER_REFUNDED_EVENT, ORDER_STATUS_CHANGED_EVENT,
    PAYMENT_SUCCEEDED_EVENT, PROPOSAL_DECIDED_EVENT, REFERRAL_REWARDED_EVENT, TICKET_REPLIED_EVENT,
    WELCOME_GRANTED_EVENT, handle_event, handle_expiry_reminder, insert_plans, link_for, plan,
    plan_all, plan_expiry_reminder, plan_hr,
};
pub use messages::MESSAGES;
pub use model::{
    Audience, Broadcast, BroadcastListQuery, BroadcastPage, CreateBroadcast, InboxStreamEvent,
    InboxStreamEventType, ListQuery, Notification, NotificationKind, NotificationSource,
    ReadAllResult, SendNotification, SendResult, UnreadCount, UpdateBroadcast,
};
pub use render::{render, toman};

pub static MIGRATIONS: ModuleMigrations = ModuleMigrations {
    schema: "inbox",
    baseline: None,
    items: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "broadcasts",
            sql: include_str!("../migrations/0002_broadcasts.sql"),
        },
        Migration {
            version: 3,
            name: "targeted_sends",
            sql: include_str!("../migrations/0003_targeted_sends.sql"),
        },
    ],
};

/// `notifications.manage` writes staff broadcasts; `notifications.send` sends a message to chosen
/// users (decisions §90, seeded into no role); the customer endpoints are the caller's own data.
pub const PERMISSIONS: &[&str] = &["notifications.manage", "notifications.send"];

/// Module state: the database.
#[derive(Clone)]
pub struct Inbox {
    db: Db,
    /// Account creation times: a user does not see broadcasts from before they joined.
    users: Arc<dyn UserDirectoryPort>,
    /// Realtime fan-in for `GET /notifications/stream`; shared by every clone.
    hub: Arc<stream::Hub>,
}

impl Inbox {
    pub fn new(db: Db, users: Arc<dyn UserDirectoryPort>) -> Self {
        Inbox {
            db,
            users,
            hub: Arc::new(stream::Hub::new()),
        }
    }

    pub(crate) fn users(&self) -> &dyn UserDirectoryPort {
        &*self.users
    }

    pub fn db(&self) -> &Db {
        &self.db
    }
}

const fn err(status: u16, code: &'static str) -> ErrorSpec {
    ErrorSpec { status, code }
}

const LIST_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(422, "validation_failed")];
const STREAM_ERRORS: &[ErrorSpec] = &[err(429, "rate_limited")];
const NOT_FOUND: &[ErrorSpec] = &[err(404, "not_found")];
const BROADCAST_CREATE_ERRORS: &[ErrorSpec] = &[err(422, "validation_failed")];
const SEND_ERRORS: &[ErrorSpec] = &[
    err(422, "validation_failed"),
    err(422, "idempotency_mismatch"),
];
const BROADCAST_UPDATE_ERRORS: &[ErrorSpec] =
    &[err(404, "not_found"), err(422, "validation_failed")];

/// The module's routes.
pub fn routes<S>() -> Vec<Route<S>>
where
    Inbox: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{get, patch, post};
    vec![
        Route::new(
            Method::Get,
            "/api/v1/notifications",
            "listNotifications",
            Access::Authenticated,
            get(api::list::<S>),
        )
        .doc(
            "notifications",
            "The caller's notifications and the staff broadcasts visible to them, newest first (personal titles and bodies in the request locale; broadcasts as written by staff)",
        )
        .query::<ListQuery>()
        .returns::<kit_api::Page<Notification>>(200, model::page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/notifications/unread-count",
            "unreadNotificationCount",
            Access::Authenticated,
            get(api::unread_count::<S>),
        )
        .doc(
            "notifications",
            "Unread count and the newest notification time (read or not), for the bell",
        )
        .returns::<UnreadCount>(200, model::unread_example),
        Route::new(
            Method::Get,
            "/api/v1/notifications/stream",
            "streamNotifications",
            Access::Authenticated,
            get(stream::stream::<S>),
        )
        .doc(
            "notifications",
            "Server-sent events (text/event-stream): `notifications.unread` with {count, latest_at} on connect and whenever the caller's unread count or newest time changes; `: ping` comment every 25 s; `retry: 5000`. No message bodies: refetch the list. At most 5 open streams per user (429). EventSource reconnects by itself",
        )
        .event_stream::<InboxStreamEvent>(model::stream_event_example)
        .errors(STREAM_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Post,
            "/api/v1/notifications/read-all",
            "markAllNotificationsRead",
            Access::Authenticated,
            post(api::read_all::<S>),
        )
        .doc(
            "notifications",
            "Mark every unread notification and visible broadcast as read",
        )
        .returns::<ReadAllResult>(200, model::read_all_example),
        Route::new(
            Method::Post,
            "/api/v1/notifications/{id}/read",
            "markNotificationRead",
            Access::Authenticated,
            post(api::mark_read::<S>),
        )
        .doc(
            "notifications",
            "Mark one notification or visible broadcast as read (idempotent: the first read time is kept)",
        )
        .returns::<Notification>(200, model::notification_example)
        .errors(NOT_FOUND),
        Route::new(
            Method::Get,
            "/api/v1/admin/notifications/broadcasts",
            "adminListBroadcasts",
            Access::Perm("notifications.manage"),
            get(admin::list::<S>),
        )
        .doc(
            "admin-notifications",
            "Broadcasts, newest first (filter active); each with its read count",
        )
        .query::<BroadcastListQuery>()
        .returns::<BroadcastPage>(200, model::broadcast_page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Post,
            "/api/v1/admin/notifications/broadcasts",
            "adminCreateBroadcast",
            Access::Perm("notifications.manage"),
            post(admin::create::<S>),
        )
        .doc(
            "admin-notifications",
            "Create a broadcast for all users, customers or resellers (plain text, optional /panel/ link and time window)",
        )
        .body::<CreateBroadcast>()
        .returns::<Broadcast>(201, model::broadcast_example)
        .errors(BROADCAST_CREATE_ERRORS),
        Route::new(
            Method::Patch,
            "/api/v1/admin/notifications/broadcasts/{id}",
            "adminUpdateBroadcast",
            Access::Perm("notifications.manage"),
            patch(admin::update::<S>),
        )
        .doc(
            "admin-notifications",
            "Partial update (audience, title, body, link, active, ends_at); deactivate with active=false (no delete)",
        )
        .body::<UpdateBroadcast>()
        .returns::<Broadcast>(200, model::broadcast_example)
        .errors(BROADCAST_UPDATE_ERRORS),
        Route::new(
            Method::Post,
            "/api/v1/admin/notifications/send",
            "adminSendNotification",
            Access::Perm("notifications.send"),
            post(send::send::<S>),
        )
        .doc(
            "admin-notifications",
            "Send a plain-text in-app notification to up to 500 chosen users (e-mail and SMS are not sent). Each id is checked against the user directory: unknown and erased accounts are skipped and counted in the answer. `Idempotency-Key` is required: a retry returns the first answer and sends nothing again; the same key with another body is 422 `idempotency_mismatch`. The reason is audited (who, how many, why), never shown to users",
        )
        .body::<SendNotification>()
        .returns::<SendResult>(200, model::send_result_example)
        .errors(SEND_ERRORS)
        .idempotent()
        .dangerous(true)
        .no_mcp(),
    ]
}
