//! The contract: what a socket tells. No I/O.

use std::{fmt, time::Duration};

use async_trait::async_trait;

/// One message. `Debug` shows its size only.
#[derive(Clone, PartialEq, Eq)]
pub enum Frame {
    /// Text, which is most often JSON.
    Text(String),
    /// Bytes.
    Binary(Vec<u8>),
}

impl Frame {
    /// A text message.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    /// The bytes of the message, of a text too.
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Binary(bytes) => bytes,
        }
    }
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            Self::Text(_) => "Text",
            Self::Binary(_) => "Binary",
        };
        write!(f, "{kind}({} bytes)", self.as_bytes().len())
    }
}

/// What happened, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SocketEvent {
    /// A connection is open, and the first messages to the server were sent.
    Connected,
    /// This is not the first connection: messages between the two are missing. Comes right after
    /// [`SocketEvent::Connected`], before any message.
    Resync,
    /// A message of the server.
    Message(Frame),
    /// The connection is gone, or an attempt to open one failed. The next attempt follows by itself.
    Lost {
        /// Why.
        reason: LostReason,
        /// The wait before the next attempt.
        retry_in: Duration,
    },
}

/// Why there is no connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LostReason {
    /// The application did not say where to connect: its own part failed or took too long.
    NotOpened,
    /// The server cannot be reached.
    Unreachable,
    /// The server answered with this HTTP status instead of opening a WebSocket.
    Refused {
        /// Such as 401 or 429.
        status: u16,
    },
    /// The server closed the connection.
    Closed {
        /// The code it gave, such as 1001 for a restart.
        code: Option<u16>,
    },
    /// The connection broke.
    Broken,
    /// Nothing came for too long.
    Silent,
    /// The server broke the rules of the protocol.
    Protocol,
    /// A message was larger than allowed.
    TooLarge,
    /// The application did not read for too long.
    TooSlow,
}

/// The socket will tell nothing more: the work behind it has ended, as when the program stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the socket has stopped")]
pub struct SocketStopped;

/// Why a message was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SendError {
    /// There is no connection. Another one comes with [`SocketEvent::Connected`].
    #[error("the socket is not connected")]
    NotConnected,
    /// Too many messages wait to be sent.
    #[error("too many messages wait to be sent")]
    Full,
}

/// A connection that comes back by itself.
#[async_trait]
pub trait Socket: Send {
    /// Waits for what happens next. Dropping the future loses nothing, so it can stand in a `select!`.
    ///
    /// # Errors
    ///
    /// [`SocketStopped`], and the same again for each later call.
    async fn next(&mut self) -> Result<SocketEvent, SocketStopped>;

    /// Sends `frame` on the connection whose events are being read. It never goes out on a later one: if this
    /// one is gone it is dropped, and [`SocketEvent::Lost`] follows. `Ok` means that it waits to be sent.
    ///
    /// What each connection needs, such as a sign-in, belongs into the opening of the connection.
    ///
    /// # Errors
    ///
    /// [`SendError`].
    fn send(&mut self, frame: Frame) -> Result<(), SendError>;
}
