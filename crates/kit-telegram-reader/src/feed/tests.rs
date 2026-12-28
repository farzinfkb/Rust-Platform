use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};

use chrono::DateTime;

use super::*;

const A: ChannelId = ChannelId::new(1);
const B: ChannelId = ChannelId::new(2);

/// What the scripted Telegram knows and answers.
#[derive(Default)]
struct World {
    messages: BTreeMap<(i64, i32), Post>,
    /// Errors that the next reads get, before any answer.
    errors: VecDeque<SourceError>,
    /// The error that comes after this many reads.
    fail_after: Option<(usize, SourceError)>,
    /// Pages are not longer than this.
    page: Option<usize>,
    reads: usize,
    resets: usize,
    hang: bool,
    /// The channel whose history always gives an error.
    broken: Option<ChannelId>,
}

struct Script {
    world: Arc<Mutex<World>>,
    pushes: mpsc::UnboundedReceiver<Pushed>,
}

#[async_trait]
impl Source for Script {
    async fn history(
        &mut self,
        channel: &Channel,
        before: Option<i32>,
    ) -> Result<Vec<Entry>, SourceError> {
        if self.world.lock().unwrap().hang {
            std::future::pending::<()>().await;
        }
        let mut world = self.world.lock().unwrap();
        world.reads += 1;
        let reads = world.reads;
        if let Some((_, error)) = world.fail_after.take_if(|(after, _)| *after < reads) {
            return Err(error);
        }
        if world.broken == Some(channel.id) {
            return Err(SourceError::Trouble);
        }
        if let Some(error) = world.errors.pop_front() {
            return Err(error);
        }
        let range = (channel.id.get(), 0)..(channel.id.get(), before.unwrap_or(i32::MAX));
        Ok(world
            .messages
            .range(range)
            .rev()
            .take(world.page.unwrap_or(WINDOW))
            .map(|(&(_, id), post)| Entry {
                id,
                post: Some(post.clone()),
            })
            .collect())
    }

    async fn pushed(&mut self) -> Pushed {
        match self.pushes.recv().await {
            Some(pushed) => pushed,
            None => std::future::pending().await,
        }
    }

    fn reset(&mut self) {
        self.world.lock().unwrap().resets += 1;
    }
}

struct Test {
    world: Arc<Mutex<World>>,
    pushes: mpsc::UnboundedSender<Pushed>,
    feed: Feed,
}

fn post(channel: ChannelId, id: i32) -> Post {
    Post::new(channel, id, DateTime::UNIX_EPOCH, format!("post {id}"))
}

fn at(message_id: i32) -> Option<Position> {
    Some(Position::new(message_id, 0))
}

fn start(channels: &[(ChannelId, Option<Position>)], ids: impl IntoIterator<Item = i32>) -> Test {
    let world = Arc::new(Mutex::new(World::default()));
    for id in ids {
        world.lock().unwrap().messages.insert((1, id), post(A, id));
    }
    let (pushes, receiver) = mpsc::unbounded_channel();
    let script = Script {
        world: Arc::clone(&world),
        pushes: receiver,
    };
    let channels = channels
        .iter()
        .map(|&(id, position)| (Channel::new(id, 0), position))
        .collect();
    let (feed, work) = feed(script, channels, FeedOptions::default());
    tokio::spawn(work);
    Test {
        world,
        pushes,
        feed,
    }
}

impl Test {
    fn publish(&self, id: i32) {
        let mut world = self.world.lock().unwrap();
        world.messages.insert((1, id), post(A, id));
    }

    fn push(&self, pushed: Pushed) {
        self.pushes.send(pushed).unwrap();
    }

    fn fail(&self, error: SourceError) {
        self.world.lock().unwrap().errors.push_back(error);
    }

    fn reads(&self) -> usize {
        self.world.lock().unwrap().reads
    }

    /// The next event in short, or the error.
    async fn next(&mut self) -> String {
        match self.feed.next().await {
            Ok(FeedEvent::Post { post, .. }) => format!("post {}", post.message_id),
            Ok(FeedEvent::Edited { post, .. }) => format!("edit {}", post.message_id),
            Ok(FeedEvent::Gap { after, before, .. }) => format!("gap {after} {before}"),
            Ok(FeedEvent::CaughtUp { channel, position }) => {
                format!("caught up {} {}", channel.get(), position.message_id)
            }
            Ok(FeedEvent::Lost { reason }) => format!("lost {reason:?}"),
            Ok(FeedEvent::Unavailable { channel }) => format!("unavailable {}", channel.get()),
            Err(error) => format!("{error:?}"),
        }
    }

    async fn expect(&mut self, events: &[&str]) {
        for event in events {
            assert_eq!(self.next().await, *event);
        }
    }

    async fn silent_for(&mut self, seconds: u64) {
        let event = timeout(Duration::from_secs(seconds), self.feed.next()).await;
        assert!(event.is_err(), "{event:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_channel_starts_with_what_comes_next() {
    let mut t = start(&[(A, None)], 1..=5);
    t.expect(&["caught up 1 5"]).await;
    t.push(Pushed::Post(Box::new(post(A, 6))));
    t.push(Pushed::Post(Box::new(post(B, 7))));
    t.expect(&["post 6"]).await;
    t.silent_for(30).await;
}

#[tokio::test(start_paused = true)]
async fn a_pause_is_made_up_for_over_several_pages() {
    let mut t = start(&[(A, at(2))], 1..=250);
    for id in 3..=250 {
        assert_eq!(t.next().await, format!("post {id}"));
    }
    t.expect(&["caught up 1 250"]).await;
    assert_eq!(t.reads(), 3);
}

#[tokio::test(start_paused = true)]
async fn short_pages_do_not_hide_older_posts() {
    let mut t = start(&[(A, at(2))], 1..=9);
    t.world.lock().unwrap().page = Some(2);
    t.expect(&["post 3", "post 4", "post 5", "post 6", "post 7", "post 8"])
        .await;
    t.expect(&["post 9", "caught up 1 9"]).await;
}

#[tokio::test(start_paused = true)]
async fn too_long_a_pause_is_a_gap() {
    let mut t = start(&[(A, at(2))], 1..=1_500);
    t.expect(&["gap 2 501", "post 501", "post 502"]).await;
}

#[tokio::test(start_paused = true)]
async fn a_hole_before_a_pushed_post_is_filled_first() {
    let mut t = start(&[(A, at(1))], 1..=1);
    t.expect(&["caught up 1 1"]).await;
    for id in 2..=4 {
        t.publish(id);
    }
    t.push(Pushed::Post(Box::new(post(A, 4))));
    t.expect(&["post 2", "post 3", "post 4"]).await;
}

#[tokio::test(start_paused = true)]
async fn a_post_the_history_does_not_have_yet_comes_soon_after() {
    let mut t = start(&[(A, at(1))], 1..=1);
    t.expect(&["caught up 1 1"]).await;
    t.push(Pushed::Post(Box::new(post(A, 3))));
    t.silent_for(1).await;
    t.publish(2);
    t.publish(3);
    let before = Instant::now();
    t.expect(&["post 2", "post 3"]).await;
    assert!(before.elapsed() <= LAG);
}

#[tokio::test(start_paused = true)]
async fn what_was_not_pushed_is_found_by_the_next_look() {
    let mut t = start(&[(A, at(1))], 1..=1);
    t.expect(&["caught up 1 1"]).await;
    t.publish(2);
    t.silent_for(55).await;
    t.expect(&["post 2"]).await;
    t.publish(3);
    t.push(Pushed::Look(Some(A)));
    let before = Instant::now();
    t.expect(&["post 3"]).await;
    t.publish(4);
    t.push(Pushed::Look(None));
    t.expect(&["post 4"]).await;
    assert_eq!(before.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_loss_is_told_once_and_ends_with_caught_up() {
    let mut t = start(&[(A, at(1)), (B, at(0))], 1..=2);
    let gone = SourceError::Retry(LostReason::Connection, None);
    for _ in 0..3 {
        t.fail(gone);
    }
    let before = Instant::now();
    t.expect(&["lost Connection"]).await;
    // A push does not cut the wait short.
    t.push(Pushed::Look(None));
    // The channel that waits longest is next.
    t.expect(&["caught up 2 0", "post 2", "caught up 1 2"])
        .await;
    assert_eq!(before.elapsed(), Duration::from_secs(2 + 4 + 8));
    t.fail(gone);
    t.expect(&["lost Connection", "caught up 1 2", "caught up 2 0"])
        .await;
}

#[tokio::test(start_paused = true)]
async fn the_wait_that_telegram_names_is_kept() {
    let mut t = start(&[(A, at(2))], 1..=2);
    let wait = Duration::from_secs(300);
    t.fail(SourceError::Retry(LostReason::RateLimited, Some(wait)));
    let before = Instant::now();
    t.expect(&["lost RateLimited", "caught up 1 2"]).await;
    assert_eq!(before.elapsed(), wait);
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_never_comes_is_a_loss() {
    let mut t = start(&[(A, at(2))], 1..=2);
    t.world.lock().unwrap().hang = true;
    t.expect(&["lost Connection"]).await;
    assert_eq!(t.world.lock().unwrap().resets, 1);
    t.world.lock().unwrap().hang = false;
    t.expect(&["caught up 1 2"]).await;
}

#[tokio::test(start_paused = true)]
async fn one_channel_that_cannot_be_read_does_not_stop_the_others() {
    let mut t = start(&[(B, at(0)), (A, at(1))], 1..=2);
    t.fail(SourceError::Unavailable);
    t.fail(SourceError::Unavailable);
    // Both are refused at first; the first try of each is told, later ones are not.
    t.expect(&["unavailable 2", "unavailable 1"]).await;
    t.fail(SourceError::Unavailable);
    t.expect(&["post 2", "caught up 1 2"]).await;
    let before = Instant::now();
    t.expect(&["caught up 2 0"]).await;
    assert_eq!(before.elapsed(), UNAVAILABLE);
}

#[tokio::test(start_paused = true)]
async fn a_channel_that_always_fails_does_not_stop_the_others() {
    let mut t = start(&[(B, at(0)), (A, at(1))], 1..=1);
    t.world.lock().unwrap().broken = Some(B);
    t.expect(&["caught up 1 1", "unavailable 2"]).await;
    for id in 2..=20 {
        t.publish(id);
        let before = Instant::now();
        assert_eq!(t.next().await, format!("post {id}"));
        assert!(before.elapsed() <= Duration::from_secs(60));
    }
    t.world.lock().unwrap().broken = None;
    t.expect(&["caught up 2 0"]).await;
}

#[tokio::test(start_paused = true)]
async fn joining_a_channel_ends_the_wait_for_it() {
    let mut t = start(&[(A, at(1))], 1..=1);
    t.fail(SourceError::Unavailable);
    t.expect(&["unavailable 1"]).await;
    let before = Instant::now();
    t.push(Pushed::Look(Some(A)));
    t.expect(&["caught up 1 1"]).await;
    assert_eq!(before.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn pages_are_kept_over_a_pause() {
    let mut t = start(&[(A, at(2))], 1..=250);
    let wait = Some(Duration::from_secs(30));
    {
        let mut world = t.world.lock().unwrap();
        world.fail_after = Some((2, SourceError::Retry(LostReason::RateLimited, wait)));
    }
    t.expect(&["lost RateLimited"]).await;
    // Published while nobody could read.
    t.publish(251);
    for id in 3..=251 {
        assert_eq!(t.next().await, format!("post {id}"));
    }
    t.expect(&["caught up 1 251"]).await;
    // Two pages, the error, the third page, and a look at what came in between.
    assert_eq!(t.reads(), 5);
}

#[tokio::test(start_paused = true)]
async fn many_looks_at_all_channels_are_one() {
    let mut t = start(&[(A, at(1)), (B, at(0))], 1..=1);
    t.expect(&["caught up 1 1", "caught up 2 0"]).await;
    let reads = t.reads();
    for _ in 0..50 {
        t.push(Pushed::Look(None));
        t.silent_for(1).await;
    }
    let reads = t.reads() - reads;
    assert!((8..=12).contains(&reads), "{reads}");
}

#[tokio::test(start_paused = true)]
async fn pushes_and_looks_take_turns() {
    let mut t = start(&[(A, at(0)), (B, at(0))], []);
    t.expect(&["caught up 1 0", "caught up 2 0"]).await;
    tokio::time::sleep(Duration::from_secs(59)).await;
    let reads = t.reads();
    for id in 1..=1_000 {
        t.push(Pushed::Post(Box::new(post(A, id))));
        t.publish(id);
    }
    tokio::time::advance(Duration::from_secs(2)).await;
    for id in 1..=150 {
        assert_eq!(t.next().await, format!("post {id}"));
    }
    assert!(t.reads() > reads);
}

#[tokio::test(start_paused = true)]
async fn the_end_is_told_and_stays() {
    let mut t = start(&[(A, at(2))], 1..=2);
    t.fail(SourceError::SignedOut);
    t.expect(&["SignedOut", "SignedOut"]).await;
}

#[tokio::test(start_paused = true)]
async fn dropping_the_feed_ends_the_work() {
    let t = start(&[(A, at(2))], 1..=2);
    let (pushes, feed) = (t.pushes, t.feed);
    drop(feed);
    timeout(Duration::from_secs(1), pushes.closed())
        .await
        .expect("the source was dropped");
}

#[tokio::test(start_paused = true)]
async fn an_application_can_read_later() {
    let mut t = start(&[(A, at(0))], []);
    t.expect(&["caught up 1 0"]).await;
    for id in 1..=1_000 {
        t.push(Pushed::Post(Box::new(post(A, id))));
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    for id in 1..=1_000 {
        assert_eq!(t.next().await, format!("post {id}"));
    }
}
