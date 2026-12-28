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
/// Shortest time between two looks at all channels that Telegram asks for.
const LOOK_AT_ALL: Duration = Duration::from_secs(10);
/// Pushes that are taken before a look that is due.
const BURST: u32 = 100;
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
    /// How many missed messages of a channel are fetched after a pause; default 1000, at least 100 and at
    /// most 10,000. Older ones become a [`FeedEvent::Gap`].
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
}

/// Why the history could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceError {
    /// Try again, after this time if one is given.
    Retry(LostReason, Option<Duration>),
    /// The account cannot read this channel.
    Unavailable,
    /// This channel gave an error that others may not give.
    Trouble,
    SignedOut,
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

    /// The last call got no answer in time: connect anew.
    fn reset(&mut self);
}

/// The pages of the history that were read so far.
#[derive(Default)]
struct Pages {
    history: History,
    before: Option<i32>,
    /// Whether there was a pause between them, in which more can have happened.
    interrupted: bool,
}

impl Pages {
    /// Marks a pause. Before the first page there is nothing that it could come between.
    fn interrupt(&mut self) {
        self.interrupted = self.before.is_some();
    }

    /// Adds a page, and says whether another one is needed: until `last`, the last message that was read,
    /// or until there are `most` of them.
    fn add(&mut self, page: Vec<Entry>, last: Option<i32>, most: usize) -> bool {
        let oldest = page.iter().map(|e| e.id).min();
        self.history.entries.extend(page);
        // Without a position there is nothing to go back to.
        let wanted = last.map_or(i32::MAX, |last| last.saturating_add(1));
        self.history.complete = oldest.is_none_or(|oldest| oldest <= wanted);
        // A page that does not go further back would be asked for forever.
        let stuck = oldest >= self.before.or(Some(i32::MAX));
        self.before = oldest;
        !self.history.complete && !stuck && self.history.entries.len() < most
    }
}

struct Watched {
    tracker: Tracker,
    due: Instant,
    /// Its turn when it was last read. Among channels that are due the one that waits longest is next.
    turn: u64,
    pages: Pages,
    /// The newest post that was pushed and not found in the history yet.
    expected: Option<i32>,
    /// Errors of this channel in a row.
    failures: u32,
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
    /// Attempts in a row that did not reach Telegram.
    failures: u32,
    turn: u64,
    /// Pushes since the last look.
    burst: u32,
    /// When all channels are looked at, or were.
    all_at: Option<Instant>,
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
            turn: 0,
            pages: Pages::default(),
            expected: None,
            failures: 0,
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
            catch_up: options.catch_up.clamp(WINDOW, 10_000),
        },
        out,
        failures: 0,
        turn: 0,
        burst: 0,
        all_at: None,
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
        let place = |i: &usize| (self.channels[*i].due, self.channels[*i].turn);
        let next = (0..self.channels.len()).min_by_key(place);
        let due = next.map(|i| self.channels[i].due);
        // Pushes come first, for they do not wait for ever. But not all of them.
        if let Some(i) = next
            && self.burst >= BURST
            && self.channels[i].due <= Instant::now()
        {
            return self.look(i).await;
        }
        let pushed = tokio::select! {
            biased;
            () = self.out.closed() => return Err(Done),
            pushed = self.source.pushed() => pushed,
            () = async {
                match due {
                    Some(due) => sleep_until(due).await,
                    None => std::future::pending().await,
                }
            } => {
                return match next {
                    Some(i) => self.look(i).await,
                    None => Ok(()),
                };
            }
        };
        self.burst = self.burst.saturating_add(1);
        match pushed {
            Pushed::Post(post) => self.pushed(*post).await,
            Pushed::Look(Some(channel)) => {
                // Also for one that could not be read: the account may have joined it.
                if let Some(&i) = self.places.get(&channel)
                    && self.failures == 0
                {
                    self.channels[i].due = Instant::now();
                }
                Ok(())
            }
            Pushed::Look(None) => {
                self.look_at_all();
                Ok(())
            }
        }
    }

    /// Has all channels looked at soon, unless Telegram asked for a pause or cannot be reached.
    fn look_at_all(&mut self) {
        let now = Instant::now();
        if self.failures > 0 || self.all_at.is_some_and(|at| at > now) {
            return;
        }
        let at = self.all_at.map_or(now, |at| now.max(at + LOOK_AT_ALL));
        self.all_at = Some(at);
        for watched in self.channels.iter_mut().filter(|w| !w.unavailable) {
            watched.due = watched.due.min(at);
        }
    }

    async fn pushed(&mut self, post: Post) -> Result<(), Done> {
        let Some(&i) = self.places.get(&post.channel) else {
            return Ok(());
        };
        let watched = &mut self.channels[i];
        let message = post.message_id;
        match watched.tracker.live(post) {
            Live::Tell(event) => self.tell(*event).await,
            Live::Nothing => Ok(()),
            Live::Look => {
                watched.expected = watched.expected.max(Some(message));
                if self.failures == 0 && !watched.unavailable {
                    watched.due = Instant::now();
                }
                Ok(())
            }
        }
    }

    /// Reads a page of the history of a channel, and tells what is new once there are enough of them.
    async fn look(&mut self, i: usize) -> Result<(), Done> {
        self.burst = 0;
        self.turn += 1;
        let watched = &mut self.channels[i];
        watched.turn = self.turn;
        let page = tokio::select! {
            biased;
            () = self.out.closed() => return Err(Done),
            page = timeout(ANSWER, self.source.history(&watched.tracker.channel, watched.pages.before)) => page,
        };
        let page = page.unwrap_or_else(|_| {
            self.source.reset();
            Err(SourceError::Retry(LostReason::Connection, None))
        });
        match page {
            Ok(page) => {
                self.failures = 0;
                self.read(i, page).await
            }
            Err(SourceError::Retry(reason, wait)) => self.lost(reason, wait).await,
            Err(SourceError::Unavailable) => {
                self.failures = 0;
                watched.failures = 0;
                watched.pages = Pages::default();
                watched.due = Instant::now() + UNAVAILABLE;
                self.unavailable(i).await
            }
            Err(SourceError::Trouble) => {
                self.failures = 0;
                watched.due = Instant::now() + pause(watched.failures);
                watched.failures = watched.failures.saturating_add(1);
                watched.pages.interrupt();
                // One such error is nothing special.
                if watched.failures < 2 {
                    return Ok(());
                }
                self.unavailable(i).await
            }
            Err(SourceError::SignedOut) => Err(self.end(FeedError::SignedOut).await),
        }
    }

    async fn read(&mut self, i: usize, page: Vec<Entry>) -> Result<(), Done> {
        let watched = &mut self.channels[i];
        watched.failures = 0;
        watched.unavailable = false;
        let last = watched.tracker.last();
        if watched.pages.add(page, last, self.options.catch_up) {
            watched.due = Instant::now();
            return Ok(());
        }
        let Pages {
            history,
            interrupted,
            ..
        } = std::mem::take(&mut watched.pages);
        let mut events = watched.tracker.look(history);
        let last = watched.tracker.last();
        let lags = watched.expected.take() > last;
        watched.due = Instant::now()
            + match (interrupted, lags) {
                (true, _) => Duration::ZERO,
                (false, true) => LAG,
                (false, false) => self.options.look_every,
            };
        // One at all channels that was asked for just before this one.
        if let Some(at) = self.all_at.filter(|at| *at > Instant::now()) {
            watched.due = watched.due.min(at);
        }
        if !watched.caught_up
            && !interrupted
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

    /// Tells once that a channel cannot be read.
    async fn unavailable(&mut self, i: usize) -> Result<(), Done> {
        let watched = &mut self.channels[i];
        watched.caught_up = false;
        if std::mem::replace(&mut watched.unavailable, true) {
            return Ok(());
        }
        let channel = watched.tracker.channel.id;
        warn!(channel = channel.get(), "a channel cannot be read");
        self.tell(FeedEvent::Unavailable { channel }).await
    }

    /// All channels wait: they share the connection and the limits of the account.
    async fn lost(&mut self, reason: LostReason, wait: Option<Duration>) -> Result<(), Done> {
        let wait = wait.unwrap_or_default().max(pause(self.failures));
        self.failures = self.failures.saturating_add(1);
        debug!(?reason, ?wait, "the channel feed waits");
        let again = Instant::now() + wait;
        for watched in &mut self.channels {
            watched.due = watched.due.max(again);
            watched.caught_up = false;
            watched.pages.interrupt();
        }
        if self.failures > 1 {
            return Ok(());
        }
        warn!(?reason, "the channel feed lost Telegram");
        self.tell(FeedEvent::Lost { reason }).await
    }
}

/// The wait after an error that follows on `failures` others.
fn pause(failures: u32) -> Duration {
    let doubled = RETRY.0 * 2_u32.saturating_pow(failures.min(10));
    doubled.min(RETRY.1)
}

#[cfg(test)]
mod tests;
