//! What the intake remembers in the process, so that a request nobody needs costs no query.
//!
//! Every process counts for itself: the limits hold for each, not for all together.

use std::collections::HashMap;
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

/// Makes room for one more: the ones that no longer matter go, and all when that is not enough.
fn make_room<T>(all: &mut HashMap<String, T>, matters: impl Fn(&T) -> bool) {
    if all.len() >= MOST {
        all.retain(|_, one| matters(one));
        if all.len() >= MOST {
            all.clear();
        }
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
        make_room(&mut counts, |&(start, _)| still(start, now).is_some());
        counts.insert(name.to_owned(), (now, 1));
        Ok(())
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
    /// How long somebody who was found counts as found, though their data is asked for again much sooner.
    const FOUND: Duration = Duration::from_secs(600);

    pub(crate) fn get(&self, name: &str) -> Option<Seen<T>> {
        lock(&self.0).get(name).cloned()
    }

    pub(crate) fn put(&self, name: &str, found: Option<Arc<T>>, now: Instant) {
        let mut known = lock(&self.0);
        if !known.contains_key(name) {
            // Those that were found stay longest: names that somebody invents must not push them out.
            make_room(&mut known, |seen| {
                seen.found.is_some() && now.saturating_duration_since(seen.at) < Self::FOUND
            });
        }
        known.insert(name.to_owned(), Seen { found, at: now });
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
}
