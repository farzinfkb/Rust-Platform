//! What a reader of channels gives an application, and how nothing is missed or told twice. No I/O.

mod tracker;
mod types;

pub use types::{
    Channel, ChannelFeed, ChannelId, FeedError, FeedEvent, LostReason, Position, Post,
};

#[cfg(feature = "client")]
pub(crate) use tracker::{Entry, History, Live, Tracker, WINDOW};
