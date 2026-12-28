//! A socket for tests: it tells what the test wants, in the order a real one would.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::core::{Frame, LostReason, SendError, Socket, SocketEvent, SocketStopped};

/// The socket that the code under test gets. It waits when nothing is left to tell.
///
/// ```
/// use kit_websocket::{LostReason, Socket, SocketEvent, fake::FakeSocket};
///
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
/// let (mut socket, mut script) = FakeSocket::new();
/// script.connected();
/// script.lost(LostReason::Silent);
/// script.connected();
/// assert_eq!(socket.next().await, Ok(SocketEvent::Connected));
/// assert!(matches!(socket.next().await, Ok(SocketEvent::Lost { .. })));
/// assert_eq!(socket.next().await, Ok(SocketEvent::Connected));
/// assert_eq!(socket.next().await, Ok(SocketEvent::Resync));
/// # });
/// ```
#[derive(Debug)]
pub struct FakeSocket {
    events: mpsc::UnboundedReceiver<SocketEvent>,
    sent: mpsc::UnboundedSender<(u64, Frame)>,
    full: Arc<AtomicBool>,
    /// Connections that were read, and whether the last one is still there.
    connections: u64,
    connected: bool,
}

/// Tells the [`FakeSocket`] what happens. Dropping it stops the socket.
#[derive(Debug)]
pub struct FakeScript {
    events: mpsc::UnboundedSender<SocketEvent>,
    sent: mpsc::UnboundedReceiver<(u64, Frame)>,
    full: Arc<AtomicBool>,
    /// What went out before the connection was lost.
    arrived: Vec<Frame>,
    connections: u64,
    connected: bool,
    missed: bool,
}

impl FakeSocket {
    /// A socket and the script that drives it.
    #[allow(
        clippy::new_ret_no_self,
        reason = "the two halves are of no use without each other"
    )]
    pub fn new() -> (Self, FakeScript) {
        let (events, told) = mpsc::unbounded_channel();
        let (sent, received) = mpsc::unbounded_channel();
        let full = Arc::new(AtomicBool::new(false));
        let socket = Self {
            events: told,
            sent,
            full: Arc::clone(&full),
            connections: 0,
            connected: false,
        };
        let script = FakeScript {
            events,
            sent: received,
            full,
            arrived: Vec::new(),
            connections: 0,
            connected: false,
            missed: false,
        };
        (socket, script)
    }
}

#[async_trait]
impl Socket for FakeSocket {
    async fn next(&mut self) -> Result<SocketEvent, SocketStopped> {
        let event = self.events.recv().await;
        match event {
            Some(SocketEvent::Connected) => {
                self.connections += 1;
                self.connected = true;
            }
            Some(SocketEvent::Lost { .. }) | None => self.connected = false,
            _ => {}
        }
        event.ok_or(SocketStopped)
    }

    fn send(&mut self, frame: Frame) -> Result<(), SendError> {
        if !self.connected {
            return Err(SendError::NotConnected);
        }
        if self.full.load(Ordering::Relaxed) {
            return Err(SendError::Full);
        }
        let sent = self.sent.send((self.connections, frame));
        sent.map_err(|_| SendError::NotConnected)
    }
}

impl FakeScript {
    fn tell(&self, event: SocketEvent) {
        // The code under test may have dropped its socket, which is its right.
        let _ = self.events.send(event);
    }

    fn receive(&mut self) {
        while let Ok((connection, frame)) = self.sent.try_recv() {
            // The real socket drops what was meant for a connection that is gone.
            if self.connected && connection == self.connections {
                self.arrived.push(frame);
            }
        }
    }

    /// A connection opens, with a [`SocketEvent::Resync`] if one was lost before.
    pub fn connected(&mut self) {
        self.receive();
        self.connections += 1;
        self.connected = true;
        self.tell(SocketEvent::Connected);
        if std::mem::take(&mut self.missed) {
            self.tell(SocketEvent::Resync);
        }
    }

    /// The server sends a text.
    pub fn text(&mut self, text: impl Into<String>) {
        self.message(Frame::text(text));
    }

    /// The server sends a message.
    pub fn message(&mut self, frame: Frame) {
        self.tell(SocketEvent::Message(frame));
    }

    /// The connection is gone, or an attempt has failed, and the next one comes in a second.
    pub fn lost(&mut self, reason: LostReason) {
        self.receive();
        self.connected = false;
        self.missed = true;
        self.tell(SocketEvent::Lost {
            reason,
            retry_in: Duration::from_secs(1),
        });
    }

    /// Whether too many messages wait, so that the code under test gets [`SendError::Full`].
    pub fn full(&mut self, full: bool) {
        self.full.store(full, Ordering::Relaxed);
    }

    /// What the code under test has sent since the last call. What it sent to a connection that was already
    /// lost is not in it.
    pub fn sent(&mut self) -> Vec<Frame> {
        self.receive();
        std::mem::take(&mut self.arrived)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_message_reaches_only_the_connection_it_was_meant_for() {
        let (mut socket, mut script) = FakeSocket::new();
        let frame = Frame::text;
        assert_eq!(socket.send(frame("early")), Err(SendError::NotConnected));
        script.connected();
        assert_eq!(socket.next().await, Ok(SocketEvent::Connected));
        socket.send(frame("one")).unwrap();
        script.lost(LostReason::Broken);
        // The code does not know yet.
        socket.send(frame("two")).unwrap();
        script.connected();
        socket.send(frame("three")).unwrap();
        assert_eq!(script.sent(), [frame("one")]);
        for _ in 0..2 {
            socket.next().await.unwrap();
        }
        script.full(true);
        assert_eq!(socket.send(frame("four")), Err(SendError::Full));
        script.full(false);
        socket.send(frame("five")).unwrap();
        assert_eq!(script.sent(), [frame("five")]);
        assert_eq!(socket.next().await, Ok(SocketEvent::Resync));
        drop(script);
        assert_eq!(socket.next().await, Err(SocketStopped));
    }

    #[tokio::test]
    async fn a_first_attempt_that_fails_is_a_loss_too() {
        let (mut socket, mut script) = FakeSocket::new();
        script.lost(LostReason::Unreachable);
        script.connected();
        assert!(matches!(socket.next().await, Ok(SocketEvent::Lost { .. })));
        assert_eq!(socket.next().await, Ok(SocketEvent::Connected));
        assert_eq!(socket.next().await, Ok(SocketEvent::Resync));
    }
}
