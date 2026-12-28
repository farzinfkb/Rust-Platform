#![cfg_attr(
    not(feature = "client"),
    allow(dead_code, reason = "used by the client only, and tested without it")
)]
//! Decides what is told about one channel.
//!
//! The history of the channel is what counts. What Telegram pushes only makes it faster: a post that
//! follows the last one is told at once, and anything else is a reason to look at the history.

use std::{
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
};

use super::types::{Channel, FeedEvent, Position, Post};

/// How many of the newest messages are looked at for edits.
pub(crate) const WINDOW: usize = 100;
/// Posts whose content is remembered, so that a change is told once.
const REMEMBERED: usize = 2 * WINDOW;

/// One message of the history.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub(crate) id: i32,
    /// `None` for what is not a post, such as a new title of the channel.
    pub(crate) post: Option<Post>,
}

/// The newest part of the history of a channel, in any order.
#[derive(Debug, Default)]
pub(crate) struct History {
    pub(crate) entries: Vec<Entry>,
    /// Whether it goes back to the last message that was read, or to the start of the channel.
    pub(crate) complete: bool,
}

/// What to do about something Telegram pushed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Live {
    Tell(Box<FeedEvent>),
    Nothing,
    /// Something may be missing before it: look at the history.
    Look,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    edited: i64,
    content: u64,
}

impl Seen {
    fn of(post: &Post) -> Self {
        let mut hasher = DefaultHasher::new();
        (&post.text, post.has_media).hash(&mut hasher);
        Self {
            edited: edited(post),
            content: hasher.finish(),
        }
    }
}

fn edited(post: &Post) -> i64 {
    post.edited_at.map_or(0, |at| at.timestamp())
}

#[derive(Debug)]
pub(crate) struct Tracker {
    pub(crate) channel: Channel,
    position: Option<Position>,
    recent: BTreeMap<i32, Seen>,
}

impl Tracker {
    /// Without a position, reading starts with what comes after the first look at the history.
    pub(crate) fn new(channel: Channel, position: Option<Position>) -> Self {
        Self {
            channel,
            position,
            recent: BTreeMap::new(),
        }
    }

    /// The last message that was read; `None` before the first look.
    pub(crate) fn last(&self) -> Option<i32> {
        self.position.map(|p| p.message_id)
    }

    /// The position, once the history was looked at.
    pub(crate) fn position(&self) -> Option<Position> {
        self.position
    }

    fn remember(&mut self, post: &Post) {
        self.recent.insert(post.message_id, Seen::of(post));
        while self.recent.len() > REMEMBERED {
            self.recent.pop_first();
        }
    }

    /// Whether `post`, which was told before, has changed since. One that is not remembered has if it was
    /// edited at `since` or later.
    fn changed(&self, post: &Post, since: i64) -> bool {
        let now = Seen::of(post);
        match self.recent.get(&post.message_id) {
            Some(seen) => now.edited >= seen.edited && now != *seen,
            None => post.edited_at.is_some() && now.edited >= since,
        }
    }

    /// A post or an edit that Telegram pushed.
    pub(crate) fn live(&mut self, post: Post) -> Live {
        let Some(mut position) = self.position else {
            return Live::Look;
        };
        if post.message_id > position.message_id {
            if position.message_id.checked_add(1) != Some(post.message_id) {
                return Live::Look;
            }
            position.message_id = post.message_id;
            self.position = Some(position);
            self.remember(&post);
            return Live::Tell(Box::new(FeedEvent::Post { post, position }));
        }
        // A push can wait while a look moves the position past it, and an old post is in no look.
        if !self.changed(&post, i64::MIN) {
            return Live::Nothing;
        }
        // The position stays: an earlier edit may have been missed, and the next look finds it.
        self.remember(&post);
        Live::Tell(Box::new(FeedEvent::Edited { post, position }))
    }

    /// Compares the history with what was told, and gives the difference in order.
    pub(crate) fn look(&mut self, history: History) -> Vec<FeedEvent> {
        let History {
            mut entries,
            complete,
        } = history;
        entries.sort_unstable_by_key(|e| e.id);
        entries.dedup_by_key(|e| e.id);
        let newest = entries.last().map_or(0, |e| e.id);
        let newest_edit = entries
            .iter()
            .filter_map(|e| e.post.as_ref())
            .map(edited)
            .max()
            .unwrap_or(0);

        let Some(mut position) = self.position else {
            for post in entries.iter().filter_map(|e| e.post.as_ref()) {
                self.remember(post);
            }
            self.position = Some(Position {
                message_id: newest,
                edits_until: newest_edit,
            });
            return Vec::new();
        };

        let mut events = Vec::new();
        let last = position.message_id;
        if let Some(oldest) = entries.first().map(|e| e.id)
            && !complete
            && oldest > last.saturating_add(1)
        {
            position.message_id = oldest - 1;
            events.push(FeedEvent::Gap {
                channel: self.channel.id,
                after: last,
                before: oldest,
                position,
            });
        }

        let mut edits = Vec::new();
        for post in entries.into_iter().filter_map(|e| e.post) {
            if post.message_id > last {
                position.message_id = post.message_id;
                self.remember(&post);
                events.push(FeedEvent::Post { post, position });
            } else if self.changed(&post, position.edits_until) {
                edits.push(post);
            } else if !self.recent.contains_key(&post.message_id) {
                self.remember(&post);
            }
        }
        position.message_id = position.message_id.max(newest);

        edits.sort_by_key(edited);
        for post in edits {
            position.edits_until = position.edits_until.max(edited(&post));
            self.remember(&post);
            events.push(FeedEvent::Edited { post, position });
        }
        position.edits_until = position.edits_until.max(newest_edit);
        self.position = Some(position);
        events
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};

    use super::{super::types::ChannelId, *};

    const CHANNEL: ChannelId = ChannelId::new(7);

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).unwrap()
    }

    fn post(id: i32, text: &str) -> Post {
        Post::new(CHANNEL, id, at(1_000 + i64::from(id)), text)
    }

    fn edit(id: i32, text: &str, seconds: i64) -> Post {
        Post {
            edited_at: Some(at(seconds)),
            ..post(id, text)
        }
    }

    fn history(posts: Vec<Post>) -> History {
        History {
            entries: posts
                .into_iter()
                .map(|p| Entry {
                    id: p.message_id,
                    post: Some(p),
                })
                .collect(),
            complete: true,
        }
    }

    fn tracker(position: Option<(i32, i64)>) -> Tracker {
        Tracker::new(
            Channel::new(CHANNEL, 1),
            position.map(|(message_id, edits_until)| Position {
                message_id,
                edits_until,
            }),
        )
    }

    /// `p5` for a post, `e5` for an edit, `g2-9` for a gap, each with the position.
    fn short(events: &[FeedEvent]) -> Vec<String> {
        events
            .iter()
            .map(|e| {
                let (_, p) = e.position().unwrap();
                let what = match e {
                    FeedEvent::Post { post, .. } => format!("p{}", post.message_id),
                    FeedEvent::Edited { post, .. } => format!("e{}", post.message_id),
                    FeedEvent::Gap { after, before, .. } => format!("g{after}-{before}"),
                    other => panic!("{other:?}"),
                };
                format!("{what} @{}/{}", p.message_id, p.edits_until)
            })
            .collect()
    }

    fn told(live: Live) -> Vec<String> {
        match live {
            Live::Tell(event) => short(&[*event]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_first_look_tells_nothing_and_starts_after_the_newest() {
        let mut t = tracker(None);
        assert_eq!(t.live(post(6, "early")), Live::Look);
        assert!(
            t.look(history(vec![post(5, "a"), edit(4, "b", 2_000)]))
                .is_empty()
        );
        let start = Position {
            message_id: 5,
            edits_until: 2_000,
        };
        assert_eq!(t.position(), Some(start));
        assert_eq!(told(t.live(post(6, "c"))), ["p6 @6/2000"]);
        // An empty channel starts with its first post.
        let mut empty = tracker(None);
        assert!(empty.look(history(vec![])).is_empty());
        assert_eq!(told(empty.live(post(1, "a"))), ["p1 @1/0"]);
    }

    #[test]
    fn missed_posts_come_in_order_and_once() {
        let mut t = tracker(Some((3, 0)));
        assert_eq!(t.live(post(6, "six")), Live::Look);
        let all = || vec![post(6, "six"), post(4, "four"), post(3, "three")];
        assert_eq!(short(&t.look(history(all()))), ["p4 @4/0", "p6 @6/0"]);
        assert!(t.look(history(all())).is_empty());
        // Pushed late, after the history had it.
        assert_eq!(t.live(post(4, "four")), Live::Nothing);
        assert_eq!(told(t.live(post(7, "seven"))), ["p7 @7/0"]);
    }

    #[test]
    fn what_is_not_a_post_moves_the_position() {
        let mut t = tracker(Some((3, 0)));
        let mut h = history(vec![post(4, "a")]);
        h.entries.push(Entry { id: 5, post: None });
        assert_eq!(short(&t.look(h)), ["p4 @4/0"]);
        assert_eq!(told(t.live(post(6, "b"))), ["p6 @6/0"]);
    }

    #[test]
    fn a_history_that_does_not_reach_back_is_a_gap() {
        let mut t = tracker(Some((3, 0)));
        let mut h = history(vec![post(20, "a"), post(21, "b")]);
        h.complete = false;
        assert_eq!(short(&t.look(h)), ["g3-20 @19/0", "p20 @20/0", "p21 @21/0"]);
        // The start of the channel was deleted: nothing to fetch, so no gap.
        let mut t = tracker(Some((3, 0)));
        assert_eq!(short(&t.look(history(vec![post(20, "a")]))), ["p20 @20/0"]);
    }

    #[test]
    fn edits_are_told_once_and_only_when_something_changed() {
        let mut t = tracker(None);
        t.look(history(vec![post(1, "a"), post(2, "b")]));
        assert_eq!(told(t.live(edit(1, "A", 5_000))), ["e1 @2/0"]);
        assert_eq!(t.live(edit(1, "A", 5_000)), Live::Nothing);
        // Twice in one second.
        assert_eq!(told(t.live(edit(1, "AA", 5_000))), ["e1 @2/0"]);
        // An older version that comes late.
        assert_eq!(t.live(edit(1, "A", 4_000)), Live::Nothing);
        assert_eq!(t.live(post(1, "a")), Live::Nothing);
        // The look finds the edit that was missed and moves on.
        let h = history(vec![edit(1, "AA", 5_000), edit(2, "B", 4_500)]);
        assert_eq!(short(&t.look(h)), ["e2 @2/4500"]);
        assert_eq!(t.position().unwrap().edits_until, 5_000);
    }

    #[test]
    fn a_history_that_lags_behind_does_not_repeat_an_edit() {
        let mut t = tracker(Some((1, 0)));
        assert_eq!(told(t.live(edit(1, "new", 5_000))), ["e1 @1/0"]);
        assert!(t.look(history(vec![post(1, "old")])).is_empty());
        assert!(t.look(history(vec![edit(1, "new", 5_000)])).is_empty());
    }

    #[test]
    fn edits_during_a_pause_are_found_in_the_order_they_were_made() {
        let mut t = tracker(Some((4, 3_000)));
        let h = history(vec![
            edit(1, "old", 2_999),
            edit(2, "second", 3_200),
            edit(3, "first", 3_100),
            post(4, "same"),
            edit(5, "new and edited", 9_000),
        ]);
        assert_eq!(
            short(&t.look(h)),
            ["p5 @5/3000", "e3 @5/3100", "e2 @5/3200"]
        );
        assert_eq!(t.position().unwrap().edits_until, 9_000);
    }

    #[test]
    fn a_crash_between_two_edits_of_one_second_loses_none() {
        let h = || history(vec![edit(1, "a", 3_100), edit(2, "b", 3_100)]);
        let first = tracker(Some((2, 0))).look(h()).remove(0);
        let (_, stored) = first.position().unwrap();
        let again = tracker(Some((stored.message_id, stored.edits_until))).look(h());
        assert_eq!(short(&again), ["e1 @2/3100", "e2 @2/3100"]);
    }

    #[test]
    fn a_live_edit_does_not_hide_an_earlier_one_that_was_missed() {
        let mut t = tracker(Some((2, 3_000)));
        let Live::Tell(event) = t.live(edit(2, "later", 4_000)) else {
            panic!("an edit");
        };
        let (_, stored) = event.position().unwrap();
        let h = history(vec![edit(1, "earlier", 3_500), edit(2, "later", 4_000)]);
        let again = tracker(Some((stored.message_id, stored.edits_until))).look(h);
        assert_eq!(short(&again), ["e1 @2/3500", "e2 @2/4000"]);
    }

    #[test]
    fn a_pushed_edit_of_an_old_post_is_told_whatever_was_told_since() {
        let mut t = tracker(Some((500, 3_000)));
        assert!(!t.look(history(vec![edit(499, "x", 4_000)])).is_empty());
        assert_eq!(t.position().unwrap().edits_until, 4_000);
        assert_eq!(told(t.live(edit(5, "old", 3_900))), ["e5 @500/4000"]);
        assert_eq!(t.live(edit(5, "old", 3_900)), Live::Nothing);
    }

    #[test]
    fn the_memory_of_posts_is_bounded() {
        let mut t = tracker(Some((0, 0)));
        for id in 1..=1_000 {
            told(t.live(post(id, "x")));
        }
        assert_eq!(t.recent.len(), REMEMBERED);
        assert_eq!(told(t.live(edit(1, "y", 9_000))), ["e1 @1000/0"]);
    }
}
