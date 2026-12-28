//! Reads Telegram channels with a user account. A bot sees only channels it was added to; an account
//! sees what its owner sees.
//!
//! * [`core`] (always built, pure, builds for wasm32): the trait [`ChannelFeed`], its events and the
//!   [`Position`] that says how far a channel was read.
//! * Feature `client` (default): `Reader`, the connection of one account, and the feed over it.
//! * Feature `testing`: `fake::FakeFeed`, which tells what a test wants.
//!
//! # What is promised
//!
//! * Posts of a channel come in order, and none is left out without a [`FeedEvent::Gap`].
//! * An application that stores the [`Position`] with what it did goes on from there. It may get the last
//!   edits a second time, never too few.
//! * Edits are noticed at once for every post while the feed runs. Those made during a pause are found for
//!   the newest 100 messages of a channel.
//! * Deleted posts are not reported.
//!
//! Nothing in this crate sends, answers or marks as read. Logs carry ids and kinds of errors only,
//! never a text, a phone number or a key.
//!
//! The connection speaks Telegram's own protocol over TCP. It does not go through `kit-egress`, whose
//! relays carry HTTP.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )
)]

pub mod core;
#[cfg(feature = "testing")]
pub mod fake;

#[cfg(feature = "client")]
mod feed;
#[cfg(feature = "client")]
mod reader;
#[cfg(feature = "client")]
mod session;
#[cfg(feature = "client")]
mod wire;

pub use core::{Channel, ChannelFeed, ChannelId, FeedError, FeedEvent, LostReason, Position, Post};

#[cfg(feature = "client")]
pub use {
    feed::{Feed, FeedOptions},
    reader::{PasswordNeeded, Reader, ReaderConfig, ReaderError, SignIn, SignInStep},
    session::SavedSession,
};
