//! The open streams of this process and their rooms.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::core::{Arrived, Member, Room};
use crate::line::Line;

/// A signal for everyone reaches the clients over this long, so that they do not all read again at once.
const SPREAD: Duration = Duration::from_secs(2);

pub(crate) struct Registry {
    state: Mutex<Rooms>,
    /// Changes when notifications were lost.
    missed: watch::Sender<()>,
}

#[derive(Default)]
struct Rooms {
    rooms: HashMap<Room, HashMap<u64, Arc<Line>>>,
    /// All streams, by their number, with their rooms.
    lines: HashMap<u64, (Arc<Line>, Vec<Room>)>,
    /// Numbers for streams and messages.
    count: u64,
    /// How often streams were told to end.
    closings: u64,
    shut: bool,
}

impl Rooms {
    /// Takes a stream out of its rooms, if it is still there.
    fn leave(&mut self, number: u64) -> Option<Arc<Line>> {
        let (line, rooms) = self.lines.remove(&number)?;
        for room in rooms {
            if let Entry::Occupied(mut lines) = self.rooms.entry(room) {
                lines.get_mut().remove(&number);
                if lines.get().is_empty() {
                    lines.remove();
                }
            }
        }
        Some(line)
    }
}

/// Why nobody can join.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The user holds the most streams already.
    TooMany,
    /// The process ends.
    Shut,
}

impl Registry {
    pub(crate) fn new() -> Self {
        Registry {
            state: Mutex::default(),
            missed: watch::channel(()).0,
        }
    }

    fn rooms(&self) -> MutexGuard<'_, Rooms> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn open(&self) -> usize {
        self.rooms().lines.len()
    }

    /// Changes whenever streams are told to end.
    pub(crate) fn closings(&self) -> u64 {
        self.rooms().closings
    }

    /// Changes when notifications were lost: one of them may have been to end a stream.
    pub(crate) fn doubts(&self) -> watch::Receiver<()> {
        self.missed.subscribe()
    }

    pub(crate) fn join(
        self: &Arc<Self>,
        member: &Member,
        line: Line,
        most: usize,
    ) -> Result<Seat, Refused> {
        let mut state = self.rooms();
        if state.shut {
            return Err(Refused::Shut);
        }
        let user = Room::user(member.user);
        if state.rooms.get(&user).map_or(0, HashMap::len) >= most {
            return Err(Refused::TooMany);
        }
        state.count += 1;
        let number = state.count;
        let line = Arc::new(line);
        let mut rooms = member.rooms.clone();
        rooms.extend([user, Room::session(member.session)]);
        let rooms: Vec<Room> = rooms.into_iter().collect();
        for room in &rooms {
            let room = state.rooms.entry(room.clone()).or_default();
            room.insert(number, Arc::clone(&line));
        }
        state.lines.insert(number, (Arc::clone(&line), rooms));
        drop(state);
        Ok(Seat {
            registry: Arc::clone(self),
            number,
            line,
        })
    }

    pub(crate) fn arrived(&self, message: Arrived) {
        let mut state = self.rooms();
        match message {
            Arrived::Event { rooms, frame } => {
                state.count += 1;
                let (number, frame) = (state.count, Bytes::from(frame));
                let lines = rooms.iter().filter_map(|room| state.rooms.get(room));
                for line in lines.flat_map(HashMap::values) {
                    line.push(number, &frame);
                }
            }
            Arrived::Close(room) => {
                state.closings += 1;
                let lines = state.rooms.get(&room).into_iter();
                let numbers: Vec<u64> = lines.flat_map(HashMap::keys).copied().collect();
                // Out at once: a client that does not read may keep its connection for long.
                for line in numbers.into_iter().filter_map(|number| state.leave(number)) {
                    line.close(None);
                }
            }
        }
    }

    /// Notifications were lost.
    pub(crate) fn missed(&self) {
        let now = Instant::now();
        let state = self.rooms();
        for (line, _) in state.lines.values() {
            line.resync(now + spread(SPREAD));
        }
        drop(state);
        self.missed.send_replace(());
    }

    /// Ends all streams and lets nobody in any more.
    pub(crate) fn shut(&self) {
        let mut state = self.rooms();
        state.shut = true;
        state.rooms.clear();
        for (_, (line, _)) in state.lines.drain() {
            line.close(None);
        }
    }
}

/// A place in the rooms, given back when the stream ends or is dropped.
pub(crate) struct Seat {
    registry: Arc<Registry>,
    number: u64,
    pub(crate) line: Arc<Line>,
}

impl Seat {
    /// Leaves the rooms and ends the stream, with a last frame if there is one.
    pub(crate) fn end(&self, farewell: Option<Bytes>) {
        self.registry.rooms().leave(self.number);
        self.line.close(farewell);
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.registry.rooms().leave(self.number);
    }
}

/// A random time below `most`.
pub(crate) fn spread(most: Duration) -> Duration {
    // Ids end in random bits.
    let [.., a, b, c, d] = kit_db::new_id().into_bytes();
    most.mul_f64(f64::from(u32::from_be_bytes([a, b, c, d])) / f64::from(u32::MAX))
}
