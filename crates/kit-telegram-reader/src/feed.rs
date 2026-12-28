//! Reads the watched channels and tells the application what is new.

use std::{collections::HashMap, time::Duration};

use async_trait::async_trait;
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until, timeout},
};
use tracing::{debug, info, warn};

use crate::core::{
    Channel, ChannelFeed, ChannelId, Entry, FeedError, FeedEvent, History, Live, LostReason,
    Position, Post, Tracker, WINDOW,
};

/// Events that wait for the application before reading pauses.
const QUEUE: usize = 256;
/// Longest wait for one answer of Telegram.
const ANSWER: Duration = Duration::from_secs(30);
/// First and longest wait before Telegram is tried again.
const RETRY: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(120));
/// When a channel the account cannot read is tried again.
const UNAVAILABLE: Duration = Duration::from_secs(600);
/// When the history is read again because it did not have a post yet that was pushed.
const LAG: Duration = Duration::from_secs(2);

/// How a feed works. The defaults suit up to about 50 channels.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FeedOptions {
    /// How often the history of each channel is compared with what was told; default 60 seconds, at least
    /// 5. This is how long a post can take that Telegram did not push, and how posts arrive of a channel
    /// the account did not join.
    pub look_every: Duration,
    /// How many missed messages of a channel are fetched after a pause; default 1000, at least 100.
    /// Older ones become a [`FeedEvent::Gap`].
    pub catch_up: usize,
}

impl Default for FeedOptions {
    fn default() -> Self {
        Self {
            look_every: Duration::from_secs(60),
            catch_up: 1_000,
        }
    }
}

/// The posts of the watched channels, from `Reader::watch`. Dropping it ends the reading.
#[derive(Debug)]
pub struct Feed {
    events: mpsc::Receiver<Result<FeedEvent, FeedError>>,
    ended: Option<FeedError>,
}

#[async_trait]
impl ChannelFeed for Feed {
    async fn next(&mut self) -> Result<FeedEvent, FeedError> {
        if let Some(error) = self.ended {
            return Err(error);
        }
        let event = self.events.recv().await.unwrap_or(Err(FeedError::Stopped));
        self.ended = event.as_ref().err().copied();
        event
    }
}

/// Something Telegram pushed.
#[derive(Debug)]
pub(crate) enum Pushed {
    /// A new post or an edited one.
    Post(Box<Post>),
    /// Something may have been missed: in one channel, or in all.
    Look(Option<ChannelId>),
    /// Nothing will be pushed any more.
    Ended,
}

/// Why the history could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceError {
    /// Try again, after this time if one is given.
    Retry(LostReason, Option<Duration>),
    /// Only this channel cannot be read.
    Unavailable,
    SignedOut,
    /// The connection cannot be used any more.
    Broken,
}

/// Where posts come from: Telegram, or a script in the tests.
#[async_trait]
pub(crate) trait Source: Send + 'static {
    /// At most [`WINDOW`] messages with numbers less than `before`, the newest first. None mean that
    /// there are no more; a short answer does not.
    async fn history(
        &mut self,
        channel: &Channel,
        before: Option<i32>,
    ) -> Result<Vec<Entry>, SourceError>;

    /// The next push. Dropping it while it waits loses nothing.
    async fn pushed(&mut self) -> Pushed;
}

struct Watched {
    tracker: Tracker,
    due: Instant,
    /// Whether [`FeedEvent::CaughtUp`] was told since the start or the last loss.
    caught_up: bool,
    unavailable: bool,
}

struct Driver<S> {
    source: S,
    channels: Vec<Watched>,
    /// The place of each channel in `channels`.
    places: HashMap<ChannelId, usize>,
    options: FeedOptions,
    out: mpsc::Sender<Result<FeedEvent, FeedError>>,
    /// Failed attempts in a row.
    failures: u32,
}

/// The application dropped the feed, or it ended with an error that was told.
struct Done;

/// The feed and the work that fills it, which the caller spawns.
pub(crate) fn feed<S: Source>(
    source: S,
    channels: Vec<(Channel, Option<Position>)>,
    options: FeedOptions,
) -> (Feed, impl Future<Output = ()> + Send) {
    let (out, events) = mpsc::channel(QUEUE);
    let now = Instant::now();
    let mut places = HashMap::new();
    let mut watched = Vec::new();
    for (channel, position) in channels {
        if places.contains_key(&channel.id) {
            continue;
        }
        places.insert(channel.id, watched.len());
        watched.push(Watched {
            tracker: Tracker::new(channel, position),
            due: now,
            caught_up: false,
            unavailable: false,
        });
    }
    let driver = Driver {
        source,
        channels: watched,
        places,
        options: FeedOptions {
            look_every: options.look_every.max(Duration::from_secs(5)),
            catch_up: options.catch_up.max(WINDOW),
        },
        out,
        failures: 0,
    };
    let feed = Feed {
        events,
        ended: None,
    };
    (feed, driver.run())
}

impl<S: Source> Driver<S> {
    async fn run(mut self) {
        while self.step().await.is_ok() {}
    }

    async fn tell(&mut self, event: FeedEvent) -> Result<(), Done> {
        self.out.send(Ok(event)).await.map_err(|_| Done)
    }

    async fn end(&mut self, error: FeedError) -> Done {
        info!(%error, "the channel feed has ended");
        let _ = self.out.send(Err(error)).await;
        Done
    }

    async fn step(&mut self) -> Result<(), Done> {
        let next = (0..self.channels.len()).min_by_key(|&i| self.channels[i].due);
        let due = next.map(|i| self.channels[i].due);
        if let Some(i) = next
            && self.channels[i].due <= Instant::now()
        {
            return self.look(i).await;
        }
        let pushed = tokio::select! {
            biased;
            () = self.out.closed() => return Err(Done),
            () = async {
                match due {
                    Some(due) => sleep_until(due).await,
                    None => std::future::pending().await,
                }
            } => return Ok(()),
            pushed = self.source.pushed() => pushed,
        };
        match pushed {
            Pushed::Post(post) => self.pushed(*post).await,
            Pushed::Look(Some(channel)) => {
                if let Some(&i) = self.places.get(&channel) {
                    self.look_now(i);
                }
                Ok(())
            }
            Pushed::Look(None) => {
                for i in 0..self.channels.len() {
                    self.look_now(i);
                }
                Ok(())
            }
            Pushed::Ended => Err(self.end(FeedError::Stopped).await),
        }
    }

    /// Looks at a channel next, unless Telegram asked for a pause or cannot be reached.
    fn look_now(&mut self, i: usize) {
        if self.failures == 0 && !self.channels[i].unavailable {
            self.channels[i].due = Instant::now();
        }
    }

    async fn pushed(&mut self, post: Post) -> Result<(), Done> {
        let Some(&i) = self.places.get(&post.channel) else {
            return Ok(());
        };
        let message = post.message_id;
        match self.channels[i].tracker.live(post) {
            Live::Tell(event) => self.tell(*event).await,
            Live::Nothing => Ok(()),
            Live::Look if self.failures > 0 || self.channels[i].unavailable => Ok(()),
            Live::Look => {
                self.look(i).await?;
                let watched = &mut self.channels[i];
                if self.failures == 0
                    && !watched.unavailable
                    && watched.tracker.last().is_some_and(|last| last < message)
                {
                    watched.due = Instant::now() + LAG;
                }
                Ok(())
            }
        }
    }

    /// Reads the history of a channel and tells what is new.
    async fn look(&mut self, i: usize) -> Result<(), Done> {
        let history = tokio::select! {
            biased;
            () = self.out.closed() => return Err(Done),
            history = read(&mut self.source, &self.channels[i].tracker, self.options.catch_up) => history,
        };
        match history {
            Ok(history) => {
                self.failures = 0;
                let watched = &mut self.channels[i];
                watched.due = Instant::now() + self.options.look_every;
                watched.unavailable = false;
                let mut events = watched.tracker.look(history);
                if !watched.caught_up
                    && let Some(position) = watched.tracker.position()
                {
                    watched.caught_up = true;
                    let channel = watched.tracker.channel.id;
                    events.push(FeedEvent::CaughtUp { channel, position });
                }
                for event in events {
                    self.tell(event).await?;
                }
                Ok(())
            }
            Err(SourceError::Retry(reason, wait)) => self.lost(reason, wait).await,
            Err(SourceError::Unavailable) => {
                let watched = &mut self.channels[i];
                watched.due = Instant::now() + UNAVAILABLE;
                watched.caught_up = false;
                if std::mem::replace(&mut watched.unavailable, true) {
                    return Ok(());
                }
                let channel = watched.tracker.channel.id;
                warn!(channel = channel.get(), "the account cannot read a channel");
                self.tell(FeedEvent::Unavailable { channel }).await
            }
            Err(SourceError::SignedOut) => Err(self.end(FeedError::SignedOut).await),
            Err(SourceError::Broken) => Err(self.end(FeedError::Stopped).await),
        }
    }

    /// All channels wait: they share the connection and the limits of the account.
    async fn lost(&mut self, reason: LostReason, wait: Option<Duration>) -> Result<(), Done> {
        let doubled = RETRY.0 * 2_u32.saturating_pow(self.failures.min(10));
        let wait = wait.unwrap_or_default().max(doubled.min(RETRY.1));
        self.failures = self.failures.saturating_add(1);
        debug!(?reason, ?wait, "the channel feed waits");
        let again = Instant::now() + wait;
        for watched in &mut self.channels {
            watched.due = watched.due.max(again);
            watched.caught_up = false;
        }
        if self.failures > 1 {
            return Ok(());
        }
        warn!(?reason, "the channel feed lost Telegram");
        self.tell(FeedEvent::Lost { reason }).await
    }
}

/// The newest messages, and further back until the last one that was read or `most` of them.
async fn read<S: Source>(
    source: &mut S,
    tracker: &Tracker,
    most: usize,
) -> Result<History, SourceError> {
    let mut history = History::default();
    let mut before = None;
    loop {
        let page = timeout(ANSWER, source.history(&tracker.channel, before))
            .await
            .unwrap_or(Err(SourceError::Retry(LostReason::Connection, None)))?;
        let oldest = page.iter().map(|e| e.id).min();
        history.entries.extend(page);
        // Without a position there is nothing to go back to.
        let wanted = tracker
            .last()
            .map_or(i32::MAX, |last| last.saturating_add(1));
        history.complete = oldest.is_none_or(|oldest| oldest <= wanted);
        // A page that does not go further back would be asked for forever.
        if history.complete || oldest >= before.or(Some(i32::MAX)) || history.entries.len() >= most
        {
            return Ok(history);
        }
        before = oldest;
    }
}

#[cfg(test)]
mod tests;
