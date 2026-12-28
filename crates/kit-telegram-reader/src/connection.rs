//! The connections of one account, which are made anew when they stop answering.

use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use grammers_client::{
    Client, SenderPool,
    sender::{AutoSleep, ConnectionParams},
    session::{storages::MemorySession, updates::UpdatesLike},
};
use tokio::{sync::mpsc, task::AbortHandle, time::timeout};
use tracing::info;

use crate::reader::{ReaderConfig, ReaderError};

/// Pushes that wait for the feed. What does not fit is found in the history.
const PUSHES: NonZeroUsize = NonZeroUsize::new(1_000).unwrap();

pub(crate) type Pushes = Arc<tokio::sync::Mutex<mpsc::Receiver<UpdatesLike>>>;

/// One set of connections.
#[derive(Clone)]
pub(crate) struct Pool {
    pub(crate) client: Client,
    pub(crate) pushes: Pushes,
    /// Which one it is, counted from the first.
    pub(crate) number: u64,
    task: AbortHandle,
}

/// The library notices neither a server that stopped answering nor an answer that never comes while it
/// connects. So whoever waited too long throws the whole pool away with [`Connection::renew`].
pub(crate) struct Connection {
    pub(crate) config: ReaderConfig,
    pub(crate) session: Arc<MemorySession>,
    pool: Mutex<Pool>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.lock().task.abort();
    }
}

fn pool(config: &ReaderConfig, session: &Arc<MemorySession>, number: u64) -> Pool {
    let params = ConnectionParams {
        device_model: config.device.clone(),
        app_version: config.version.clone(),
        system_version: std::env::consts::OS.to_owned(),
        lang_code: "en".to_owned(),
        system_lang_code: "en".to_owned(),
        updates_channel_capacity: PUSHES,
        // One more try on a connection that was closed in the meantime. Waits that Telegram asks for go
        // to the caller.
        retry_policy: Box::new(AutoSleep {
            threshold: Duration::ZERO,
            ..AutoSleep::default()
        }),
        ..ConnectionParams::default()
    };
    let SenderPool {
        runner,
        handle,
        updates,
    } = SenderPool::with_configuration(Arc::clone(session), config.api_id, params);
    Pool {
        client: Client::new(handle),
        pushes: Arc::new(tokio::sync::Mutex::new(updates)),
        number,
        task: tokio::spawn(runner.run()).abort_handle(),
    }
}

impl Connection {
    pub(crate) fn new(config: ReaderConfig, session: MemorySession) -> Self {
        let session = Arc::new(session);
        Self {
            pool: Mutex::new(pool(&config, &session, 0)),
            config,
            session,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pool> {
        self.pool.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The pool to use now.
    pub(crate) fn pool(&self) -> Pool {
        let mut current = self.lock();
        // The library panics on some answers it does not expect.
        if current.task.is_finished() {
            self.replace(&mut current);
        }
        current.clone()
    }

    /// Replaces the pool with this number, unless somebody else did already. Calls on it fail.
    pub(crate) fn renew(&self, number: u64) {
        let mut current = self.lock();
        if current.number == number {
            self.replace(&mut current);
        }
    }

    fn replace(&self, current: &mut Pool) {
        info!("a connection to Telegram is made anew");
        current.task.abort();
        *current = pool(&self.config, &self.session, current.number + 1);
    }

    /// Makes a call, to its end even when the caller stops waiting, so a sign-in is never left half done.
    /// A panic of the library is an error.
    pub(crate) async fn call<T, F>(
        self: &Arc<Self>,
        longest: Duration,
        call: impl FnOnce(Client) -> F,
    ) -> Result<T, ReaderError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, ReaderError>> + Send + 'static,
    {
        let Pool { client, number, .. } = self.pool();
        let call = call(client);
        let connection = Arc::clone(self);
        let task = tokio::spawn(async move {
            timeout(longest, call).await.unwrap_or_else(|_| {
                connection.renew(number);
                Err(ReaderError::Connection)
            })
        });
        task.await.map_err(|_| ReaderError::Unexpected)?
    }
}
