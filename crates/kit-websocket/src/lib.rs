//! A WebSocket client for a stream that should never end: it connects again by itself, and it says when
//! messages may be missing.
//!
//! * [`core`] (always built, pure, builds for wasm32): the trait [`Socket`] and its events.
//! * Feature `client` (default): `connect`, the real connection, along the routes of `kit-egress`.
//! * Feature `testing`: `fake::FakeSocket`, which tells what a test wants.
//!
//! # What is promised
//!
//! * Messages of one connection come complete and in order.
//! * Nothing is lost without a word: after each [`SocketEvent::Lost`], also one of the first attempt, and
//!   before the first message of the next connection comes [`SocketEvent::Resync`]. What the application built from messages is then out of
//!   date, and it reads the present state from elsewhere.
//! * A connection that says nothing for a while counts as lost, also when TCP noticed nothing.
//! * An application that reads too slowly loses the connection. What waits for it is bounded in number and in
//!   bytes.
//!
//! A `ws://` address does not work through every HTTP relay, for some drop the header that asks for the
//! upgrade. `wss://` goes through each of them in a tunnel.
//!
//! Logs of this crate carry the host and kinds of errors, and the text of an `EndpointError`; never a path, a
//! header or a message. The library below writes whole messages at the level `trace`: keep `tungstenite` and
//! `tokio_tungstenite` above it.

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
mod client;
#[cfg(feature = "client")]
mod handshake;

pub use core::{Frame, LostReason, SendError, Socket, SocketEvent, SocketStopped};

#[cfg(feature = "client")]
pub use client::{Client, Endpoint, EndpointError, Opening, SocketOptions, connect};
