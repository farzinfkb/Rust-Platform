//! What waits to be written to one stream.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};

use axum::body::Bytes;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::core::{RESYNC, frame};

/// The queue between the listener, which never waits for a stream, and the stream.
pub(crate) struct Line {
    state: Mutex<State>,
    wake: Notify,
    /// For the one who waits for the end.
    ended: Notify,
    /// The most frames that wait.
    max: usize,
}

struct State {
    /// Written before anything else, whatever is lost.
    first: Option<Bytes>,
    queue: VecDeque<Bytes>,
    /// The number of the last message, so that one for two rooms of this stream is queued once.
    last: u64,
    /// Events were lost: from this time on the client is told to read everything again. Until then nothing is queued, since
    /// that covers it.
    resync: Option<Instant>,
    closed: bool,
    /// What is still written after the order to end.
    farewell: Option<Bytes>,
}

enum Next {
    Frame(Bytes),
    End,
    Wait(Option<Instant>),
}

impl Line {
    pub(crate) fn new(first: Bytes, max: usize) -> Self {
        Line {
            state: Mutex::new(State {
                first: Some(first),
                queue: VecDeque::new(),
                last: 0,
                resync: None,
                closed: false,
                farewell: None,
            }),
            wake: Notify::new(),
            ended: Notify::new(),
            max: max.max(1),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues the frame of message `number`. A client that reads too slowly loses the queue and is told so.
    pub(crate) fn push(&self, number: u64, frame: &Bytes) {
        let mut state = self.state();
        if state.last == number || state.resync.is_some() {
            return;
        }
        state.last = number;
        if state.queue.len() < self.max {
            state.queue.push_back(frame.clone());
        } else {
            state.queue.clear();
            state.resync = Some(Instant::now());
        }
        drop(state);
        self.wake.notify_one();
    }

    /// Has the client read everything again, from `at` on.
    pub(crate) fn resync(&self, at: Instant) {
        let mut state = self.state();
        state.queue.clear();
        state.resync = Some(state.resync.map_or(at, |before| before.min(at)));
        drop(state);
        self.wake.notify_one();
    }

    /// Ends the stream, with a last frame if there is one; what still waits is not written.
    pub(crate) fn close(&self, farewell: Option<Bytes>) {
        let mut state = self.state();
        if !state.closed {
            state.closed = true;
            state.farewell = farewell;
        }
        drop(state);
        self.wake.notify_one();
        self.ended.notify_one();
    }

    /// Completes when the stream was told to end. For one caller.
    pub(crate) async fn ended(&self) {
        self.ended.notified().await;
    }

    fn take(&self) -> Next {
        let mut state = self.state();
        if state.closed {
            return state.farewell.take().map_or(Next::End, Next::Frame);
        }
        if let Some(first) = state.first.take() {
            return Next::Frame(first);
        }
        match state.resync {
            Some(at) if at <= Instant::now() => {
                state.resync = None;
                Next::Frame(Bytes::from(frame(RESYNC, "{}")))
            }
            Some(at) => Next::Wait(Some(at)),
            None => state
                .queue
                .pop_front()
                .map_or(Next::Wait(None), Next::Frame),
        }
    }

    /// The next frame to write, or `None` at the end. A call that is dropped takes nothing.
    pub(crate) async fn next(&self) -> Option<Bytes> {
        loop {
            match self.take() {
                Next::Frame(frame) => return Some(frame),
                Next::End => return None,
                Next::Wait(None) => self.wake.notified().await,
                Next::Wait(Some(at)) => tokio::select! {
                    () = self.wake.notified() => {}
                    () = tokio::time::sleep_until(at) => {}
                },
            }
        }
    }
}
