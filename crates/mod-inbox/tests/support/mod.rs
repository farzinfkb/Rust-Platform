//! The shop's catalog and planners, exactly as the app keeps them (the module's tests run
//! against it). Every file here but this one is the app crate's source as is.

#![allow(
    dead_code,
    unused_imports,
    reason = "shared by several test binaries, not all use everything"
)]

pub(crate) mod events;
pub(crate) mod kind;
pub(crate) mod messages;
pub(crate) mod render;

use axum::extract::FromRef;
use kit_api::Route;

pub(crate) use events::*;
pub(crate) use kind::{Audience, Catalog, NotificationKind, RESELLER_PERMISSION};
pub(crate) use messages::MESSAGES;
pub(crate) use render::{render, toman};

pub(crate) type Inbox = mod_inbox::Inbox<Catalog>;

pub(crate) fn routes<S>() -> Vec<Route<S>>
where
    Inbox: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    mod_inbox::routes::<S, Catalog>()
}
