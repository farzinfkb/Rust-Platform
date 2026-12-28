//! The connection: opens it, keeps it alive, tells what comes, and opens the next one.

use std::{fmt, time::Duration};

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use kit_egress::{
    Egress,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Error, Message,
        protocol::{Role, WebSocketConfig},
    },
};
use tracing::{info, warn};

use crate::{
    core::{Frame, LostReason, SendError, Socket, SocketEvent, SocketStopped},
    handshake::{self, Refusal},
};

/// Longest wait for [`Endpoint::open`].
const OPENING: Duration = Duration::from_secs(30);
/// Longest wait for a message to leave.
const WRITE: Duration = Duration::from_secs(10);
/// Longest wait for a farewell.
const FAREWELL: Duration = Duration::from_secs(1);
/// Messages of the application that wait to be sent.
const OUTGOING: usize = 256;
/// How long a connection has to last until the waits start from the shortest again.
const STEADY: Duration = Duration::from_secs(60);

/// How a socket works.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SocketOptions {
    /// How often the server gets a sign of life; default 20 seconds.
    pub ping_every: Duration,
    /// The sign of life. `None`, the default, is the ping of the protocol. Some services want a message of
    /// their own, such as the text `ping`.
    pub ping: Option<Frame>,
    /// After how long without anything from the server the connection counts as lost; default 60 seconds.
    /// It has to be longer than [`SocketOptions::ping_every`], as the answer to a ping counts.
    pub silence: Duration,
    /// Events that wait for the application; default 1024, at least 1.
    pub queue: usize,
    /// How long the application may leave a full queue; default 5 seconds.
    pub patience: Duration,
    /// Largest message in bytes; default 4 MiB.
    pub max_message: usize,
    /// First and longest wait before the next attempt; default 1 second and 1 minute. It doubles in between,
    /// and a random part of up to a half is taken off, so that many clients do not come back at once.
    pub retry: (Duration, Duration),
}

impl Default for SocketOptions {
    fn default() -> Self {
        Self {
            ping_every: Duration::from_secs(20),
            ping: None,
            silence: Duration::from_secs(60),
            queue: 1_024,
            patience: Duration::from_secs(5),
            max_message: 4 * 1_024 * 1_024,
            retry: (Duration::from_secs(1), Duration::from_secs(60)),
        }
    }
}

/// Where to connect, and what to say first. `Debug` shows the host only, for the rest may hold a credential.
#[derive(Clone)]
pub struct Opening {
    pub(crate) url: String,
    pub(crate) headers: HeaderMap,
    pub(crate) first: Vec<Frame>,
}

impl Opening {
    /// A connection to `url`, which starts with `wss://` or `ws://`.
    ///
    /// The URL has to come from the application or its settings, never from a user: private addresses are not
    /// refused.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            headers: HeaderMap::new(),
            first: Vec::new(),
        }
    }

    /// Adds a header to the request that opens the connection. It is hidden from `Debug`.
    #[must_use]
    pub fn header(mut self, name: HeaderName, mut value: HeaderValue) -> Self {
        value.set_sensitive(true);
        self.headers.insert(name, value);
        self
    }

    /// Adds a message that is sent as soon as the connection is open, such as a sign-in or what to subscribe
    /// to. They go out in the order they were added, without waiting for answers.
    #[must_use]
    pub fn send(mut self, frame: Frame) -> Self {
        self.first.push(frame);
        self
    }
}

impl fmt::Debug for Opening {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Opening")
            .field("host", &handshake::host(&self.url))
            .field("headers", &self.headers.len())
            .field("first", &self.first)
            .finish()
    }
}

/// Why an application cannot say where to connect. Its text goes to the log.
pub type EndpointError = Box<dyn std::error::Error + Send + Sync>;

/// Says where to connect. It is asked before each attempt, so it can fetch a fresh token and name what is
/// to be subscribed to by then.
#[async_trait]
pub trait Endpoint: Send + Sync + 'static {
    /// The next connection. It gets 30 seconds.
    ///
    /// # Errors
    ///
    /// Any error is logged and counts as [`LostReason::NotOpened`]; the next attempt follows.
    async fn open(&self) -> Result<Opening, EndpointError>;
}

/// The same connection each time.
#[async_trait]
impl Endpoint for Opening {
    async fn open(&self) -> Result<Opening, EndpointError> {
        Ok(self.clone())
    }
}

/// An event, and the connection it belongs to.
type Told = (u64, SocketEvent);

/// The socket behind [`connect`]. Dropping it closes the connection.
#[derive(Debug)]
pub struct Client {
    events: mpsc::Receiver<Told>,
    outgoing: mpsc::Sender<(u64, Frame)>,
    /// The connection whose events are read; `None` between two of them.
    connection: Option<u64>,
}

#[async_trait]
impl Socket for Client {
    async fn next(&mut self) -> Result<SocketEvent, SocketStopped> {
        let Some((connection, event)) = self.events.recv().await else {
            self.connection = None;
            return Err(SocketStopped);
        };
        match event {
            SocketEvent::Connected => self.connection = Some(connection),
            SocketEvent::Lost { .. } => self.connection = None,
            _ => {}
        }
        Ok(event)
    }

    fn send(&mut self, frame: Frame) -> Result<(), SendError> {
        let connection = self.connection.ok_or(SendError::NotConnected)?;
        self.outgoing
            .try_send((connection, frame))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => SendError::Full,
                mpsc::error::TrySendError::Closed(_) => SendError::NotConnected,
            })
    }
}

/// Opens the connection that `endpoint` names and keeps opening the next one, along the routes that `egress`
/// has for its host. It returns at once; what happens is told by the [`Client`].
///
/// Messages are not compressed: no extension is offered to the server.
///
/// ```no_run
/// # async fn demo(egress: &kit_egress::Egress) -> Result<(), Box<dyn std::error::Error>> {
/// use kit_websocket::{Frame, Opening, Socket, SocketEvent, SocketOptions, connect};
///
/// let prices = Opening::new("wss://stream.example.com/ws").send(Frame::text(r#"{"subscribe":"prices"}"#));
/// let mut socket = connect(egress, prices, SocketOptions::default());
/// loop {
///     match socket.next().await? {
///         SocketEvent::Message(frame) => println!("{} bytes", frame.as_bytes().len()),
///         SocketEvent::Resync => println!("read the whole state again"),
///         _ => {}
///     }
/// }
/// # }
/// ```
///
/// # Panics
///
/// Outside of a Tokio runtime.
pub fn connect(egress: &Egress, endpoint: impl Endpoint, options: SocketOptions) -> Client {
    let (events, told) = mpsc::channel(options.queue.max(1));
    let (sender, outgoing) = mpsc::channel(OUTGOING);
    let driver = Driver {
        egress: egress.clone(),
        endpoint,
        link: Link {
            events,
            outgoing,
            options,
            connection: 0,
        },
        failures: 0,
    };
    tokio::spawn(driver.run());
    Client {
        events: told,
        outgoing: sender,
        connection: None,
    }
}

/// The application dropped its socket.
#[derive(Debug, PartialEq, Eq)]
struct Dropped;

/// Why a connection ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    Lost(LostReason),
    Dropped,
}

impl From<Dropped> for End {
    fn from(_: Dropped) -> Self {
        Self::Dropped
    }
}

struct Driver<E> {
    egress: Egress,
    endpoint: E,
    link: Link,
    /// Attempts in a row that led to no steady connection.
    failures: u32,
}

impl<E: Endpoint> Driver<E> {
    async fn run(mut self) {
        while self.once().await.is_ok() {}
    }

    /// One attempt, the connection if it leads to one, and the wait after it.
    async fn once(&mut self) -> Result<(), Dropped> {
        let opened = tokio::select! {
            biased;
            () = self.link.events.closed() => return Err(Dropped),
            opened = open(&self.egress, &self.endpoint) => opened,
        };
        let (host, refusal) = match opened {
            Err((host, refusal)) => (host, refusal),
            Ok((opening, stream)) => {
                let host = handshake::host(&opening.url);
                let since = Instant::now();
                let end = self.link.serve(stream, opening.first, &host).await;
                if since.elapsed() >= STEADY {
                    self.failures = 0;
                }
                match end {
                    End::Lost(reason) => (host, reason.into()),
                    End::Dropped => return Err(Dropped),
                }
            }
        };
        let retry_in = self.wait().max(refusal.wait.unwrap_or_default());
        self.failures = self.failures.saturating_add(1);
        let reason = refusal.reason;
        warn!(host, ?reason, ?retry_in, "a websocket is not connected");
        self.link
            .tell(SocketEvent::Lost { reason, retry_in })
            .await?;
        tokio::select! {
            () = self.link.events.closed() => Err(Dropped),
            () = sleep(retry_in) => Ok(()),
        }
    }

    fn wait(&self) -> Duration {
        let (first, longest) = self.link.options.retry;
        let doubled = first.saturating_mul(2_u32.saturating_pow(self.failures));
        // The random part is taken off, so the longest wait is never passed.
        doubled
            .min(longest)
            .mul_f64(1.0 - rand::random::<f64>() / 2.0)
    }
}

type Opened<S> = (Opening, S);

async fn open(
    egress: &Egress,
    endpoint: &impl Endpoint,
) -> Result<Opened<kit_egress::reqwest::Upgraded>, (String, Refusal)> {
    let not_opened = || (String::new(), LostReason::NotOpened.into());
    let opening = match timeout(OPENING, endpoint.open()).await {
        Ok(Ok(opening)) => opening,
        Ok(Err(error)) => {
            warn!(%error, "a websocket has no place to connect to");
            return Err(not_opened());
        }
        Err(_) => return Err(not_opened()),
    };
    match handshake::open(egress, &opening).await {
        Ok(stream) => Ok((opening, stream)),
        Err(refusal) => Err((handshake::host(&opening.url), refusal)),
    }
}

/// The way to the application and back, which outlives each connection.
struct Link {
    events: mpsc::Sender<Told>,
    outgoing: mpsc::Receiver<(u64, Frame)>,
    options: SocketOptions,
    /// Connections so far.
    connection: u64,
}

impl Link {
    /// Tells `event`, however long the application takes: there is no connection that could be hurt.
    async fn tell(&self, event: SocketEvent) -> Result<(), Dropped> {
        let told = self.events.send((self.connection, event)).await;
        told.map_err(|_| Dropped)
    }

    /// Tells `event` while a connection is open, which waits meanwhile.
    async fn tell_soon(&self, event: SocketEvent) -> Result<(), End> {
        match timeout(self.options.patience, self.tell(event)).await {
            Ok(told) => Ok(told?),
            Err(_) => Err(End::Lost(LostReason::TooSlow)),
        }
    }

    /// Works on one open connection until it ends.
    async fn serve<S>(&mut self, stream: S, first: Vec<Frame>, host: &str) -> End
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let config = WebSocketConfig::default()
            .max_message_size(Some(self.options.max_message))
            .max_frame_size(Some(self.options.max_message));
        let mut stream = WebSocketStream::from_raw_socket(stream, Role::Client, Some(config)).await;
        self.connection += 1;
        let end = match self.start(&mut stream, first, host).await {
            Ok(()) => self.listen(&mut stream).await,
            Err(end) => end,
        };
        // Best effort: the server may be gone.
        let _ = timeout(FAREWELL, stream.close(None)).await;
        end
    }

    async fn start<S>(
        &self,
        stream: &mut WebSocketStream<S>,
        first: Vec<Frame>,
        host: &str,
    ) -> Result<(), End>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        for frame in first {
            write(stream, message(frame)).await?;
        }
        info!(host, "a websocket is connected");
        self.tell_soon(SocketEvent::Connected).await?;
        if self.connection > 1 {
            self.tell_soon(SocketEvent::Resync).await?;
        }
        Ok(())
    }

    async fn listen<S>(&mut self, stream: &mut WebSocketStream<S>) -> End
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let mut heard = Instant::now();
        let mut ping = heard + self.options.ping_every;
        loop {
            let done = tokio::select! {
                // What has come is read before anybody says that nothing came. A stream that never pauses
                // does not keep the rest waiting: it gets its turn below, after each message.
                biased;
                () = self.events.closed() => return End::Dropped,
                came = stream.next() => {
                    heard = Instant::now();
                    self.came(came).await
                }
                Some(sent) = self.outgoing.recv() => self.pass_on(stream, sent).await,
                () = sleep_until(heard + self.options.silence) => Err(End::Lost(LostReason::Silent)),
                () = sleep_until(ping) => Ok(()),
            };
            if let Err(end) = done {
                return end;
            }
            for _ in 0..OUTGOING {
                let Ok(sent) = self.outgoing.try_recv() else {
                    break;
                };
                if let Err(end) = self.pass_on(stream, sent).await {
                    return end;
                }
            }
            if ping <= Instant::now() {
                ping = Instant::now() + self.options.ping_every;
                let sign = self.options.ping.clone();
                let sign = sign.map_or_else(|| Message::Ping(Default::default()), message);
                if let Err(end) = write(stream, sign).await {
                    return end;
                }
            }
        }
    }

    /// Sends a message of the application, unless it was meant for an earlier connection.
    async fn pass_on<S>(
        &self,
        stream: &mut WebSocketStream<S>,
        (connection, frame): (u64, Frame),
    ) -> Result<(), End>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        if connection == self.connection {
            write(stream, message(frame)).await
        } else {
            Ok(())
        }
    }

    /// Deals with what the server sent.
    async fn came(&self, came: Option<Result<Message, Error>>) -> Result<(), End> {
        let frame = match came {
            Some(Ok(Message::Text(text))) => Frame::Text(text.as_str().to_owned()),
            Some(Ok(Message::Binary(bytes))) => Frame::Binary(bytes.into()),
            // The library answers a ping by itself.
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => return Ok(()),
            Some(Ok(Message::Close(close))) => {
                let code = close.map(|close| close.code.into());
                return Err(End::Lost(LostReason::Closed { code }));
            }
            Some(Err(error)) => return Err(End::Lost(reason(&error))),
            None => return Err(End::Lost(LostReason::Broken)),
        };
        self.tell_soon(SocketEvent::Message(frame)).await
    }
}

fn message(frame: Frame) -> Message {
    match frame {
        Frame::Text(text) => Message::text(text),
        Frame::Binary(bytes) => Message::binary(bytes),
    }
}

fn reason(error: &Error) -> LostReason {
    match error {
        Error::Capacity(_) => LostReason::TooLarge,
        Error::Io(_) | Error::ConnectionClosed | Error::AlreadyClosed => LostReason::Broken,
        Error::Protocol(p) if *p == tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake => {
            LostReason::Broken
        }
        _ => LostReason::Protocol,
    }
}

/// Sends one message. A server that takes nothing for a while is as good as gone.
async fn write<S>(stream: &mut WebSocketStream<S>, message: Message) -> Result<(), End>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    match timeout(WRITE, stream.send(message)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(End::Lost(reason(&error))),
        Err(_) => Err(End::Lost(LostReason::Broken)),
    }
}

#[cfg(test)]
mod tests;
