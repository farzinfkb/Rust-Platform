//! What the intake remembers in the process, so that a request nobody needs costs no query.
//!
//! Every process counts for itself: the limits hold for each, not for all together.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long a count lasts.
const WINDOW: Duration = Duration::from_secs(60);
/// Names that are remembered. Whoever invents names must not fill the memory.
const MOST: usize = 10_000;

fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every value behind these locks is whole after any step.
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Makes room when there is none: the tenth that ranks lowest goes. So many at once, for it looks at all of them.
fn make_room<T, R: Ord + Copy>(all: &mut HashMap<String, T>, rank: impl Fn(&T) -> R) {
    if all.len() >= MOST {
        let mut ranks: Vec<R> = all.values().map(&rank).collect();
        let (_, &mut highest, _) = ranks.select_nth_unstable(MOST / 10);
        all.retain(|_, one| rank(one) > highest);
    }
}

/// Counts per name in windows of a minute that begin with the first hit.
#[derive(Default)]
pub(crate) struct Counts(Mutex<HashMap<String, (Instant, u32)>>);

/// Seconds until somebody who came too often may come again.
pub(crate) type Wait = u64;

impl Counts {
    /// Whether `name` has all its hits already.
    pub(crate) fn full(&self, name: &str, limit: u32, now: Instant) -> Result<(), Wait> {
        match lock(&self.0).get(name) {
            Some(&(start, count)) if count >= limit => still(start, now).map_or(Ok(()), Err),
            _ => Ok(()),
        }
    }

    /// Counts one, unless `name` has all its hits.
    pub(crate) fn hit(&self, name: &str, limit: u32, now: Instant) -> Result<(), Wait> {
        let mut counts = lock(&self.0);
        if let Some((start, count)) = counts.get_mut(name) {
            match still(*start, now) {
                Some(wait) if *count >= limit => return Err(wait),
                Some(_) => *count += 1,
                None => (*start, *count) = (now, 1),
            }
            return Ok(());
        }
        make_room(&mut counts, |&(start, _)| start);
        counts.insert(name.to_owned(), (now, 1));
        Ok(())
    }

    /// Counts one, which is given back when the answer is dropped, unless it is [kept](Hit::keep).
    pub(crate) fn reserve<'a>(
        &'a self,
        name: &'a str,
        limit: u32,
        now: Instant,
    ) -> Result<Hit<'a>, Wait> {
        self.hit(name, limit, now)?;
        Ok(Hit { counts: self, name })
    }
}

/// A hit that may be given back.
pub(crate) struct Hit<'a> {
    counts: &'a Counts,
    name: &'a str,
}

impl Hit<'_> {
    /// It counts.
    pub(crate) fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for Hit<'_> {
    fn drop(&mut self) {
        // In a window that began since, one hit too few is counted.
        if let Some((_, count)) = lock(&self.counts.0).get_mut(self.name) {
            *count = count.saturating_sub(1);
        }
    }
}

/// What is left of a window, in whole seconds from one up.
fn still(start: Instant, now: Instant) -> Option<Wait> {
    let left = WINDOW.checked_sub(now.saturating_duration_since(start))?;
    (!left.is_zero()).then(|| left.as_secs() + u64::from(left.subsec_nanos() > 0))
}

/// What was found under a name, and when.
pub(crate) struct Seen<T> {
    /// `None` when there was nobody.
    pub(crate) found: Option<Arc<T>>,
    pub(crate) at: Instant,
}

impl<T> Clone for Seen<T> {
    fn clone(&self) -> Self {
        Seen {
            found: self.found.clone(),
            at: self.at,
        }
    }
}

/// The last answers to "who is this".
pub(crate) struct Known<T>(Mutex<HashMap<String, Seen<T>>>);

impl<T> Default for Known<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T> Known<T> {
    pub(crate) fn get(&self, name: &str) -> Option<Seen<T>> {
        lock(&self.0).get(name).cloned()
    }

    pub(crate) fn put(&self, name: &str, found: Option<Arc<T>>, now: Instant) {
        let mut known = lock(&self.0);
        if !known.contains_key(name) {
            // Those that were found stay longest: names that somebody invents must not push them out.
            make_room(&mut known, |seen| (seen.found.is_some(), seen.at));
        }
        known.insert(name.to_owned(), Seen { found, at: now });
    }
}

/// Has those who ask for the same name do so one after another, so that the first answer serves all.
#[derive(Default)]
pub(crate) struct Turns(Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl Turns {
    pub(crate) fn of<'a>(&'a self, name: &'a str) -> Turn<'a> {
        let mut turns = lock(&self.0);
        let turn = turns.entry(name.to_owned()).or_default();
        let turn = Arc::clone(turn);
        Turn {
            turns: self,
            name,
            turn,
        }
    }
}

/// One of those who ask for a name. The last one to go clears up.
pub(crate) struct Turn<'a> {
    turns: &'a Turns,
    name: &'a str,
    turn: Arc<tokio::sync::Mutex<()>>,
}

impl Turn<'_> {
    pub(crate) async fn come(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.turn.lock().await
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut turns = lock(&self.turns.0);
        if let Entry::Occupied(turn) = turns.entry(self.name.to_owned()) {
            // This one and the one in the map. Others are made under the same lock.
            if Arc::strong_count(turn.get()) == 2 {
                turn.remove();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_begins_with_the_first_hit() {
        let counts = Counts::default();
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        assert_eq!(counts.full("a", 2, at(0)), Ok(()));
        assert_eq!(counts.hit("a", 2, at(0)), Ok(()));
        assert_eq!(counts.hit("a", 2, at(30_000)), Ok(()));
        assert_eq!(counts.hit("a", 2, at(30_500)), Err(30));
        assert_eq!(counts.full("a", 2, at(59_999)), Err(1));
        assert_eq!(counts.full("a", 2, at(60_000)), Ok(()));
        assert_eq!(counts.hit("b", 2, at(30_500)), Ok(()));
        assert_eq!(counts.hit("a", 2, at(60_000)), Ok(()));
        assert_eq!(counts.hit("a", 2, at(61_000)), Ok(()));
        assert_eq!(counts.hit("a", 2, at(62_000)), Err(58));

        counts.reserve("c", 1, at(0)).unwrap().keep();
        assert_eq!(counts.full("c", 1, at(0)), Err(60));
        drop(counts.reserve("d", 1, at(0)).unwrap());
        assert_eq!(counts.full("d", 1, at(0)), Ok(()));
    }

    #[test]
    fn invented_names_fill_nothing() {
        let (counts, known) = (Counts::default(), Known::default());
        let now = Instant::now();
        known.put("real", Some(Arc::new(1)), now);
        for n in 0..=MOST {
            let name = n.to_string();
            counts.hit(&name, 1, now).unwrap();
            known.put(&name, None, now);
        }
        assert!(lock(&counts.0).len() <= MOST);
        assert!(lock(&known.0).len() <= MOST);
        assert!(known.get("real").unwrap().found.is_some());
        assert!(known.get("0").is_none());
        assert!(known.get(&MOST.to_string()).unwrap().found.is_none());
    }

    #[test]
    fn the_oldest_make_room() {
        let counts = Counts::default();
        let start = Instant::now();
        for n in 0..=MOST as u64 {
            let at = start + Duration::from_micros(n);
            counts.hit(&n.to_string(), 1, at).unwrap();
        }
        let full = |name: usize| counts.full(&name.to_string(), 1, start).is_err();
        assert!(!full(0) && !full(MOST / 10));
        assert!(full(MOST / 10 + 1) && full(MOST));
    }

    #[tokio::test]
    async fn turns_leave_nothing_behind() {
        let turns = Turns::default();
        let (one, two) = (turns.of("a"), turns.of("a"));
        let first = one.come().await;
        let waiting = two.come();
        assert!(at_once(waiting).await.is_none());
        drop(first);
        assert!(at_once(two.come()).await.is_some());
        drop(one);
        assert_eq!(lock(&turns.0).len(), 1);
        drop(two);
        assert!(lock(&turns.0).is_empty());
    }

    /// What is ready at once.
    async fn at_once<F: Future>(future: F) -> Option<F::Output> {
        tokio::time::timeout(Duration::ZERO, future).await.ok()
    }
}
