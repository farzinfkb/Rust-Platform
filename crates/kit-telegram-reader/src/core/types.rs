use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The number of a channel, as Telegram's own API has it: positive, without the `-100` that the Bot
/// API puts in front.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChannelId(i64);

impl ChannelId {
    /// The id `id`. Nothing is checked: an unknown one is reported as
    /// [`FeedEvent::Unavailable`] when it is read.
    pub const fn new(id: i64) -> Self {
        Self(id)
    }

    /// The number.
    pub const fn get(self) -> i64 {
        self.0
    }
}

/// A channel an account can read. An application stores it and hands it back to read the channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Channel {
    /// Which channel.
    pub id: ChannelId,
    /// What Telegram wants beside the id. It works for the account that looked the channel up only.
    pub access_hash: i64,
    /// The public name without `@`; `None` for a private channel.
    pub username: Option<String>,
    /// The title at the time of the lookup.
    pub title: String,
}

impl Channel {
    /// A channel that was stored in parts, without a public name or a title.
    pub fn new(id: ChannelId, access_hash: i64) -> Self {
        Self {
            id,
            access_hash,
            username: None,
            title: String::new(),
        }
    }
}

/// How far a channel was read. Store it with what an event caused, in one transaction, and give it back
/// when reading starts again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Position {
    /// The newest message that was read. Every post up to it was told, or was part of a
    /// [`FeedEvent::Gap`].
    pub message_id: i32,
    /// Edits before this second (Unix time) were told.
    pub edits_until: i64,
}

impl Position {
    /// A position that was stored in parts. With 0 for `edits_until`, all edits of the newest messages
    /// are told.
    pub const fn new(message_id: i32, edits_until: i64) -> Self {
        Self {
            message_id,
            edits_until,
        }
    }
}

/// A post as it is now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Post {
    /// The channel it is in.
    pub channel: ChannelId,
    /// Its number in the channel. A later post has a higher one; numbers can be missing.
    pub message_id: i32,
    /// When it was published.
    pub posted_at: DateTime<Utc>,
    /// When it was last changed, to the second. `None` if it never was.
    pub edited_at: Option<DateTime<Utc>>,
    /// The text, or the caption of a picture or file. Empty when there is neither.
    pub text: String,
    /// Whether there is more than the text: a picture, a file, a poll and so on.
    pub has_media: bool,
    /// The post of the same channel that this one answers.
    pub reply_to: Option<i32>,
}

impl Post {
    /// A post with a text and nothing else, never edited.
    pub fn new(
        channel: ChannelId,
        message_id: i32,
        posted_at: DateTime<Utc>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            channel,
            message_id,
            posted_at,
            edited_at: None,
            text: text.into(),
            has_media: false,
            reply_to: None,
        }
    }
}

/// What happened in a channel, or to the connection.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FeedEvent {
    /// A new post. Posts of a channel come in their order. After a pause it can be old: compare
    /// [`Post::posted_at`] with the clock before acting on it.
    Post {
        /// The post.
        post: Post,
        /// The position once this is handled.
        position: Position,
    },
    /// A post changed. After reading starts again, an edit that was already told can come once more.
    Edited {
        /// The post as it is now.
        post: Post,
        /// The position once this is handled.
        position: Position,
    },
    /// Posts were missed that are too many to fetch: those with numbers greater than `after` and less
    /// than `before`.
    Gap {
        /// The channel.
        channel: ChannelId,
        /// The last message that was read before the gap.
        after: i32,
        /// The first message that follows it.
        before: i32,
        /// The position once this is handled.
        position: Position,
    },
    /// Everything up to now was told: once for each channel after the start, and again after
    /// [`FeedEvent::Lost`] or [`FeedEvent::Unavailable`]. For a channel that is read for the first
    /// time, `position` is where it starts, so store it.
    CaughtUp {
        /// The channel.
        channel: ChannelId,
        /// The current position.
        position: Position,
    },
    /// Telegram cannot be reached, for all channels. The feed goes on trying by itself.
    Lost {
        /// Why.
        reason: LostReason,
    },
    /// The account cannot read this channel: it is not a member, the channel is gone, or Telegram keeps
    /// failing for this one. The feed looks again now and then, and at once when the account joins.
    Unavailable {
        /// The channel.
        channel: ChannelId,
    },
}

impl FeedEvent {
    /// The channel and the position to store once this event is handled. `None` where the position
    /// does not change.
    pub fn position(&self) -> Option<(ChannelId, Position)> {
        match self {
            Self::Post { post, position } | Self::Edited { post, position } => {
                Some((post.channel, *position))
            }
            Self::Gap {
                channel, position, ..
            }
            | Self::CaughtUp { channel, position } => Some((*channel, *position)),
            Self::Lost { .. } | Self::Unavailable { .. } => None,
        }
    }
}

/// Why nothing is being read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LostReason {
    /// No connection, or no answer in time.
    Connection,
    /// The account asked too often, and Telegram named a time to wait.
    RateLimited,
    /// Telegram answered with an error of its own.
    Refused,
}

/// Why a feed ended. No event follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum FeedError {
    /// The account was signed out, for example from its list of devices. Somebody has to sign in again.
    #[error("the account is signed out")]
    SignedOut,
    /// The feed was replaced by another one of the same reader, or it failed. Unless it was replaced, start again
    /// from the stored positions.
    #[error("the feed has stopped")]
    Stopped,
}

/// Posts of channels, as they come. The application works on this trait, so its tests can do without
/// Telegram.
#[async_trait]
pub trait ChannelFeed: Send {
    /// Waits for the next event. It can be dropped while it waits, as in `tokio::select!`, and nothing
    /// is lost.
    ///
    /// # Errors
    ///
    /// [`FeedError`] when the feed has ended. Later calls give an error too.
    async fn next(&mut self) -> Result<FeedEvent, FeedError>;
}
