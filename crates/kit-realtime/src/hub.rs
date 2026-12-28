//! Opening streams, and keeping each only as long as its member may hold it.

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use futures_util::{StreamExt, stream};
use kit_db::Db;
use kit_db::listen::{Heard, Listener};
use kit_http::ApiError;
use ports::PortError;
use serde_json::json;
use tokio::sync::{Semaphore, watch};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::core::{Assembler, Member, READY, SCOPE_SWITCHED, frame};
use crate::line::Line;
use crate::registry::{Refused, Registry, Seat, spread};
use crate::send::CHANNEL;

/// How long the [`Gate`] may take to look at a member again.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// When the browser connects again after a stream ended (sent as `retry:`), in seconds.
const CLIENT_RETRY: u64 = 5;

/// Why a [`Gate`] is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visit {
    /// A client opens a stream.
    Open,
    /// The stream is open and nobody did anything: this must not prolong the session, or a stolen one would live for as
    /// long as its stream.
    Recheck,
}

/// Says who a client is and what they may hear. The application implements it over its sessions and permissions.
#[async_trait]
pub trait Gate: Send + Sync {
    /// The member behind a request with these headers, or `None` when nobody is signed in.
    ///
    /// # Errors
    ///
    /// When it cannot be told, for example without the database. No stream is opened then; one that is open stays, up to
    /// [`HubConfig::unchecked`].
    async fn member(&self, headers: &HeaderMap, visit: Visit) -> Result<Option<Member>, PortError>;
}

/// The settings of a [`Hub`].
#[derive(Debug, Clone)]
pub struct HubConfig {
    /// The origins of the pages that may open streams, such as `https://app.example.com`. A request without an `Origin` is
    /// let in: browsers leave it out for pages of the same origin, and the session decides anyway. None by default.
    pub origins: Vec<String>,
    /// The most streams one user may hold in one process. 20 by default.
    pub streams_per_user: usize,
    /// How often the [`Gate`] looks at the member of an open stream again. One minute by default.
    pub recheck: Duration,
    /// How many members are looked at again at the same time. 4 by default; it should leave the pool some connections.
    pub rechecks_at_once: usize,
    /// How long a stream stays open while the gate cannot tell. 10 minutes by default.
    pub unchecked: Duration,
    /// The pause after which a comment is sent, so that proxies keep the connection. 25 seconds by default.
    pub heartbeat: Duration,
    /// How many events may wait for a client that reads slowly before they are dropped for one `resync`. 64 by default.
    pub queue: usize,
}

impl Default for HubConfig {
    fn default() -> Self {
        HubConfig {
            origins: Vec::new(),
            streams_per_user: 20,
            recheck: Duration::from_secs(60),
            rechecks_at_once: 4,
            unchecked: Duration::from_secs(10 * 60),
            heartbeat: Duration::from_secs(25),
            queue: 64,
        }
    }
}

/// The open streams of this process. Clones share them.
#[derive(Clone)]
pub struct Hub {
    shared: Arc<Shared>,
}

struct Shared {
    gate: Arc<dyn Gate>,
    config: HubConfig,
    registry: Arc<Registry>,
    rechecks: Semaphore,
}

impl Hub {
    /// A hub without streams. It hears nothing before [`Hub::listen`].
    pub fn new(gate: Arc<dyn Gate>, config: HubConfig) -> Self {
        let rechecks = Semaphore::new(config.rechecks_at_once.max(1));
        Hub {
            shared: Arc::new(Shared {
                gate,
                config,
                registry: Arc::new(Registry::new()),
                rechecks,
            }),
        }
    }

    /// Starts to hear what [`send`](crate::send) announces, in any process; once per process. When this returns, nothing
    /// sent from now on is missed. After a lost connection every client is told to read everything again.
    ///
    /// When `shutdown` completes, all streams end and no new one opens, so that the server can stop.
    ///
    /// It opens one connection of its own beside the pool, for as long as it runs: count it in the connections the server
    /// allows.
    pub async fn listen<F>(&self, db: &Db, shutdown: F) -> tokio::task::JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let listener = Listener::connect(db, CHANNEL).await;
        let registry = Arc::clone(&self.shared.registry);
        tokio::spawn(async move {
            let mut assembler = Assembler::default();
            let hear = listener.run(|heard| match heard {
                Heard::Message(part) => {
                    if let Some(message) = assembler.push(part) {
                        registry.arrived(message);
                    }
                }
                Heard::Reconnected => registry.missed(),
            });
            tokio::select! {
                () = hear => {}
                () = shutdown => {}
            }
            registry.shut();
        })
    }

    /// How many streams are open in this process, for a gauge.
    pub fn open_streams(&self) -> usize {
        self.shared.registry.open()
    }

    /// Answers a request with a stream of events. Its rooms are the ones the [`Gate`] gives the member; the client has no
    /// say in it.
    ///
    /// # Errors
    ///
    /// - 403 `permission_denied` for a page of another origin.
    /// - 401 `not_authenticated` when nobody is signed in.
    /// - 429 `rate_limited` when the user holds the most streams already.
    /// - 503 `internal_error` while the process ends.
    /// - 500 `internal_error` when the gate cannot tell who it is.
    pub async fn open(&self, headers: &HeaderMap) -> Result<Response, ApiError> {
        let shared = &self.shared;
        if let Some(origin) = headers.get(header::ORIGIN)
            && !shared.config.origins.iter().any(|known| known == origin)
        {
            let text = "This page may not open a stream";
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "permission_denied",
                text,
            ));
        }
        // Both before the gate looks: what is taken away while it does must count.
        let doubts = shared.registry.doubts();
        let closings = shared.registry.closings();
        let member = shared.gate.member(headers, Visit::Open).await;
        let member = member
            .map_err(|e| ApiError::logged("live stream", e))?
            .ok_or_else(|| {
                let text = "Sign in required";
                ApiError::new(StatusCode::UNAUTHORIZED, "not_authenticated", text)
            })?;
        let ready = frame(READY, &json!({"scope": member.scope}).to_string());
        let first = Bytes::from(format!("retry: {}\n{ready}", CLIENT_RETRY * 1000));
        let line = Line::new(first, shared.config.queue);
        let seat = shared
            .registry
            .join(&member, line, shared.config.streams_per_user)
            .map_err(|refused| {
                let (status, code, text) = match refused {
                    Refused::TooMany => (
                        StatusCode::TOO_MANY_REQUESTS,
                        "rate_limited",
                        "Too many open streams",
                    ),
                    Refused::Shut => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "internal_error",
                        "The server is stopping",
                    ),
                };
                ApiError::new(status, code, text).retry_after(CLIENT_RETRY)
            })?;
        // Somebody's streams were told to end in between. If it was this one, the order came before it joined.
        let doubtful = closings != shared.registry.closings();
        let watch = Watch {
            shared: Arc::clone(shared),
            headers: headers.clone(),
            member,
            doubts,
            doubtful,
        };
        // On a task of its own: a client that does not read must neither keep the stream nor hold up the others' turns.
        let line = Arc::clone(&seat.line);
        let watching = tokio::spawn(async move {
            let farewell = watch.run().await;
            line.close(farewell);
        });
        let stream = Stream {
            seat,
            watching: watching.abort_handle(),
            heartbeat: shared.config.heartbeat,
        };
        Ok(respond(stream))
    }
}

fn respond(stream: Stream) -> Response {
    let body = stream::unfold(stream, |stream| async move {
        let frame = stream.next().await?;
        Some((Ok::<_, Infallible>(frame), stream))
    })
    // A layer around the body may ask once more after the end.
    .fuse();
    let mut response = Response::new(Body::from_stream(body));
    let headers = response.headers_mut();
    for (name, value) in [
        ("content-type", "text/event-stream"),
        ("cache-control", "no-cache"),
        // nginx must not collect the stream.
        ("x-accel-buffering", "no"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// One open stream.
struct Stream {
    seat: Seat,
    /// Ends the stream when its member may not hold it any more.
    watching: AbortHandle,
    heartbeat: Duration,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.watching.abort();
    }
}

impl Stream {
    async fn next(&self) -> Option<Bytes> {
        tokio::select! {
            frame = self.seat.line.next() => frame,
            () = tokio::time::sleep(self.heartbeat) => Some(Bytes::from_static(b": ping\n\n")),
        }
    }
}

/// Looks at the member of a stream again and again.
struct Watch {
    shared: Arc<Shared>,
    headers: HeaderMap,
    member: Member,
    doubts: watch::Receiver<()>,
    /// Look at once.
    doubtful: bool,
}

impl Watch {
    /// Completes when the stream has to end, with the last thing to say.
    async fn run(mut self) -> Option<Bytes> {
        let config = &self.shared.config;
        let (recheck, unchecked) = (config.recheck, config.unchecked);
        let mut checked = Instant::now();
        loop {
            if !std::mem::take(&mut self.doubtful) {
                tokio::select! {
                    // The registry lives as long as this stream, so the channel stays open.
                    _ = self.doubts.changed() => tokio::time::sleep(spread(recheck / 10)).await,
                    () = tokio::time::sleep(recheck + spread(recheck / 10)) => {}
                }
            }
            // Beyond this time not even waiting for its turn keeps the stream.
            let limit = checked + unchecked.max(recheck * 2);
            match tokio::time::timeout_at(limit, self.look()).await.ok()? {
                Some(Some(now)) if now == self.member => checked = Instant::now(),
                Some(Some(now)) => return self.switched(&now),
                Some(None) => return None,
                // A gate that fails at once never meets the timeout.
                None if Instant::now() >= limit => return None,
                None => {}
            }
        }
    }

    /// Who the member is now; the outer `None` when it cannot be told.
    async fn look(&self) -> Option<Option<Member>> {
        // Never closed, so this always waits for its turn.
        let _turn = self.shared.rechecks.acquire().await;
        let asked = self.shared.gate.member(&self.headers, Visit::Recheck);
        match tokio::time::timeout(CHECK_TIMEOUT, asked).await {
            Ok(Ok(member)) => Some(member),
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "member of a live stream not checked");
                None
            }
            Err(_) => {
                tracing::warn!("member of a live stream not checked in time");
                None
            }
        }
    }

    /// Other rooms: the stream ends and the client opens one with the new rooms. It is told of another scope, since what it
    /// shows is of the old one.
    fn switched(&self, now: &Member) -> Option<Bytes> {
        let other = now.user == self.member.user && now.scope != self.member.scope;
        other.then(|| {
            let data = json!({"scope": now.scope}).to_string();
            Bytes::from(frame(SCOPE_SWITCHED, &data))
        })
    }
}
