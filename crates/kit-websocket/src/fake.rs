//! A socket for tests: it tells what the test wants, in the order a real one would.

use std::time::Duration;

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
    sent: mpsc::UnboundedSender<Frame>,
    connected: bool,
}

/// Tells the [`FakeSocket`] what happens. Dropping it stops the socket.
#[derive(Debug)]
pub struct FakeScript {
    events: mpsc::UnboundedSender<SocketEvent>,
    sent: mpsc::UnboundedReceiver<Frame>,
    connected_before: bool,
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
        let socket = Self {
            events: told,
            sent,
            connected: false,
        };
        let script = FakeScript {
            events,
            sent: received,
            connected_before: false,
        };
        (socket, script)
    }
}

#[async_trait]
impl Socket for FakeSocket {
    async fn next(&mut self) -> Result<SocketEvent, SocketStopped> {
        let event = self.events.recv().await;
        match event {
            Some(SocketEvent::Connected) => self.connected = true,
            Some(SocketEvent::Lost { .. }) | None => self.connected = false,
            _ => {}
        }
        event.ok_or(SocketStopped)
    }

    fn send(&mut self, frame: Frame) -> Result<(), SendError> {
        if !self.connected {
            return Err(SendError::NotConnected);
        }
        self.sent.send(frame).map_err(|_| SendError::NotConnected)
    }
}

impl FakeScript {
    fn tell(&self, event: SocketEvent) {
        // The code under test may have dropped its socket, which is its right.
        let _ = self.events.send(event);
    }

    /// A connection opens; from the second one on with a [`SocketEvent::Resync`].
    pub fn connected(&mut self) {
        self.tell(SocketEvent::Connected);
        if std::mem::replace(&mut self.connected_before, true) {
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

    /// The connection is gone, and the next attempt comes in a second.
    pub fn lost(&mut self, reason: LostReason) {
        self.tell(SocketEvent::Lost {
            reason,
            retry_in: Duration::from_secs(1),
        });
    }

    /// What the code under test has sent since the last call.
    pub fn sent(&mut self) -> Vec<Frame> {
        std::iter::from_fn(|| self.sent.try_recv().ok()).collect()
    }
}
