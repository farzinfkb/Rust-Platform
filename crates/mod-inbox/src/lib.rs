//! In-app notifications (the bell). The contract is in `docs/contracts/v0.2.x-media-inbox-notify.md`.
//!
//! * Only `kind` + `params` are stored; title and body are rendered at read time in the request
//!   locale (`Accept-Language`, fa default), so wording fixes and new locales apply to old rows.
//! * The kinds, their texts and the broadcast audiences come from the app's [`InboxCatalog`].
//!   The app plans notifications from its own events and stores them with [`insert_plans`];
//!   `dedupe_key` makes replays harmless.
//! * Every endpoint is scoped to the caller; another user's id answers 404.
//! * `link` is always an app-relative path under the catalog's [`InboxCatalog::LINK_PREFIX`],
//!   checked by one rule ([`valid_link`]) on every write path.
//! * The app registers [`AccountDataService`] with its account deletion; without it a deleted
//!   user's notifications stay and new ones are still stored.

mod account;
mod audit_source;
pub use account::AccountDataService;
pub use audit_source::AuditService;
mod admin;
mod api;
mod catalog;
mod erased;
mod messages;
mod model;
mod plans;
mod send;
mod stream;
#[cfg(test)]
mod toy;

use std::marker::PhantomData;
use std::sync::Arc;

use axum::extract::FromRef;
use kit_api::{Access, ErrorSpec, Method, Route};
use kit_db::{Db, Migration, ModuleMigrations};
use ports::users::UserDirectoryPort;

pub use catalog::{AudienceFilter, InboxCatalog, check_catalog, valid_link};
pub use messages::MESSAGES;
pub use model::{
    Broadcast, BroadcastListQuery, BroadcastPage, CreateBroadcast, InboxStreamEvent,
    InboxStreamEventType, ListQuery, MAX_BODY, MAX_LINK, MAX_RECIPIENTS, MAX_TITLE, Notification,
    NotificationSource, ReadAllResult, SendNotification, SendResult, UnreadCount, UpdateBroadcast,
};
pub use plans::{NewNotification, insert_plans};

/// Forward-only migrations of the `inbox` Postgres schema, for the app to run through `kit_db`.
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
        Migration {
            version: 4,
            name: "audience_free",
            sql: include_str!("../migrations/0004_audience_free.sql"),
        },
        Migration {
            version: 5,
            name: "audit_indexes",
            sql: include_str!("../migrations/0005_audit_indexes.sql"),
        },
        Migration {
            version: 6,
            name: "read_counts",
            sql: include_str!("../migrations/0006_read_counts.sql"),
        },
    ],
};

/// `notifications.manage` writes staff broadcasts; `notifications.send` sends a message to chosen
/// users (seeded into no role); the customer endpoints are the caller's own data.
pub const PERMISSIONS: &[&str] = &["notifications.manage", "notifications.send"];

/// Module state: the database, for the app's catalog `C`.
///
/// # Examples
///
/// ```no_run
/// use std::sync::Arc;
///
/// use kit_db::Db;
/// use mod_inbox::{Inbox, InboxCatalog};
/// use ports::users::UserDirectoryPort;
///
/// /// `C` is the app's catalog; `shutdown` resolves when the process is asked to stop.
/// async fn inbox<C: InboxCatalog>(
///     db: Db,
///     users: Arc<dyn UserDirectoryPort>,
///     shutdown: tokio::sync::oneshot::Receiver<()>,
/// ) -> Inbox<C> {
///     let inbox = Inbox::<C>::new(db, users);
///     // Feeds the live notification stream; once per process.
///     let _listener = inbox
///         .start_listener(async move {
///             let _ = shutdown.await;
///         })
///         .await;
///     inbox
/// }
/// ```
pub struct Inbox<C> {
    db: Db,
    /// Account creation times: a user does not see broadcasts from before they joined.
    users: Arc<dyn UserDirectoryPort>,
    /// Realtime fan-in for `GET /notifications/stream`; shared by every clone.
    hub: Arc<stream::Hub>,
    catalog: PhantomData<fn() -> C>,
}

impl<C> Clone for Inbox<C> {
    fn clone(&self) -> Self {
        Inbox {
            db: self.db.clone(),
            users: Arc::clone(&self.users),
            hub: Arc::clone(&self.hub),
            catalog: PhantomData,
        }
    }
}

impl<C: InboxCatalog> Inbox<C> {
    /// Module state over `db`, with `users` answering who exists and when they joined.
    ///
    /// Streams receive live updates only after [`Inbox::start_listener`].
    pub fn new(db: Db, users: Arc<dyn UserDirectoryPort>) -> Self {
        let connections = db.pool().options().get_max_connections();
        Inbox {
            db,
            users,
            hub: Arc::new(stream::Hub::new(connections)),
            catalog: PhantomData,
        }
    }
}

impl<C> Inbox<C> {
    pub(crate) fn users(&self) -> &dyn UserDirectoryPort {
        &*self.users
    }

    /// The database that holds the `inbox` schema.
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
pub fn routes<S, C: InboxCatalog>() -> Vec<Route<S>>
where
    Inbox<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{get, patch, post};
    vec![
        Route::new(
            Method::Get,
            "/api/v1/notifications",
            "listNotifications",
            Access::Authenticated,
            get(api::list::<S, C>),
        )
        .doc(
            "notifications",
            "The caller's notifications and the staff broadcasts visible to them, newest first (personal titles and bodies in the request locale; broadcasts as written by staff)",
        )
        .query::<ListQuery>()
        .returns::<kit_api::Page<Notification<C::Kind>>>(200, model::page_example::<C>)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Get,
            "/api/v1/notifications/unread-count",
            "unreadNotificationCount",
            Access::Authenticated,
            get(api::unread_count::<S, C>),
        )
        .doc(
            "notifications",
            "Unread count and the newest notification time (read or not), for the bell",
        )
        .describe("Counts the caller's unread personal notifications plus unread broadcasts visible to them. `latest_at` is the newest creation time among them, read or not, so a client can tell when to refetch the list; the notification stream pushes the same pair.")
        .returns::<UnreadCount>(200, model::unread_example),
        Route::new(
            Method::Get,
            "/api/v1/notifications/stream",
            "streamNotifications",
            Access::Authenticated,
            get(stream::stream::<S, C>),
        )
        .doc(
            "notifications",
            "Server-sent events (text/event-stream): `notifications.unread` with {count, latest_at} on connect and whenever the caller's unread count or newest time changes; `: ping` comment every 25 s; `retry: 5000`. No message bodies: refetch the list. At most 5 open streams per user on one server process (429). EventSource reconnects by itself",
        )
        .event_stream::<InboxStreamEvent>(model::stream_event_example)
        .errors(STREAM_ERRORS)
        .no_mcp(),
        Route::new(
            Method::Post,
            "/api/v1/notifications/read-all",
            "markAllNotificationsRead",
            Access::Authenticated,
            post(api::read_all::<S, C>),
        )
        .doc(
            "notifications",
            "Mark every unread notification and visible broadcast as read",
        )
        .describe("Marks the caller's unread personal notifications and every broadcast visible to them as read, answers how many changed, and pushes the new unread count to the caller's open notification streams. Safe to repeat: a second call changes nothing.")
        .returns::<ReadAllResult>(200, model::read_all_example),
        Route::new(
            Method::Post,
            "/api/v1/notifications/{id}/read",
            "markNotificationRead",
            Access::Authenticated,
            post(api::mark_read::<S, C>),
        )
        .doc(
            "notifications",
            "Mark one notification or visible broadcast as read (idempotent: the first read time is kept)",
        )
        .returns::<Notification<C::Kind>>(200, C::notification_example)
        .errors(NOT_FOUND),
        Route::new(
            Method::Get,
            "/api/v1/admin/notifications/broadcasts",
            "adminListBroadcasts",
            Access::Perm("notifications.manage"),
            get(admin::list::<S, C>),
        )
        .doc(
            "admin-notifications",
            "Broadcasts, newest first (filter active); each with its read count",
        )
        .query::<BroadcastListQuery>()
        .returns::<BroadcastPage<C::Audience>>(200, model::broadcast_page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Post,
            "/api/v1/admin/notifications/broadcasts",
            "adminCreateBroadcast",
            Access::Perm("notifications.manage"),
            post(admin::create::<S, C>),
        )
        .doc(
            "admin-notifications",
            "Create a broadcast for one of the audiences the application defines (plain text, optional panel link and time window)",
        )
        .body::<CreateBroadcast<C::Audience>>()
        .returns::<Broadcast<C::Audience>>(201, model::broadcast_example)
        .errors(BROADCAST_CREATE_ERRORS),
        Route::new(
            Method::Patch,
            "/api/v1/admin/notifications/broadcasts/{id}",
            "adminUpdateBroadcast",
            Access::Perm("notifications.manage"),
            patch(admin::update::<S, C>),
        )
        .doc(
            "admin-notifications",
            "Partial update (audience, title, body, link, active, ends_at); deactivate with active=false (no delete)",
        )
        .body::<UpdateBroadcast<C::Audience>>()
        .returns::<Broadcast<C::Audience>>(200, model::broadcast_example)
        .errors(BROADCAST_UPDATE_ERRORS),
        Route::new(
            Method::Post,
            "/api/v1/admin/notifications/send",
            "adminSendNotification",
            Access::Perm("notifications.send"),
            post(send::send::<S, C>),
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
