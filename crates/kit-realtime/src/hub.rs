//! Opening streams, and keeping each only as long as its member may hold it.

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::core::{Assembler, Member, READY, SCOPE_SWITCHED, frame};
use crate::line::Line;
use crate::registry::{Refused, Registry, Seat, spread};
use crate::send::CHANNEL;

/// How long the [`Gate`] may take to look at a member.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// How soon a stream is looked at again when it may have missed that it has to end.
const SOON: Duration = Duration::from_secs(2);
/// The shortest and the longest time a setting can ask for.
const PERIOD: [Duration; 2] = [Duration::from_millis(10), Duration::from_secs(24 * 60 * 60)];
/// When the browser connects again after a stream ended (sent as `retry:`), in seconds.
const CLIENT_RETRY: u64 = 5;

/// Why a [`Gate`] is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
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
    /// When it cannot be told, for example without the database, or not within ten seconds. No stream is opened then; one that
    /// is open stays, up to [`HubConfig::unchecked`].
    async fn member(&self, headers: &HeaderMap, visit: Visit) -> Result<Option<Member>, PortError>;
}

/// The settings of a [`Hub`]. Make one with [`HubConfig::new`] and change what should differ. Times below 10 milliseconds or
/// above a day count as these.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct HubConfig {
    /// The origins of the pages that may open streams, such as `https://app.example.com`. A request without an `Origin` is
    /// let in unless the browser says that another site sent it: browsers leave it out for pages of the same origin.
    pub origins: Vec<String>,
    /// The most streams one user may hold in one process. 20 by default.
    pub streams_per_user: usize,
    /// How often the [`Gate`] looks at the member of an open stream again. One minute by default.
    pub recheck: Duration,
    /// How many members are looked at again at the same time. 4 by default; it should leave the pool some connections.
    pub rechecks_at_once: usize,
    /// How long a stream stays open while the gate cannot tell. 10 minutes by default, and at least twice `recheck`.
    pub unchecked: Duration,
    /// The pause after which a comment is sent, so that proxies keep the connection. 25 seconds by default.
    pub heartbeat: Duration,
    /// How many events may wait for a client that reads slowly before they are dropped for one `resync`. 64 by default.
    pub queue: usize,
}

impl HubConfig {
    /// The defaults, for pages of these origins.
    pub fn new<O: Into<String>>(origins: impl IntoIterator<Item = O>) -> Self {
        HubConfig {
            origins: origins.into_iter().map(Into::into).collect(),
            streams_per_user: 20,
            recheck: Duration::from_secs(60),
            rechecks_at_once: 4,
            unchecked: Duration::from_secs(10 * 60),
            heartbeat: Duration::from_secs(25),
            queue: 64,
        }
    }

    /// Without the times that would have a stream turn without a pause, or that the clock cannot add up.
    fn within_reason(mut self) -> Self {
        let [least, most] = PERIOD;
        for time in [&mut self.recheck, &mut self.unchecked, &mut self.heartbeat] {
            *time = (*time).clamp(least, most);
        }
        self.unchecked = self.unchecked.max(self.recheck * 2);
        self
    }
}

/// For pages of the same origin only.
impl Default for HubConfig {
    fn default() -> Self {
        Self::new::<String>([])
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
    listening: AtomicBool,
}

/// Ends all streams when it is dropped.
struct ShutOnDrop(Arc<Registry>);

impl Drop for ShutOnDrop {
    fn drop(&mut self) {
        self.0.shut();
    }
}

impl Hub {
    /// A hub without streams. It hears nothing before [`Hub::listen`].
    pub fn new(gate: Arc<dyn Gate>, config: HubConfig) -> Self {
        let config = config.within_reason();
        // More permits than a semaphore can hold would panic.
        let turns = config.rechecks_at_once.clamp(1, Semaphore::MAX_PERMITS);
        let rechecks = Semaphore::new(turns);
        Hub {
            shared: Arc::new(Shared {
                gate,
                config,
                registry: Arc::new(Registry::new()),
                rechecks,
                listening: AtomicBool::new(false),
            }),
        }
    }

    /// Starts to hear what [`send`](crate::send) announces, in any process. When this returns, nothing sent from now on is
    /// missed. After a lost connection every client is told to read everything again. A hub does this once: another call is
    /// logged and does nothing.
    ///
    /// When `shutdown` completes, all streams end and no new one opens, so that the server can stop. A client that does not
    /// read keeps its connection all the same: let the server give up on those after some seconds.
    ///
    /// While the database does not answer, this waits for it. The hub goes on with it when the caller does not wait any longer.
    ///
    /// It opens one connection of its own beside the pool, for as long as it runs: count it in the connections the server
    /// allows.
    pub async fn listen<F>(&self, db: &Db, shutdown: F) -> tokio::task::JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if self.shared.listening.swap(true, Ordering::Relaxed) {
            tracing::error!("the hub of live streams listens already");
            return tokio::spawn(async {});
        }
        let registry = Arc::clone(&self.shared.registry);
        let db = db.clone();
        let (ready, listens) = oneshot::channel();
        let task = tokio::spawn(async move {
            // However this task ends: a stream must not stay open and hear nothing.
            let shut = ShutOnDrop(registry);
            let registry = &shut.0;
            let mut assembler = Assembler::default();
            let hear = async {
                let listener = Listener::connect(&db, CHANNEL).await;
                // Whoever called may have gone.
                let _ = ready.send(());
                let heard = listener.run(|heard| match heard {
                    Heard::Message(part) => {
                        if let Some(message) = assembler.push(part) {
                            registry.arrived(message);
                        }
                    }
                    Heard::Reconnected => registry.missed(),
                });
                heard.await;
            };
            tokio::select! {
                () = hear => {}
                () = shutdown => {}
            }
        });
        // An error when the shutdown came first.
        let _ = listens.await;
        task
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
        if !from_own_page(headers, &shared.config.origins) {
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
        let member = shared.gate.member(headers, Visit::Open);
        let member = tokio::time::timeout(CHECK_TIMEOUT, member).await;
        let member = member
            .unwrap_or_else(|_| Err(PortError("no answer in time".into())))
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
        let seat = Arc::new(seat);
        let watched = Arc::clone(&seat);
        let watching = tokio::spawn(async move {
            tokio::select! {
                farewell = watch.run() => watched.end(farewell),
                () = watched.line.ended() => {}
            }
        });
        let stream = Stream {
            seat,
            watching: watching.abort_handle(),
            heartbeat: shared.config.heartbeat,
        };
        Ok(respond(stream))
    }
}

/// Whether a page of one of these origins sent the request, or one of the same origin.
fn from_own_page(headers: &HeaderMap, origins: &[String]) -> bool {
    match headers.get(header::ORIGIN) {
        Some(origin) => origins.iter().any(|known| known == origin),
        // Browsers send no origin with a request for an image, for example, but say this. `none` is one that a person made.
        None => headers
            .get("sec-fetch-site")
            .is_none_or(|site| site == "same-origin" || site == "none"),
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
    seat: Arc<Seat>,
    /// Ends the stream when its member may not hold it any more.
    watching: AbortHandle,
    heartbeat: Duration,
}

impl Drop for Stream {
    fn drop(&mut self) {
        // The watch holds the place too, until its task is gone.
        self.seat.end(None);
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
        let soon = SOON.min(recheck / 10);
        let mut checked = Instant::now();
        let mut pause = Duration::ZERO;
        loop {
            if !self.doubtful {
                pause = recheck + spread(recheck / 10);
            }
            tokio::select! {
                // The registry lives as long as this stream, so the channel stays open.
                _ = self.doubts.changed() => {
                    self.doubtful = true;
                    tokio::time::sleep(spread(soon)).await;
                }
                () = tokio::time::sleep(pause) => {}
            }
            // The next look, unless this one removes the doubt.
            pause = soon + spread(soon);
            // Beyond this time not even waiting for its turn keeps the stream.
            let limit = checked + unchecked;
            match tokio::time::timeout_at(limit, self.look()).await.ok()? {
                Some(Some(now)) if now == self.member => {
                    checked = Instant::now();
                    self.doubtful = false;
                }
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
