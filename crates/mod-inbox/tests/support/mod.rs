//! The shop's catalog and planners, exactly as the app keeps them (the module's tests run
//! against it). Every file here but this one is the app crate's source as is.

#![allow(
    dead_code,
    unused_imports,
    reason = "shared by several test binaries, not all use everything"
)]

pub mod events;
pub mod kind;
pub mod messages;
pub mod render;

use axum::extract::FromRef;
use kit_api::Route;

pub use events::*;
pub use kind::{Audience, Catalog, NotificationKind, RESELLER_PERMISSION};
pub use messages::MESSAGES;
pub use render::{render, toman};

pub type Inbox = mod_inbox::Inbox<Catalog>;

pub fn routes<S>() -> Vec<Route<S>>
where
    Inbox: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    mod_inbox::routes::<S, Catalog>()
}
