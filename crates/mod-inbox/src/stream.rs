//! Realtime badge: `GET /notifications/stream` (SSE) and the Postgres `LISTEN/NOTIFY` fan-in
//! behind it.
//!
//! * Every inbox write announces itself with `pg_notify('inbox_changed', payload)`: `u:<user uuid>` for one
//!   user's personal notifications, `b` for a broadcast change (it may touch everyone's count).
//! * Jobs and staff announce inside their transaction ([`notify`], [`notify_users`]), so nothing is lost. What
//!   a user marks as read is announced after the commit ([`announce`]): Postgres lets the transactions
//!   that notify commit only one after another, each waiting for the disk.
//! * One listener task per process ([`Inbox::start_listener`]) turns notifications into
//!   [`Signal`]s and wakes the streams they concern: one user's, or all. Each SSE connection
//!   debounces, recomputes its count with the same query as `unread-count` and sends an event
//!   only when `(count, latest_at)` changed.
//! * The same task also wakes every stream when a scheduled broadcast starts or ends
//!   ([`boundary_loop`]): nothing is written at that moment, so nothing is announced.
//! * What a caller may see is fixed when the stream opens, so a stream ends after
//!   [`MAX_STREAM_AGE`]; the browser reconnects and is authorised again.
//! * The stream never carries message bodies: the client refetches the list.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::{
    extract::{FromRef, State},
    http::{HeaderName, HeaderValue, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use chrono::{DateTime, Utc};
use futures_util::stream::{self, Stream};
use kit_db::Uuid;
use kit_http::ApiError;
use sqlx::{PgConnection, postgres::PgListener};
use tokio::sync::{Semaphore, watch};

use crate::Inbox;
use crate::api::Viewer;
use crate::catalog::InboxCatalog;
use crate::model::{InboxStreamEvent, UnreadCount};
use kit_api::Caller;

/// The Postgres channel the inbox writes announce on.
const CHANNEL: &str = "inbox_changed";
/// The `type` of the one event kind the stream carries.
pub(crate) const UNREAD_EVENT: &str = "notifications.unread";
/// Concurrent streams one user may hold open on this server process; the next one answers 429.
pub(crate) const MAX_STREAMS_PER_USER: usize = 5;
/// After the first relevant signal, wait this long (collecting more) before recomputing.
const DEBOUNCE: Duration = Duration::from_millis(500);
/// Comment line sent while idle, so proxies and the CDN keep the connection open.
const KEEP_ALIVE: Duration = Duration::from_secs(25);
/// Reconnect delay the browser's `EventSource` uses (sent as `retry:`).
const CLIENT_RETRY: Duration = Duration::from_secs(5);
/// A stream ends after this long (plus up to [`SPREAD`]).
const MAX_STREAM_AGE: Duration = Duration::from_secs(20 * 60);
/// A signal for everyone spreads the recomputes of all streams over this long.
const SPREAD: Duration = Duration::from_secs(2);
/// The next broadcast start or end is looked up again at least this often, so a clock step or a
/// failed lookup delays a wake-up by no more than this.
const MAX_BOUNDARY_SLEEP: Duration = Duration::from_secs(5 * 60);
/// After this long without a notification the listener asks the server for a sign of life. A
/// connection that vanished without a word (failover, power loss, a firewall that forgets idle flows)
/// never reports an error to somebody who only reads.
const CHECK_AFTER: Duration = Duration::from_secs(60);
/// How long the server may take to answer that.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// Pause after a failed lookup.
const BOUNDARY_RETRY: Duration = Duration::from_secs(30);
/// Pause after a failed recount (plus up to [`SPREAD`]); doubled after each further failure, up to
/// [`RECOUNT_RETRY_MAX`].
const RECOUNT_RETRY: Duration = Duration::from_secs(1);
const RECOUNT_RETRY_MAX: Duration = Duration::from_secs(30);

/// What changed, as announced by a writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signal {
    /// One user's personal notifications.
    User(Uuid),
    /// Possibly everyone (a broadcast changed, or the listener lost its connection).
    All,
}

impl Signal {
    pub(crate) fn payload(self) -> String {
        match self {
            Signal::User(u) => format!("u:{u}"),
            Signal::All => "b".to_owned(),
        }
    }

    /// Unknown or malformed payloads count as `All`: a spurious recompute is harmless.
    pub(crate) fn parse(payload: &str) -> Signal {
        payload
            .strip_prefix("u:")
            .and_then(|u| Uuid::parse_str(u).ok())
            .map_or(Signal::All, Signal::User)
    }
}

/// Announces a change inside the writer's transaction (delivered on commit).
pub(crate) async fn notify(conn: &mut PgConnection, signal: Signal) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(CHANNEL)
        .bind(signal.payload())
        .execute(conn)
        .await?;
    Ok(())
}

/// Announces a change that is committed. On a task of its own: a client that leaves drops the handler of its
/// request, and the answer does not wait for a second connection. When this fails, or the process ends before
/// it, the other tabs of the user show the old count until the next change or their reconnect.
pub(crate) fn announce(pool: &sqlx::PgPool, signal: Signal) {
    let pool = pool.clone();
    tokio::spawn(async move {
        let sent = async { notify(&mut *pool.acquire().await?, signal).await };
        if let Err(e) = sent.await {
            tracing::warn!(error = %kit_db::Redacted(&e), "inbox change not announced");
        }
    });
}

/// One [`Signal::User`] per listed user, in one statement.
pub(crate) async fn notify_users(
    conn: &mut PgConnection,
    users: &[Uuid],
) -> Result<(), sqlx::Error> {
    if users.is_empty() {
        return Ok(());
    }
    sqlx::query("SELECT pg_notify($1, 'u:' || u::text) FROM unnest($2::uuid[]) AS u")
        .bind(CHANNEL)
        .bind(users)
        .execute(conn)
        .await?;
    Ok(())
}

/// The open streams of one user and what wakes them. A `watch` never overflows: signals that come
/// faster than a stream reads them merge into one.
struct UserStreams {
    open: usize,
    wake: watch::Sender<()>,
}

/// Per-process state of the stream: who is connected and how to wake them.
pub(crate) struct Hub {
    users: Mutex<HashMap<Uuid, UserStreams>>,
    /// Wakes every stream.
    all: watch::Sender<()>,
    /// `true` once the process is shutting down: every stream ends so graceful shutdown completes.
    closed: watch::Sender<bool>,
    /// Recounts at once. A signal for everyone would otherwise take every connection of the pool from the
    /// requests for as long as the recounts of all streams last.
    recounts: Semaphore,
    /// [`MAX_STREAM_AGE`], except in tests.
    max_age: Duration,
}

impl Hub {
    /// `connections`: the size of the pool the streams count with. They use a quarter of it.
    pub(crate) fn new(connections: u32) -> Hub {
        Hub {
            users: Mutex::new(HashMap::new()),
            all: watch::channel(()).0,
            closed: watch::channel(false).0,
            recounts: Semaphore::new(usize::try_from(connections / 4).unwrap_or(1).max(1)),
            max_age: MAX_STREAM_AGE,
        }
    }

    fn send(&self, signal: Signal) {
        match signal {
            Signal::All => {
                self.all.send_replace(());
            }
            Signal::User(u) => {
                let users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(s) = users.get(&u) {
                    s.wake.send_replace(());
                }
            }
        }
    }

    /// Reserves a stream slot for `user`; `None` when they already hold the maximum.
    fn acquire(self: &Arc<Self>, user: Uuid) -> Option<Slot> {
        let mut users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        let s = users.entry(user).or_insert_with(|| UserStreams {
            open: 0,
            wake: watch::channel(()).0,
        });
        if s.open >= MAX_STREAMS_PER_USER {
            return None;
        }
        s.open += 1;
        Some(Slot {
            wake: s.wake.subscribe(),
            hub: Arc::clone(self),
            user,
        })
    }

    #[cfg(test)]
    fn open_for(&self, user: Uuid) -> usize {
        let users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        users.get(&user).map_or(0, |s| s.open)
    }
}

/// A reserved stream slot, released when the connection (the response body) is dropped.
struct Slot {
    /// Wakes on this user's own signals.
    wake: watch::Receiver<()>,
    hub: Arc<Hub>,
    user: Uuid,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut users = self
            .hub
            .users
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(s) = users.get_mut(&self.user) {
            s.open = s.open.saturating_sub(1);
            if s.open == 0 {
                users.remove(&self.user);
            }
        }
    }
}

impl<C> Inbox<C> {
    /// Starts this process's `LISTEN inbox_changed` task and returns once the first `LISTEN` is
    /// registered (so a write made afterwards is seen). The task reconnects with backoff and
    /// treats every reconnect as "everything may have changed"; a connection that died silently is
    /// noticed after about a minute. It also wakes the streams when a
    /// scheduled broadcast starts or ends. When `shutdown` completes it stops and ends all open
    /// streams.
    ///
    /// It opens one connection of its own beside the pool, for as long as it runs: count it in the
    /// connections the server allows.
    ///
    /// Without it the stream still works but only sends its initial event.
    pub async fn start_listener<F>(&self, shutdown: F) -> tokio::task::JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let first = connect(self.db().pool()).await;
        if let Err(e) = &first {
            tracing::warn!(error = %kit_db::Redacted(e), "inbox listener could not connect; retrying");
        }
        let hub = Arc::clone(&self.hub);
        let pool = self.db().pool().clone();
        tokio::spawn(async move {
            tokio::select! {
                () = listen_loop(&pool, &hub, first.ok(), CHECK_AFTER, CHECK_TIMEOUT) => {}
                () = boundary_loop(&pool, &hub) => {}
                () = shutdown => {}
            }
            hub.closed.send_replace(true);
            tracing::info!("inbox listener stopped");
        })
    }
}

/// Not from the app's pool: sqlx cleans the connection of a dropped listener up before it gives the
/// place back, and on one that died silently that takes until the operating system gives up.
async fn connect(pool: &sqlx::PgPool) -> Result<PgListener, sqlx::Error> {
    let own = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with((*pool.connect_options()).clone());
    let mut l = PgListener::connect_with(&own).await?;
    // [`listen_loop`] replaces a lost connection itself. sqlx would do it inside the wait, where the
    // time limit can cut it off and nobody learns that notifications were lost.
    l.eager_reconnect(false);
    l.listen(CHANNEL).await?;
    Ok(l)
}

async fn listen_loop(
    pool: &sqlx::PgPool,
    hub: &Hub,
    mut current: Option<PgListener>,
    check_after: Duration,
    check_timeout: Duration,
) {
    let mut delay = Duration::from_secs(1);
    loop {
        let mut listener = match current.take() {
            Some(l) => l,
            None => match connect(pool).await {
                Ok(l) => {
                    tracing::info!("inbox listener reconnected");
                    // Notifications sent while we were away are lost.
                    hub.send(Signal::All);
                    l
                }
                Err(e) => {
                    tracing::warn!(error = %kit_db::Redacted(&e), "inbox listener reconnect failed");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(30));
                    continue;
                }
            },
        };
        delay = Duration::from_secs(1);
        loop {
            // Giving up the wait loses nothing: sqlx keeps what it has read of a message.
            let Ok(received) = tokio::time::timeout(check_after, listener.try_recv()).await else {
                let ping = sqlx::query("SELECT 1").execute(&mut listener);
                match tokio::time::timeout(check_timeout, ping).await {
                    Ok(Ok(_)) => continue,
                    _ => {
                        tracing::warn!("inbox listener got no answer; reconnecting");
                        break;
                    }
                }
            };
            match received {
                Ok(Some(n)) => hub.send(Signal::parse(n.payload())),
                Ok(None) => {
                    tracing::warn!("inbox listener lost its connection");
                    break;
                }
                Err(e) => {
                    tracing::warn!(error = %kit_db::Redacted(&e), "inbox listener lost its connection");
                    break;
                }
            }
        }
        tokio::time::sleep(delay).await;
    }
}

/// The database time, and the first start or end of an active broadcast after `since` (after now
/// when `None`).
async fn next_boundary(
    pool: &sqlx::PgPool,
    since: Option<DateTime<Utc>>,
) -> Result<(DateTime<Utc>, Option<DateTime<Utc>>), sqlx::Error> {
    sqlx::query_as(
        "SELECT now(), LEAST(
            (SELECT min(starts_at) FROM inbox.broadcasts
              WHERE active AND starts_at > COALESCE($1, now())),
            (SELECT min(ends_at) FROM inbox.broadcasts
              WHERE active AND ends_at IS NOT NULL AND ends_at > COALESCE($1, now())))",
    )
    .bind(since)
    .fetch_one(pool)
    .await
}

/// Wakes every stream each time a broadcast starts or ends by its schedule. Never returns.
async fn boundary_loop(pool: &sqlx::PgPool, hub: &Hub) {
    // A changed broadcast may move the next boundary; that signal, and this loop's own, ends the
    // sleep below.
    let mut all = hub.all.subscribe();
    // Database time up to which boundaries are announced, so none is lost between two lookups.
    let mut since = None;
    loop {
        let sleep = match next_boundary(pool, since).await {
            Ok((now, next)) => {
                since = Some(now);
                match next {
                    Some(at) if at <= now => {
                        hub.send(Signal::All);
                        Duration::ZERO
                    }
                    // One more millisecond: the timer must not end just before the boundary.
                    Some(at) => (at - now)
                        .to_std()
                        .unwrap_or_default()
                        .saturating_add(Duration::from_millis(1))
                        .min(MAX_BOUNDARY_SLEEP),
                    None => MAX_BOUNDARY_SLEEP,
                }
            }
            Err(e) => {
                tracing::warn!(error = %kit_db::Redacted(&e), "inbox broadcast schedule lookup failed");
                BOUNDARY_RETRY
            }
        };
        tokio::select! {
            // The hub outlives this loop, so the channel cannot be closed.
            _ = all.changed() => {}
            () = tokio::time::sleep(sleep) => {}
        }
    }
}

/// One connection's state.
struct Conn {
    pool: sqlx::PgPool,
    viewer: Viewer,
    all: watch::Receiver<()>,
    closed: watch::Receiver<bool>,
    last: Option<(i64, Option<DateTime<Utc>>)>,
    slot: Slot,
    /// When the stream ends, so the client reconnects and is authorised again.
    ends: tokio::time::Instant,
}

/// A fixed point within [`SPREAD`] for `user`. Ids end in random bits, so users spread evenly.
fn spread(user: Uuid) -> Duration {
    let n = u64::from(u32::from_be_bytes(
        user.as_u128().to_be_bytes()[12..]
            .try_into()
            .unwrap_or_default(),
    ));
    let span = u64::try_from(SPREAD.as_millis()).unwrap_or(1);
    Duration::from_millis(n % span)
}

impl Conn {
    /// The next event to send, or `None` when the stream ends (its age, or server shutdown).
    async fn next_event(&mut self) -> Option<Event> {
        // Set while the last recount failed.
        let mut retry: Option<Duration> = None;
        loop {
            if let Some(pause) = retry {
                self.pause(pause + spread(self.viewer.user)).await?;
            } else if self.last.is_some() {
                self.wait_for_change().await?;
            }
            let recount = async {
                // Never closed, so this always waits for its turn.
                let _turn = self.slot.hub.recounts.acquire().await;
                // Everything announced so far is covered by this count; anything announced after this point
                // triggers the next round.
                self.slot.wake.mark_unchanged();
                self.all.mark_unchanged();
                self.viewer.unread(&self.pool).await
            };
            // A database that does not answer must not hold the shutdown up.
            let counted = tokio::select! {
                counted = recount => counted,
                _ = self.closed.wait_for(|c| *c) => return None,
                () = tokio::time::sleep_until(self.ends) => return None,
            };
            let count = match counted {
                Ok(c) => c,
                Err(_) => {
                    // Already logged. Without a first value the client has nothing yet: end the
                    // stream so it retries. Later the signal is used up, so count again soon.
                    self.last.as_ref()?;
                    retry = Some(retry.map_or(RECOUNT_RETRY, |d| (d * 2).min(RECOUNT_RETRY_MAX)));
                    continue;
                }
            };
            retry = None;
            let key = (count.count, count.latest_at);
            if self.last == Some(key) {
                continue;
            }
            let first = self.last.is_none();
            self.last = Some(key);
            return Some(unread_event(count, first));
        }
    }

    /// Sleeps; `None` when the stream has to end before that.
    async fn pause(&mut self, pause: Duration) -> Option<()> {
        tokio::select! {
            () = tokio::time::sleep(pause) => Some(()),
            _ = self.closed.wait_for(|c| *c) => None,
            () = tokio::time::sleep_until(self.ends) => None,
        }
    }

    /// Waits for a signal that concerns this user, then debounces. `None` when the stream ends.
    async fn wait_for_change(&mut self) -> Option<()> {
        let everyone = tokio::select! {
            r = self.slot.wake.changed() => { r.ok()?; false }
            r = self.all.changed() => { r.ok()?; true }
            _ = self.closed.wait_for(|c| *c) => return None,
            () = tokio::time::sleep_until(self.ends) => return None,
        };
        let pause = if everyone {
            DEBOUNCE + spread(self.viewer.user)
        } else {
            DEBOUNCE
        };
        self.pause(pause).await
    }
}

fn unread_event(count: UnreadCount, first: bool) -> Event {
    let body = InboxStreamEvent::unread(count);
    let mut e = Event::default()
        .event(UNREAD_EVENT)
        .json_data(&body)
        .unwrap_or_else(|_| Event::default().comment("encode error"));
    if first {
        e = e.retry(CLIENT_RETRY);
    }
    e
}

fn events(conn: Conn) -> impl Stream<Item = Result<Event, Infallible>> {
    stream::unfold(conn, |mut c| async move {
        let ev = c.next_event().await?;
        Some((Ok(ev), c))
    })
}

pub(crate) async fn stream<S, C: InboxCatalog>(
    State(s): State<S>,
    caller: Caller,
) -> Result<Response, ApiError>
where
    Inbox<C>: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let inbox = Inbox::<C>::from_ref(&s);
    let viewer = Viewer::load(&inbox, &caller).await?;
    let slot = inbox.hub.acquire(viewer.user).ok_or_else(|| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many open notification streams",
        )
        .retry_after(CLIENT_RETRY.as_secs())
    })?;
    // Subscribe before the first count is read, so a change in between is not lost.
    let conn = Conn {
        all: inbox.hub.all.subscribe(),
        closed: inbox.hub.closed.subscribe(),
        pool: inbox.db().pool().clone(),
        ends: tokio::time::Instant::now() + inbox.hub.max_age + spread(viewer.user),
        viewer,
        last: None,
        slot,
    };
    let sse = Sse::new(events(conn)).keep_alive(KeepAlive::new().interval(KEEP_ALIVE).text("ping"));
    let mut resp = sse.into_response();
    // nginx must not buffer the stream (the proxy_buffering directive does the same per location).
    resp.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_round_trips() {
        let u = Uuid::from_u128(9);
        assert_eq!(Signal::parse(&Signal::User(u).payload()), Signal::User(u));
        assert_eq!(Signal::parse(&Signal::All.payload()), Signal::All);
        assert_eq!(Signal::parse("u:not-a-uuid"), Signal::All);
        assert_eq!(Signal::parse(""), Signal::All);
    }

    #[test]
    fn a_burst_for_other_users_wakes_nobody_else() {
        let hub = Arc::new(Hub::new(4));
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let slot = hub.acquire(a).expect("slot");
        let all = hub.all.subscribe();
        for n in 0..1_000 {
            hub.send(Signal::User(Uuid::from_u128(100 + n)));
        }
        hub.send(Signal::User(b));
        assert!(!slot.wake.has_changed().expect("open"));
        assert!(!all.has_changed().expect("open"));
        hub.send(Signal::User(a));
        assert!(slot.wake.has_changed().expect("open"));
        hub.send(Signal::All);
        assert!(all.has_changed().expect("open"));
    }

    #[test]
    fn users_spread_within_the_window() {
        let at: std::collections::BTreeSet<_> =
            (0..100).map(|_| spread(kit_db::new_id())).collect();
        assert!(at.len() > 50 && at.iter().all(|d| *d < SPREAD));
    }

    #[test]
    fn slots_are_capped_and_released() {
        let hub = Arc::new(Hub::new(4));
        let u = Uuid::from_u128(1);
        let slots: Vec<_> = (0..MAX_STREAMS_PER_USER)
            .map(|_| hub.acquire(u).expect("slot"))
            .collect();
        assert!(hub.acquire(u).is_none());
        assert!(hub.acquire(Uuid::from_u128(2)).is_some());
        drop(slots);
        assert_eq!(hub.open_for(u), 0);
        assert!(hub.acquire(u).is_some());
    }

    /// The first count of a stream waits like the others, so a wave of reconnects is held back too.
    #[tokio::test]
    async fn streams_count_only_as_many_at_once_as_they_may() {
        use http_body_util::BodyExt;

        let t = kit_db::testing::TestDb::new(&[&crate::MIGRATIONS]).await;
        let inbox = crate::toy::inbox(t.db().clone());
        let size = usize::try_from(t.db().pool().options().get_max_connections()).expect("size");
        assert_eq!(inbox.hub.recounts.available_permits(), (size / 4).max(1));
        let all = u32::try_from(inbox.hub.recounts.available_permits()).expect("permits");
        let busy = inbox.hub.recounts.acquire_many(all).await.expect("open");
        let mut body = open(&inbox, &[]).await;
        let early = tokio::time::timeout(Duration::from_millis(300), body.frame()).await;
        assert!(early.is_err(), "counted without its turn");
        drop(busy);
        let frame = tokio::time::timeout(Duration::from_secs(20), body.frame()).await;
        assert!(frame.expect("its turn").expect("event").is_ok());
        drop(body);
        t.cleanup().await;
    }

    async fn open(inbox: &Inbox<crate::toy::Toy>, permissions: &[&str]) -> axum::body::Body {
        use axum::extract::FromRequestParts;

        let principal = kit_api::Principal {
            // This id has a spread of one millisecond.
            user_id: Some(Uuid::from_u128(1).to_string()),
            permissions: permissions.iter().map(|p| (*p).to_owned()).collect(),
            ..Default::default()
        };
        let (mut parts, ()) = axum::http::Request::builder()
            .extension(principal)
            .body(())
            .expect("request")
            .into_parts();
        let caller = Caller::from_request_parts(&mut parts, &())
            .await
            .expect("caller");
        stream::<_, crate::toy::Toy>(State(inbox.clone()), caller)
            .await
            .expect("stream")
            .into_body()
    }

    /// What the caller may see is fixed when a stream opens; only its end makes a change of
    /// permissions count.
    #[tokio::test]
    async fn a_stream_expires_and_the_next_one_is_authorised_again() {
        use http_body_util::BodyExt;

        let t = kit_db::testing::TestDb::new(&[&crate::MIGRATIONS]).await;
        sqlx::query(
            "INSERT INTO inbox.broadcasts (id, audience, title, body, created_by)
             VALUES (gen_random_uuid(), 'vip', 'T', 'B', gen_random_uuid())",
        )
        .execute(t.db().pool())
        .await
        .expect("broadcast");
        let age = Duration::from_millis(700);
        let mut inbox = crate::toy::inbox(t.db().clone());
        inbox.hub = Arc::new(Hub {
            max_age: age,
            ..Hub::new(4)
        });
        for (permissions, count) in [(&["vip"][..], 1), (&[], 0)] {
            let opened = tokio::time::Instant::now();
            let body = open(&inbox, permissions).await;
            assert_eq!(inbox.hub.open_for(Uuid::from_u128(1)), 1);
            // Reads to the end of the stream: nobody shuts the hub down.
            let all = tokio::time::timeout(Duration::from_secs(20), body.collect())
                .await
                .expect("the stream ends by itself")
                .expect("body")
                .to_bytes();
            assert!(opened.elapsed() >= age);
            let text = String::from_utf8_lossy(&all);
            assert_eq!(text.matches("event:").count(), 1, "{text}");
            assert!(text.contains(&format!("\"count\":{count},")), "{text}");
            assert_eq!(inbox.hub.open_for(Uuid::from_u128(1)), 0, "slot released");
        }
        t.cleanup().await;
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Net {
        Up,
        /// The connections of this moment stay open and dead, for good.
        Silent,
        /// Open connections are cut, new ones wait.
        Held,
    }

    /// Forwards to Postgres.
    async fn proxy(host: String, port: u16) -> (u16, watch::Sender<Net>) {
        let front = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let own = front.local_addr().unwrap().port();
        let (net, seen) = watch::channel(Net::Up);
        tokio::spawn(async move {
            loop {
                let (mut client, _) = front.accept().await.unwrap();
                let (host, mut seen) = (host.clone(), seen.clone());
                tokio::spawn(async move {
                    seen.wait_for(|n| *n != Net::Held).await.unwrap();
                    let mut server = tokio::net::TcpStream::connect((host.as_str(), port))
                        .await
                        .unwrap();
                    let changed = async { *seen.wait_for(|n| *n != Net::Up).await.unwrap() };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                        now = changed => if now == Net::Silent {
                            std::future::pending::<()>().await;
                        }
                    }
                });
            }
        });
        (own, net)
    }

    #[tokio::test]
    async fn a_connection_that_died_silently_is_replaced() {
        let t = kit_db::testing::TestDb::new(&[]).await;
        let direct = (*t.db().pool().connect_options()).clone();
        let (port, net) = proxy(direct.get_host().to_owned(), direct.get_port()).await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(direct.host("127.0.0.1").port(port))
            .await
            .unwrap();
        let hub = Arc::new(Hub::new(4));
        let mut all = hub.all.subscribe();
        let task = {
            let (pool, hub) = (pool.clone(), Arc::clone(&hub));
            let first = connect(&pool).await.unwrap();
            let (after, answer) = (Duration::from_millis(200), Duration::from_millis(300));
            tokio::spawn(async move { listen_loop(&pool, &hub, Some(first), after, answer).await })
        };
        let wait = Duration::from_secs(10);
        // Quiet but alive: several checks pass and nobody is woken.
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(!all.has_changed().unwrap());
        let mut conn = t.db().pool().acquire().await.unwrap();
        notify(&mut conn, Signal::All).await.unwrap();
        tokio::time::timeout(wait, all.changed())
            .await
            .unwrap()
            .unwrap();

        net.send(Net::Silent).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        net.send(Net::Up).unwrap();
        // The reconnect counts as "everything may have changed", and the new connection listens.
        tokio::time::timeout(wait, all.changed())
            .await
            .unwrap()
            .unwrap();
        notify(&mut conn, Signal::All).await.unwrap();
        tokio::time::timeout(wait, all.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pool.size(), 1, "the listener takes nothing from the pool");
        assert_eq!(pool.num_idle(), 1);
        task.abort();
        drop(conn);
        t.cleanup().await;
    }

    /// The reconnect may take longer than the wait for a notification; it must still be announced.
    #[tokio::test]
    async fn a_slow_reconnect_is_announced() {
        let t = kit_db::testing::TestDb::new(&[]).await;
        let direct = (*t.db().pool().connect_options()).clone();
        let (port, net) = proxy(direct.get_host().to_owned(), direct.get_port()).await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(direct.host("127.0.0.1").port(port));
        let hub = Arc::new(Hub::new(4));
        let mut all = hub.all.subscribe();
        let first = connect(&pool).await.unwrap();
        let task = {
            let (pool, hub) = (pool.clone(), Arc::clone(&hub));
            let (after, answer) = (Duration::from_millis(300), Duration::from_secs(5));
            tokio::spawn(async move { listen_loop(&pool, &hub, Some(first), after, answer).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        net.send(Net::Held).unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!all.has_changed().unwrap(), "there is no connection yet");
        net.send(Net::Up).unwrap();
        tokio::time::timeout(Duration::from_secs(10), all.changed())
            .await
            .unwrap()
            .unwrap();
        task.abort();
        let _ = task.await;
        pool.close().await;
        t.cleanup().await;
    }
}
