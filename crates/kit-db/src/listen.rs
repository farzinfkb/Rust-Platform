//! `LISTEN` for as long as a process runs: a connection of its own, replaced when it is lost.
//!
//! Postgres keeps no notification for somebody who is not connected. Whoever listens therefore learns two things:
//! what was announced, and that something may have been missed ([`Heard::Reconnected`]).

use std::time::Duration;

use sqlx::postgres::{PgListener, PgPoolOptions};

use crate::{Db, Redacted};

/// After this long without a notification the listener asks the server for a sign of life. A connection that vanished
/// without a word (failover, power loss, a firewall that forgets idle flows) never reports an error to somebody who only
/// reads.
const CHECK_AFTER: Duration = Duration::from_secs(60);
/// How long the server may take to answer that.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// Pause before a new connection; doubled after each further failure, up to [`RETRY_MAX`].
const RETRY: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// What a [`Listener`] passes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heard<'a> {
    /// The payload of one notification.
    Message(&'a str),
    /// The listener is connected again (or for the first time, if it was not at the start). What was announced meanwhile
    /// is lost.
    Reconnected,
}

/// Listens on one channel.
///
/// It opens one connection beside the pool for as long as it runs: count it in the connections the server allows.
///
/// ```no_run
/// use kit_db::listen::{Heard, Listener};
///
/// # async fn f(db: kit_db::Db) {
/// let listener = Listener::connect(&db, "orders_changed").await;
/// tokio::spawn(listener.run(|heard| match heard {
///     Heard::Message(order) => println!("{order} changed"),
///     Heard::Reconnected => println!("any order may have changed"),
/// }));
/// # }
/// ```
#[derive(Debug)]
pub struct Listener {
    pool: sqlx::PgPool,
    channel: &'static str,
    first: Option<PgListener>,
    check_after: Duration,
    check_timeout: Duration,
}

impl Listener {
    /// Starts to listen. When this returns, everything announced from now on is heard by [`Listener::run`], unless the
    /// database could not be reached: then `run` keeps trying, and says [`Heard::Reconnected`] once it is there.
    pub async fn connect(db: &Db, channel: &'static str) -> Self {
        let pool = db.pool().clone();
        let first = match connect(&pool, channel).await {
            Ok(listener) => Some(listener),
            Err(e) => {
                tracing::warn!(channel, error = %Redacted(&e), "listener could not connect; retrying");
                None
            }
        };
        Listener {
            pool,
            channel,
            first,
            check_after: CHECK_AFTER,
            check_timeout: CHECK_TIMEOUT,
        }
    }

    /// Passes on what is announced, one after another and in order. Never returns; dropping the future closes the
    /// connection. `heard` must not block: the next notification waits for it.
    ///
    /// A connection that died silently is noticed after about a minute.
    pub async fn run(mut self, mut heard: impl FnMut(Heard<'_>)) {
        let mut delay = RETRY;
        loop {
            let listener = match self.first.take() {
                Some(listener) => listener,
                None => match connect(&self.pool, self.channel).await {
                    Ok(listener) => {
                        tracing::info!(channel = self.channel, "listener reconnected");
                        heard(Heard::Reconnected);
                        listener
                    }
                    Err(e) => {
                        tracing::warn!(channel = self.channel, error = %Redacted(&e), "listener could not reconnect");
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(RETRY_MAX);
                        continue;
                    }
                },
            };
            delay = RETRY;
            self.until_lost(listener, &mut heard).await;
            tokio::time::sleep(delay).await;
        }
    }

    async fn until_lost(&self, mut listener: PgListener, heard: &mut impl FnMut(Heard<'_>)) {
        let channel = self.channel;
        loop {
            // Giving up the wait loses nothing: sqlx keeps what it has read of a message.
            match tokio::time::timeout(self.check_after, listener.try_recv()).await {
                Ok(Ok(Some(n))) => heard(Heard::Message(n.payload())),
                Ok(Ok(None)) => {
                    tracing::warn!(channel, "listener lost its connection");
                    return;
                }
                Ok(Err(e)) => {
                    tracing::warn!(channel, error = %Redacted(&e), "listener lost its connection");
                    return;
                }
                Err(_) => {
                    let ping = sqlx::query("SELECT 1").execute(&mut listener);
                    let answer = tokio::time::timeout(self.check_timeout, ping).await;
                    if !matches!(answer, Ok(Ok(_))) {
                        tracing::warn!(channel, "listener got no answer; reconnecting");
                        return;
                    }
                }
            }
        }
    }
}

/// Not from the app's pool: sqlx cleans the connection of a dropped listener up before it gives the
/// place back, and on one that died silently that takes until the operating system gives up.
async fn connect(pool: &sqlx::PgPool, channel: &str) -> Result<PgListener, sqlx::Error> {
    let own = PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with((*pool.connect_options()).clone());
    let mut listener = PgListener::connect_with(&own).await?;
    // [`Listener::run`] replaces a lost connection itself. sqlx would do it inside the wait, where the
    // time limit can cut it off and nobody learns that notifications were lost.
    listener.eager_reconnect(false);
    listener.listen(channel).await?;
    Ok(listener)
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use tokio::sync::{mpsc, watch};

    use super::*;
    use crate::testing::TestDb;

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

    /// A listener behind the proxy, and what it hears.
    async fn listening(
        db: Db,
        after: Duration,
        answer: Duration,
    ) -> (mpsc::UnboundedReceiver<String>, tokio::task::JoinHandle<()>) {
        let mut listener = Listener::connect(&db, "news").await;
        (listener.check_after, listener.check_timeout) = (after, answer);
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(listener.run(move |heard| {
            let text = match heard {
                Heard::Message(payload) => payload.to_owned(),
                Heard::Reconnected => "reconnected".to_owned(),
            };
            let _ = tx.send(text);
        }));
        (rx, task)
    }

    async fn next(rx: &mut mpsc::UnboundedReceiver<String>) -> String {
        let heard = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
        heard.unwrap().unwrap()
    }

    async fn announce(t: &TestDb, payload: &str) {
        sqlx::query("SELECT pg_notify('news', $1)")
            .bind(payload)
            .execute(t.db().pool())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_connection_that_died_silently_is_replaced() {
        let t = TestDb::new(&[]).await;
        let direct = (*t.db().pool().connect_options()).clone();
        let (port, net) = proxy(direct.get_host().to_owned(), direct.get_port()).await;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(direct.host("127.0.0.1").port(port))
            .await
            .unwrap();
        let (after, answer) = (Duration::from_millis(200), Duration::from_millis(300));
        let (mut heard, task) = listening(Db::from_pool(pool.clone()), after, answer).await;
        // Quiet but alive: several checks pass and nothing is said.
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(heard.try_recv().is_err());
        announce(&t, "one").await;
        assert_eq!(next(&mut heard).await, "one");

        net.send(Net::Silent).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        net.send(Net::Up).unwrap();
        assert_eq!(next(&mut heard).await, "reconnected");
        announce(&t, "two").await;
        assert_eq!(next(&mut heard).await, "two");
        assert_eq!(pool.size(), 1, "the listener takes nothing from the pool");
        assert_eq!(pool.num_idle(), 1);
        task.abort();
        t.cleanup().await;
    }

    /// The reconnect may take longer than the wait for a notification; it must still be said.
    #[tokio::test]
    async fn a_slow_reconnect_is_said() {
        let t = TestDb::new(&[]).await;
        let direct = (*t.db().pool().connect_options()).clone();
        let (port, net) = proxy(direct.get_host().to_owned(), direct.get_port()).await;
        let pool = PgPoolOptions::new().connect_lazy_with(direct.host("127.0.0.1").port(port));
        let (after, answer) = (Duration::from_millis(300), Duration::from_secs(5));
        let (mut heard, task) = listening(Db::from_pool(pool.clone()), after, answer).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        net.send(Net::Held).unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(heard.try_recv().is_err(), "there is no connection yet");
        net.send(Net::Up).unwrap();
        assert_eq!(next(&mut heard).await, "reconnected");
        task.abort();
        let _ = task.await;
        pool.close().await;
        t.cleanup().await;
    }

    #[tokio::test]
    async fn a_database_that_is_away_at_the_start_is_found_later() {
        let t = TestDb::new(&[]).await;
        let direct = (*t.db().pool().connect_options()).clone();
        let away = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = away.local_addr().unwrap().port();
        drop(away);
        let pool = PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(1))
            .connect_lazy_with(direct.clone().host("127.0.0.1").port(port));
        let wait = Duration::from_secs(5);
        let (mut heard, task) = listening(Db::from_pool(pool), wait, wait).await;
        let front = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        let (host, real) = (direct.get_host().to_owned(), direct.get_port());
        let forward = tokio::spawn(async move {
            let (mut client, _) = front.accept().await.unwrap();
            let server = tokio::net::TcpStream::connect((host.as_str(), real)).await;
            let _ = tokio::io::copy_bidirectional(&mut client, &mut server.unwrap()).await;
        });
        assert_eq!(next(&mut heard).await, "reconnected");
        announce(&t, "one").await;
        assert_eq!(next(&mut heard).await, "one");
        task.abort();
        forward.abort();
        t.cleanup().await;
    }
}
