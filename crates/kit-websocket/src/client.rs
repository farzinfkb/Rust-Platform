//! The connection: opens it, keeps it alive, tells what comes, and opens the next one.

use std::{fmt, sync::Arc, time::Duration};

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use kit_egress::{
    Egress,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    time::{Instant, sleep, sleep_until, timeout, timeout_at},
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

/// Longest time of any option.
const DAY: Duration = Duration::from_secs(86_400);

/// How a socket works. A value outside of its limits is moved to the nearest one.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SocketOptions {
    /// How often the server gets a sign of life; default 20 seconds, at least 1 second and at most half of
    /// [`SocketOptions::silence`], as the answer to a ping counts as a sign of the server.
    pub ping_every: Duration,
    /// The sign of life. `None`, the default, is the ping of the protocol. Some services want a message of
    /// their own, such as the text `ping`.
    pub ping: Option<Frame>,
    /// After how long without anything from the server the connection counts as lost; default 60 seconds, from
    /// 2 seconds to a day.
    pub silence: Duration,
    /// Events that wait for the application; default 1024, from 1 to a million.
    pub queue: usize,
    /// Bytes of messages that wait for the application; default 64 MiB, at most 4 GiB. A single message that is larger waits
    /// alone.
    pub queue_bytes: usize,
    /// How long the application may take to bring a full queue down to half; default 5 seconds, at most a day.
    pub patience: Duration,
    /// Largest message in bytes; default 4 MiB.
    pub max_message: usize,
    /// First and longest wait before the next attempt; default 1 second and 1 minute, from 100 milliseconds to
    /// a day. It doubles in between, and a random part of up to a half is taken off, so that many clients do
    /// not come back at once.
    pub retry: (Duration, Duration),
}

impl Default for SocketOptions {
    fn default() -> Self {
        Self {
            ping_every: Duration::from_secs(20),
            ping: None,
            silence: Duration::from_secs(60),
            queue: 1_024,
            queue_bytes: 64 * 1_024 * 1_024,
            patience: Duration::from_secs(5),
            max_message: 4 * 1_024 * 1_024,
            retry: (Duration::from_secs(1), Duration::from_secs(60)),
        }
    }
}

impl SocketOptions {
    fn within_limits(mut self) -> Self {
        let second = Duration::from_secs(1);
        self.silence = self.silence.clamp(2 * second, DAY);
        self.ping_every = self.ping_every.clamp(second, self.silence / 2);
        self.queue = self.queue.clamp(1, 1_000_000);
        self.patience = self.patience.min(DAY);
        let (first, longest) = self.retry;
        let first = first.clamp(Duration::from_millis(100), DAY);
        self.retry = (first, longest.clamp(first, DAY));
        self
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

/// An event, the connection it belongs to, and its share of [`SocketOptions::queue_bytes`].
type Told = (u64, SocketEvent, Option<OwnedSemaphorePermit>);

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
        let Some((connection, event, _share)) = self.events.recv().await else {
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
/// A wait that the server names with `Retry-After` is kept, up to an hour.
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
    let (link, client) = Link::new(options.within_limits());
    let driver = Driver {
        egress: egress.clone(),
        endpoint,
        backoff: Backoff {
            retry: link.options.retry,
            failures: 0,
        },
        link,
    };
    tokio::spawn(driver.run());
    client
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

/// The waits between two attempts.
struct Backoff {
    /// The first and the longest.
    retry: (Duration, Duration),
    /// Attempts in a row that led to no steady connection.
    failures: u32,
}

impl Backoff {
    /// The wait after an attempt that led to a connection of this length.
    fn after(&mut self, lasted: Duration) -> Duration {
        if lasted >= STEADY {
            self.failures = 0;
        }
        let (first, longest) = self.retry;
        let doubled = first.saturating_mul(2_u32.saturating_pow(self.failures));
        self.failures = self.failures.saturating_add(1);
        // The random part is taken off, so the longest wait is never passed.
        doubled
            .min(longest)
            .mul_f64(1.0 - rand::random::<f64>() / 2.0)
    }
}

struct Driver<E> {
    egress: Egress,
    endpoint: E,
    backoff: Backoff,
    link: Link,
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
        let (host, refusal, lasted) = match opened {
            Err((host, refusal)) => (host, refusal, Duration::ZERO),
            Ok((opening, stream)) => {
                let host = handshake::host(&opening.url);
                let since = Instant::now();
                let end = self.link.serve(stream, opening.first, &host).await;
                match end {
                    End::Lost(reason) => (host, reason.into(), since.elapsed()),
                    End::Dropped => return Err(Dropped),
                }
            }
        };
        let wait = self.backoff.after(lasted);
        let retry_in = wait.max(refusal.wait.unwrap_or_default());
        let reason = refusal.reason;
        warn!(host, ?reason, ?retry_in, "a websocket is not connected");
        self.link.lost(reason, retry_in).await?;
        tokio::select! {
            () = self.link.events.closed() => Err(Dropped),
            () = sleep(retry_in) => Ok(()),
        }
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
    /// What is left of [`SocketOptions::queue_bytes`].
    room: Arc<Semaphore>,
    /// Since when the queue is full, or was and is not down to half yet.
    full: Option<Instant>,
    /// Connections so far.
    connection: u64,
    /// Whether something was lost since the last [`SocketEvent::Resync`].
    missed: bool,
}

impl Link {
    fn new(options: SocketOptions) -> (Self, Client) {
        let (events, told) = mpsc::channel(options.queue);
        let (sender, outgoing) = mpsc::channel(OUTGOING);
        // Shares are counted with 32 bits.
        let room = options.queue_bytes.clamp(1, u32::MAX as usize);
        let link = Self {
            events,
            outgoing,
            options: SocketOptions {
                queue_bytes: room,
                ..options
            },
            room: Arc::new(Semaphore::new(room)),
            full: None,
            connection: 0,
            missed: false,
        };
        let client = Client {
            events: told,
            outgoing: sender,
            connection: None,
        };
        (link, client)
    }

    /// Tells of a loss, however long the application takes: there is no connection that could be hurt.
    async fn lost(&mut self, reason: LostReason, retry_in: Duration) -> Result<(), Dropped> {
        self.missed = true;
        let lost = SocketEvent::Lost { reason, retry_in };
        let told = self.events.send((self.connection, lost, None)).await;
        told.map_err(|_| Dropped)
    }

    /// Tells `event` while a connection is open, which waits meanwhile, but not for long.
    async fn tell(&mut self, event: SocketEvent) -> Result<(), End> {
        let half = |left: usize, all: usize| left >= all.div_ceil(2);
        if half(self.events.capacity(), self.events.max_capacity())
            && half(self.room.available_permits(), self.options.queue_bytes)
        {
            self.full = None;
        }
        let bytes = match &event {
            SocketEvent::Message(frame) => frame.as_bytes().len().min(self.options.queue_bytes),
            _ => 0,
        };
        let bytes = u32::try_from(bytes).unwrap_or(u32::MAX);
        if self.events.capacity() == 0 || self.room.available_permits() < bytes as usize {
            self.full.get_or_insert_with(Instant::now);
        }
        // A queue that is full again and again gets no new time each time: a stream that is always read too
        // slowly would only grow older.
        let since = self.full.unwrap_or_else(Instant::now);
        let told = timeout_at(since + self.options.patience, async {
            let share = Arc::clone(&self.room).acquire_many_owned(bytes).await;
            let told = (self.connection, event, share.ok());
            self.events.send(told).await.map_err(|_| Dropped)
        });
        match told.await {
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
        self.full = None;
        // All of it was meant for an earlier connection, for nobody knows of this one yet.
        while self.outgoing.try_recv().is_ok() {}
        let end = match self.start(&mut stream, first, host).await {
            Ok(()) => self.listen(&mut stream).await,
            Err(end) => end,
        };
        // Best effort: the server may be gone.
        let _ = timeout(FAREWELL, SinkExt::close(&mut stream)).await;
        end
    }

    async fn start<S>(
        &mut self,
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
        self.tell(SocketEvent::Connected).await?;
        if self.missed {
            self.tell(SocketEvent::Resync).await?;
            self.missed = false;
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
            if let Ok(sent) = self.outgoing.try_recv()
                && let Err(end) = self.pass_on(stream, sent).await
            {
                return end;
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
    async fn came(&mut self, came: Option<Result<Message, Error>>) -> Result<(), End> {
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
        self.tell(SocketEvent::Message(frame)).await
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
