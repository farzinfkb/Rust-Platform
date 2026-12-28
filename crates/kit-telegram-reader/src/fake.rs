//! A feed for tests: it tells what the test wants, with the positions a real one would give.

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::mpsc;

use crate::core::{ChannelFeed, ChannelId, FeedError, FeedEvent, Position, Post};

/// The feed that the code under test gets. It waits when nothing is left to tell.
///
/// ```
/// use kit_telegram_reader::{ChannelFeed, ChannelId, FeedEvent, fake::FakeFeed};
///
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
/// let (mut feed, mut script) = FakeFeed::new();
/// let channel = ChannelId::new(7);
/// script.post(channel, 1, "hello", chrono::DateTime::UNIX_EPOCH);
/// let FeedEvent::Post { post, position } = feed.next().await.unwrap() else { panic!() };
/// assert_eq!((post.text.as_str(), position.message_id), ("hello", 1));
/// # });
/// ```
#[derive(Debug)]
pub struct FakeFeed {
    events: mpsc::UnboundedReceiver<Result<FeedEvent, FeedError>>,
    ended: Option<FeedError>,
}

/// Tells the [`FakeFeed`] what happens. Dropping it stops the feed.
#[derive(Debug)]
pub struct FakeScript {
    events: mpsc::UnboundedSender<Result<FeedEvent, FeedError>>,
    positions: HashMap<ChannelId, Position>,
}

impl FakeFeed {
    /// A feed and the script that drives it.
    #[allow(
        clippy::new_ret_no_self,
        reason = "the two halves are of no use without each other"
    )]
    pub fn new() -> (Self, FakeScript) {
        let (sender, events) = mpsc::unbounded_channel();
        let feed = Self {
            events,
            ended: None,
        };
        let script = FakeScript {
            events: sender,
            positions: HashMap::new(),
        };
        (feed, script)
    }
}

#[async_trait]
impl ChannelFeed for FakeFeed {
    async fn next(&mut self) -> Result<FeedEvent, FeedError> {
        if let Some(error) = self.ended {
            return Err(error);
        }
        let event = self.events.recv().await.unwrap_or(Err(FeedError::Stopped));
        self.ended = event.as_ref().err().copied();
        event
    }
}

impl FakeScript {
    fn position(&mut self, channel: ChannelId) -> &mut Position {
        self.positions.entry(channel).or_insert(Position {
            message_id: 0,
            edits_until: 0,
        })
    }

    fn tell(&self, event: Result<FeedEvent, FeedError>) {
        // The code under test may have dropped its feed, which is its right.
        let _ = self.events.send(event);
    }

    /// A new post with a text.
    pub fn post(
        &mut self,
        channel: ChannelId,
        message_id: i32,
        text: &str,
        posted_at: DateTime<Utc>,
    ) {
        self.new_post(Post::new(channel, message_id, posted_at, text));
    }

    /// A new post with whatever the test set.
    pub fn new_post(&mut self, post: Post) {
        let position = self.position(post.channel);
        position.message_id = position.message_id.max(post.message_id);
        let position = *position;
        self.tell(Ok(FeedEvent::Post { post, position }));
    }

    /// `post` as it is after a change. Set [`Post::edited_at`].
    pub fn edited(&mut self, post: Post) {
        let position = self.position(post.channel);
        let at = post.edited_at.map_or(0, |at| at.timestamp());
        position.edits_until = position.edits_until.max(at);
        let position = *position;
        self.tell(Ok(FeedEvent::Edited { post, position }));
    }

    /// The posts from the last one up to `before` are missing.
    pub fn gap(&mut self, channel: ChannelId, before: i32) {
        let position = self.position(channel);
        let after = position.message_id;
        position.message_id = after.max(before.saturating_sub(1));
        let position = *position;
        self.tell(Ok(FeedEvent::Gap {
            channel,
            after,
            before,
            position,
        }));
    }

    /// Everything of `channel` was told.
    pub fn caught_up(&mut self, channel: ChannelId) {
        let position = *self.position(channel);
        self.tell(Ok(FeedEvent::CaughtUp { channel, position }));
    }

    /// Any event, such as [`FeedEvent::Lost`], as it is.
    pub fn event(&mut self, event: FeedEvent) {
        if let Some((channel, position)) = event.position() {
            self.positions.insert(channel, position);
        }
        self.tell(Ok(event));
    }

    /// Ends the feed.
    pub fn end(self, error: FeedError) {
        self.tell(Err(error));
    }
}
