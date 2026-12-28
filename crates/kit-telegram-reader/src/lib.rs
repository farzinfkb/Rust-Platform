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
//! * An application that stores the [`Position`] with what it did goes on from there, and no post is left out.
//!   It may get the last edits a second time.
//! * An edit of any post is told at once when Telegram pushes it. It does so for channels the account has
//!   joined, while there is a connection and the application keeps up. All other edits, also those made
//!   during a pause, are found for the newest 100 messages of a channel and not for older ones.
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
mod connection;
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
