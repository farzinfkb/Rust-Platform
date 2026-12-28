use std::{
    collections::VecDeque,
    fmt,
    num::NonZeroUsize,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use grammers_client::{
    Client, InvocationError, SenderPool, SignInError,
    client::{LoginToken, PasswordToken},
    peer::Peer,
    sender::{AutoSleep, ConnectionParams},
    session::{Session, storages::MemorySession, updates::UpdatesLike},
    tl,
};
use kit_egress::Secret;
use tokio::{
    sync::{OwnedMutexGuard, mpsc},
    task::AbortHandle,
    time::timeout,
};

use crate::{
    SavedSession,
    core::{Channel, Entry, Position, WINDOW},
    feed::{self, Feed, FeedOptions, Pushed, Source, SourceError},
    wire,
};

/// Longest wait for one call.
const CALL: Duration = Duration::from_secs(30);
/// Longest wait for a list of channels, which takes several calls.
const LIST: Duration = Duration::from_secs(120);
/// Chats of the account that are looked through for channels.
const CHATS: usize = 1_000;
/// Pushes that wait for the feed. What does not fit is found in the history.
const PUSHES: NonZeroUsize = NonZeroUsize::new(1_000).unwrap();

/// What an application needs to connect. `Debug` shows no secret.
#[derive(Debug, Clone)]
pub struct ReaderConfig {
    api_id: i32,
    api_hash: Secret,
    device: String,
    version: String,
}

impl ReaderConfig {
    /// `api_id` and `api_hash` belong to the application and come from `my.telegram.org`. `device` and
    /// `version` are what the owner of the account sees in the list of devices.
    pub fn new(
        api_id: i32,
        api_hash: Secret,
        device: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        Self {
            api_id,
            api_hash,
            device: device.into(),
            version: version.into(),
        }
    }
}

/// Why a call failed. No text holds a phone number, a code or a key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ReaderError {
    /// Telegram did not accept the phone number.
    #[error("the phone number is not valid")]
    InvalidPhone,
    /// There is no account with this number. It has to be made in an app of Telegram.
    #[error("the number has no account")]
    NoAccount,
    /// The code is wrong. It can be tried again.
    #[error("the code is wrong")]
    WrongCode,
    /// The code is too old. Start again.
    #[error("the code has expired")]
    ExpiredCode,
    /// The password is wrong. It can be tried again.
    #[error("the password is wrong")]
    WrongPassword,
    /// The account is not signed in, or not any more.
    #[error("the account is signed out")]
    SignedOut,
    /// There is no such channel, or the account cannot read it.
    #[error("no such channel")]
    NoChannel,
    /// Too many requests. Try again after this time.
    #[error("too many requests, wait {} seconds", .0.as_secs())]
    RateLimited(Duration),
    /// No connection, or no answer in time.
    #[error("Telegram cannot be reached")]
    Connection,
    /// Telegram refused with this error of its own, such as `API_ID_INVALID`.
    #[error("Telegram refused: {0}")]
    Refused(String),
    /// Telegram answered with something that is not understood.
    #[error("Telegram gave an unexpected answer")]
    Unexpected,
}

impl From<InvocationError> for ReaderError {
    fn from(error: InvocationError) -> Self {
        if wire::signed_out(&error) {
            return Self::SignedOut;
        }
        if let Some(wait) = wire::rate_limit(&error) {
            return Self::RateLimited(wait);
        }
        if wire::unavailable(&error) {
            return Self::NoChannel;
        }
        match error {
            InvocationError::Rpc(e) if e.is("PHONE_NUMBER_*") => Self::InvalidPhone,
            InvocationError::Rpc(e) if e.is("PHONE_CODE_EXPIRED") => Self::ExpiredCode,
            InvocationError::Rpc(e) if e.is("PHONE_CODE_*") => Self::WrongCode,
            InvocationError::Rpc(e) if e.is("PASSWORD_HASH_INVALID") => Self::WrongPassword,
            InvocationError::Rpc(e) => Self::Refused(e.name),
            InvocationError::Deserialize(_) => Self::Unexpected,
            _ => Self::Connection,
        }
    }
}

struct Inner {
    client: Client,
    session: Arc<MemorySession>,
    api_hash: Secret,
    /// The task that holds the connections.
    connection: AbortHandle,
    pushes: Arc<tokio::sync::Mutex<mpsc::Receiver<UpdatesLike>>>,
    /// The task of the current feed.
    feed: Mutex<Option<AbortHandle>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.connection.abort();
    }
}

/// The connection of one account. It connects with the first call and again whenever it has to. Clones
/// share it, and it closes with the last of them and the [`Feed`].
///
/// Use one for an account: the same session in two places at once is signed out by Telegram.
///
/// ```no_run
/// # async fn demo(key: kit_crypto::Key, sealed: Vec<u8>) -> Result<(), Box<dyn std::error::Error>> {
/// use kit_egress::Secret;
/// use kit_telegram_reader::{ChannelFeed, FeedEvent, FeedOptions, Reader, ReaderConfig, SavedSession};
///
/// let config = ReaderConfig::new(12345, Secret::new("api hash"), "Server", "1.0");
/// let saved = SavedSession::open(&key, b"account 1", &sealed)?;
/// let reader = Reader::new(config, Some(&saved));
/// let channel = reader.find("telegram").await?;
/// let mut feed = reader.watch(vec![(channel, None)], FeedOptions::default());
/// loop {
///     match feed.next().await? {
///         FeedEvent::Post { post, position } => println!("{} {position:?}", post.message_id),
///         _ => {}
///     }
/// }
/// # }
/// ```
#[derive(Clone)]
pub struct Reader {
    inner: Arc<Inner>,
}

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reader").finish_non_exhaustive()
    }
}

/// Runs `call` to its end even when the caller stops waiting, so a sign-in is never left half done. The
/// library panics on some answers it does not expect; here that is an error.
async fn run<T: Send + 'static>(
    longest: Duration,
    call: impl Future<Output = Result<T, ReaderError>> + Send + 'static,
) -> Result<T, ReaderError> {
    tokio::spawn(timeout(longest, call))
        .await
        .map_err(|_| ReaderError::Unexpected)?
        .map_err(|_| ReaderError::Connection)?
}

impl Reader {
    /// A reader for the account of `session`, or for one that signs in with [`Reader::start_sign_in`].
    /// Nothing is sent yet.
    ///
    /// # Panics
    ///
    /// Outside of a Tokio runtime.
    pub fn new(config: ReaderConfig, session: Option<&SavedSession>) -> Self {
        let session = Arc::new(session.map(SavedSession::restore).unwrap_or_default());
        let params = ConnectionParams {
            device_model: config.device,
            app_version: config.version,
            system_version: std::env::consts::OS.to_owned(),
            lang_code: "en".to_owned(),
            system_lang_code: "en".to_owned(),
            updates_channel_capacity: PUSHES,
            // One more try on a connection that was closed in the meantime. Waits that Telegram asks for
            // go to the caller.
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
        } = SenderPool::with_configuration(Arc::clone(&session), config.api_id, params);
        Self {
            inner: Arc::new(Inner {
                client: Client::new(handle),
                session,
                api_hash: config.api_hash,
                connection: tokio::spawn(runner.run()).abort_handle(),
                pushes: Arc::new(tokio::sync::Mutex::new(updates)),
                feed: Mutex::default(),
            }),
        }
    }

    /// Whether the account is signed in.
    ///
    /// # Errors
    ///
    /// [`ReaderError`] when Telegram does not say.
    pub async fn signed_in(&self) -> Result<bool, ReaderError> {
        let client = self.inner.client.clone();
        run(CALL, async move { Ok(client.is_authorized().await?) }).await
    }

    /// Sends a code to the devices of the account with this number, in the international form.
    ///
    /// # Errors
    ///
    /// [`ReaderError::InvalidPhone`], [`ReaderError::RateLimited`] after a few codes, and the general
    /// ones.
    pub async fn start_sign_in(&self, phone: &Secret) -> Result<SignIn, ReaderError> {
        let inner = Arc::clone(&self.inner);
        let phone = phone.clone();
        let token = run(CALL, async move {
            let hash = inner.api_hash.expose();
            Ok(inner
                .client
                .request_login_code(phone.expose(), hash)
                .await?)
        })
        .await?;
        Ok(SignIn {
            reader: self.clone(),
            token: Arc::new(token),
        })
    }

    /// Ends the session at Telegram. A stored [`SavedSession`] is of no use after it.
    ///
    /// # Errors
    ///
    /// [`ReaderError`] when Telegram did not confirm it.
    pub async fn sign_out(&self) -> Result<(), ReaderError> {
        let client = self.inner.client.clone();
        run(CALL, async move {
            client.sign_out().await?;
            Ok(())
        })
        .await
    }

    fn session(&self) -> Result<SavedSession, ReaderError> {
        let session = &self.inner.session;
        session
            .home_dc_id()
            .and_then(|dc| session.dc_option(dc))
            .ok()
            .flatten()
            .and_then(|option| SavedSession::of(&option))
            .ok_or(ReaderError::Unexpected)
    }

    /// The channels the account has joined, from its latest 1000 chats. Groups are left out.
    ///
    /// # Errors
    ///
    /// [`ReaderError`].
    pub async fn channels(&self) -> Result<Vec<Channel>, ReaderError> {
        let client = self.inner.client.clone();
        run(LIST, async move {
            let mut chats = client.iter_dialogs().limit(CHATS);
            let mut channels = Vec::new();
            while let Some(chat) = chats.next().await? {
                if let Peer::Channel(channel) = chat.peer() {
                    channels.extend(wire::channel(channel.raw.clone().into()));
                }
            }
            Ok(channels)
        })
        .await
    }

    /// The channel with this public name, with or without `@` in front.
    ///
    /// Telegram allows few of these calls in a day. Store the [`Channel`] and do not ask again.
    ///
    /// # Errors
    ///
    /// [`ReaderError::NoChannel`] if nobody or somebody else has the name, and the general ones.
    pub async fn find(&self, username: &str) -> Result<Channel, ReaderError> {
        let username = username.trim().trim_start_matches('@');
        let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_';
        if username.is_empty() || username.len() > 32 || !username.chars().all(allowed) {
            return Err(ReaderError::NoChannel);
        }
        let request = tl::functions::contacts::ResolveUsername {
            username: username.to_owned(),
            referer: None,
        };
        let client = self.inner.client.clone();
        run(CALL, async move {
            let tl::enums::contacts::ResolvedPeer::Peer(found) = match client.invoke(&request).await
            {
                Err(e) if e.is("USERNAME_*") => return Err(ReaderError::NoChannel),
                other => other?,
            };
            let tl::enums::Peer::Channel(peer) = found.peer else {
                return Err(ReaderError::NoChannel);
            };
            found
                .chats
                .into_iter()
                .filter_map(wire::channel)
                .find(|channel| channel.id.get() == peer.channel_id)
                .ok_or(ReaderError::NoChannel)
        })
        .await
    }

    /// Makes the account a member of a public channel, as its owner can in the app. Telegram pushes
    /// posts of joined channels only; those of others wait for [`FeedOptions::look_every`].
    ///
    /// # Errors
    ///
    /// [`ReaderError::Refused`] with `CHANNELS_TOO_MUCH` when the account is in too many, and the
    /// general ones.
    pub async fn join(&self, channel: &Channel) -> Result<(), ReaderError> {
        let request = tl::functions::channels::JoinChannel {
            channel: tl::types::InputChannel {
                channel_id: channel.id.get(),
                access_hash: channel.access_hash,
            }
            .into(),
        };
        let client = self.inner.client.clone();
        run(CALL, async move {
            match client.invoke(&request).await? {
                tl::enums::messages::ChatInviteJoinResult::Ok(_) => Ok(()),
                // The channel wants something that only a person can do.
                _ => Err(ReaderError::Refused("CONFIRMATION_NEEDED".to_owned())),
            }
        })
        .await
    }

    /// Reads these channels, each from its position or, without one, from now on. A channel that is
    /// there twice counts once.
    ///
    /// It takes the place of an earlier feed of this reader, which stops. So to read other channels, call
    /// it again with the stored positions.
    pub fn watch(&self, channels: Vec<(Channel, Option<Position>)>, options: FeedOptions) -> Feed {
        let mut current = self
            .inner
            .feed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(earlier) = current.take() {
            earlier.abort();
        }
        let source = Telegram {
            inner: Arc::clone(&self.inner),
            pushes: None,
            waiting: VecDeque::new(),
            subscribed: false,
        };
        let (feed, work) = feed::feed(source, channels, options);
        *current = Some(tokio::spawn(work).abort_handle());
        feed
    }
}

/// A sign-in that waits for its code. It lives in memory only.
pub struct SignIn {
    reader: Reader,
    token: Arc<LoginToken>,
}

impl fmt::Debug for SignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignIn").finish_non_exhaustive()
    }
}

/// What follows a right code.
#[derive(Debug)]
pub enum SignInStep {
    /// Signed in. Store this.
    Done(SavedSession),
    /// The account has a password as well.
    Password(PasswordNeeded),
}

impl SignIn {
    /// Checks the code that Telegram sent.
    ///
    /// # Errors
    ///
    /// [`ReaderError::WrongCode`], [`ReaderError::ExpiredCode`], [`ReaderError::NoAccount`], and the
    /// general ones.
    pub async fn code(&self, code: &Secret) -> Result<SignInStep, ReaderError> {
        let inner = Arc::clone(&self.reader.inner);
        let (token, code) = (Arc::clone(&self.token), code.clone());
        let hint = run(CALL, async move {
            match inner.client.sign_in(&token, code.expose().trim()).await {
                Ok(_) => Ok(None),
                Err(SignInError::PasswordRequired(password)) => {
                    Ok(Some(password.hint().map(str::to_owned)))
                }
                Err(SignInError::InvalidCode) => Err(ReaderError::WrongCode),
                Err(SignInError::SignUpRequired) => Err(ReaderError::NoAccount),
                Err(SignInError::Other(e)) => Err(e.into()),
                Err(SignInError::InvalidPassword(_)) => Err(ReaderError::Unexpected),
            }
        })
        .await?;
        Ok(match hint {
            None => SignInStep::Done(self.reader.session()?),
            Some(hint) => SignInStep::Password(PasswordNeeded {
                reader: self.reader.clone(),
                hint,
            }),
        })
    }
}

/// A sign-in that waits for the password of the account.
#[derive(Debug)]
pub struct PasswordNeeded {
    reader: Reader,
    hint: Option<String>,
}

impl PasswordNeeded {
    /// The hint that the owner of the account wrote.
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    /// Checks the password, which is not sent, only a proof of it.
    ///
    /// # Errors
    ///
    /// [`ReaderError::WrongPassword`], [`ReaderError::RateLimited`] after a few of those, and the
    /// general ones.
    pub async fn password(&self, password: &Secret) -> Result<SavedSession, ReaderError> {
        let inner = Arc::clone(&self.reader.inner);
        let password = password.clone();
        run(CALL, async move {
            // Each question of Telegram is good for one answer.
            let tl::enums::account::Password::Password(question) = inner
                .client
                .invoke(&tl::functions::account::GetPassword {})
                .await?;
            let token = PasswordToken::new(question);
            match inner.client.check_password(token, password.expose()).await {
                Ok(_) => Ok(()),
                Err(SignInError::InvalidPassword(_)) => Err(ReaderError::WrongPassword),
                Err(SignInError::Other(e)) => Err(e.into()),
                Err(_) => Err(ReaderError::Unexpected),
            }
        })
        .await?;
        self.reader.session()
    }
}

/// Telegram as the source of a feed.
struct Telegram {
    inner: Arc<Inner>,
    /// Taken with the first use, once an earlier feed has let go of it.
    pushes: Option<OwnedMutexGuard<mpsc::Receiver<UpdatesLike>>>,
    waiting: VecDeque<Pushed>,
    /// Whether this connection was asked for pushes.
    subscribed: bool,
}

impl Telegram {
    fn error(&self, error: &InvocationError) -> SourceError {
        if self.inner.connection.is_finished() {
            SourceError::Broken
        } else {
            wire::source_error(error)
        }
    }
}

#[async_trait]
impl Source for Telegram {
    async fn history(
        &mut self,
        channel: &Channel,
        before: Option<i32>,
    ) -> Result<Vec<Entry>, SourceError> {
        let request = tl::functions::messages::GetHistory {
            peer: tl::types::InputPeerChannel {
                channel_id: channel.id.get(),
                access_hash: channel.access_hash,
            }
            .into(),
            offset_id: before.unwrap_or(0),
            offset_date: 0,
            add_offset: 0,
            limit: i32::try_from(WINDOW).unwrap_or(i32::MAX),
            max_id: 0,
            min_id: 0,
            hash: 0,
        };
        let client = &self.inner.client;
        if !self.subscribed {
            // Telegram pushes to a connection only after this. It comes before the history, so that
            // nothing falls between the two.
            let state = client.invoke(&tl::functions::updates::GetState {}).await;
            state.map_err(|e| self.error(&e))?;
            self.subscribed = true;
        }
        let messages = client.invoke(&request).await.map_err(|e| self.error(&e))?;
        Ok(wire::entries(messages))
    }

    async fn pushed(&mut self) -> Pushed {
        loop {
            if let Some(pushed) = self.waiting.pop_front() {
                return pushed;
            }
            let pushes = match &mut self.pushes {
                Some(pushes) => pushes,
                none => none.insert(Arc::clone(&self.inner.pushes).lock_owned().await),
            };
            match pushes.recv().await {
                Some(updates) => {
                    if matches!(updates, UpdatesLike::ConnectionClosed) {
                        self.subscribed = false;
                    }
                    self.waiting.extend(wire::pushed(updates));
                }
                None => return Pushed::Ended,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader() -> Reader {
        let config = ReaderConfig::new(1, Secret::new("hash-secret"), "Test", "1");
        Reader::new(config, None)
    }

    #[test]
    fn debug_shows_no_secret() {
        let config = ReaderConfig::new(1, Secret::new("hash-secret"), "Test", "1");
        assert!(!format!("{config:?}").contains("hash-secret"));
    }

    #[tokio::test]
    async fn a_name_that_cannot_exist_is_not_asked_for() {
        for name in ["", "@", "a b", "نام", "a/b", &"x".repeat(33)] {
            assert_eq!(reader().find(name).await, Err(ReaderError::NoChannel));
        }
    }

    #[tokio::test]
    async fn a_panic_of_the_library_is_an_error() {
        let result: Result<(), _> = run(CALL, async { panic!("unexpected answer") }).await;
        assert_eq!(result, Err(ReaderError::Unexpected));
    }

    #[tokio::test]
    async fn before_a_connection_there_is_no_session() {
        assert_eq!(reader().session().unwrap_err(), ReaderError::Unexpected);
    }

    #[tokio::test]
    async fn a_second_feed_stops_the_first() {
        use crate::{ChannelFeed, FeedError};
        let reader = reader();
        let mut first = reader.watch(Vec::new(), FeedOptions::default());
        let mut second = reader.watch(Vec::new(), FeedOptions::default());
        assert_eq!(first.next().await, Err(FeedError::Stopped));
        // The connection ends only once neither the reader nor a feed is left.
        let connection = reader.inner.connection.clone();
        drop(reader);
        let waiting = timeout(Duration::from_millis(50), second.next()).await;
        assert!(waiting.is_err() && !connection.is_finished());
        drop(second);
        while !connection.is_finished() {
            tokio::task::yield_now().await;
        }
    }
}
