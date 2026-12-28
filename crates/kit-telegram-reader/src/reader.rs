use std::{
    collections::VecDeque,
    fmt,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use grammers_client::{
    Client, InvocationError, SignInError,
    client::PasswordToken,
    peer::Peer,
    session::{Session, updates::UpdatesLike},
    tl,
};
use kit_egress::Secret;
use tokio::{
    sync::{OwnedMutexGuard, mpsc},
    task::AbortHandle,
    time::Instant,
};

use crate::{
    SavedSession,
    connection::{Connection, Pool},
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
/// How often Telegram is asked again for pushes. The word that a connection was closed can get lost when too
/// many pushes wait.
const SUBSCRIBE: Duration = Duration::from_secs(600);

/// What an application needs to connect. `Debug` shows no secret.
#[derive(Debug, Clone)]
pub struct ReaderConfig {
    pub(crate) api_id: i32,
    api_hash: Secret,
    pub(crate) device: String,
    pub(crate) version: String,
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
            InvocationError::Rpc(e) if e.is("PHONE_NUMBER_INVALID") => Self::InvalidPhone,
            InvocationError::Rpc(e) if e.is("PHONE_NUMBER_UNOCCUPIED") => Self::NoAccount,
            InvocationError::Rpc(e) if e.is("PHONE_CODE_EXPIRED") => Self::ExpiredCode,
            InvocationError::Rpc(e) if e.is("PHONE_CODE_*") => Self::WrongCode,
            InvocationError::Rpc(e) if e.is("PASSWORD_HASH_INVALID") => Self::WrongPassword,
            InvocationError::Rpc(e) => Self::Refused(e.name),
            InvocationError::Deserialize(_) => Self::Unexpected,
            _ => Self::Connection,
        }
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
    connection: Arc<Connection>,
    /// The task of the current feed.
    feed: Arc<Mutex<Option<AbortHandle>>>,
}

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reader").finish_non_exhaustive()
    }
}

impl Reader {
    /// A reader for the account of `session`, or for one that signs in with [`Reader::start_sign_in`].
    /// Nothing is sent yet.
    ///
    /// # Panics
    ///
    /// Outside of a Tokio runtime.
    pub fn new(config: ReaderConfig, session: Option<&SavedSession>) -> Self {
        let session = session.map(SavedSession::restore).unwrap_or_default();
        Self {
            connection: Arc::new(Connection::new(config, session)),
            feed: Arc::default(),
        }
    }

    /// Whether the account is signed in.
    ///
    /// # Errors
    ///
    /// [`ReaderError`] when Telegram does not say.
    pub async fn signed_in(&self) -> Result<bool, ReaderError> {
        let signed_in = |client: Client| async move { Ok(client.is_authorized().await?) };
        self.connection.call(CALL, signed_in).await
    }

    /// Sends a code to the devices of the account with this number, in the international form.
    ///
    /// # Errors
    ///
    /// [`ReaderError::InvalidPhone`], [`ReaderError::RateLimited`] after a few codes, and the general
    /// ones.
    pub async fn start_sign_in(&self, phone: &Secret) -> Result<SignIn, ReaderError> {
        let sent = match self.send_code(phone).await? {
            Ok(sent) => sent,
            Err(home) => {
                let session = &self.connection.session;
                let moved = session.set_home_dc_id(home).await;
                moved.map_err(|_| ReaderError::Unexpected)?;
                self.connection.renew(self.connection.pool().number);
                let sent = self.send_code(phone).await?;
                sent.map_err(|_| ReaderError::Unexpected)?
            }
        };
        match sent {
            tl::enums::auth::SentCode::Code(sent) => Ok(SignIn {
                reader: self.clone(),
                phone: phone.clone(),
                hash: sent.phone_code_hash,
            }),
            tl::enums::auth::SentCode::PaymentRequired(_) => {
                Err(ReaderError::Refused("PAYMENT_REQUIRED".to_owned()))
            }
            tl::enums::auth::SentCode::Success(_) => Err(ReaderError::Unexpected),
        }
    }

    /// Asks for a code. The inner error is the data center that has the account, if it is another one.
    async fn send_code(
        &self,
        phone: &Secret,
    ) -> Result<Result<tl::enums::auth::SentCode, i32>, ReaderError> {
        let config = &self.connection.config;
        let request = tl::functions::auth::SendCode {
            phone_number: phone.expose().to_owned(),
            api_id: config.api_id,
            api_hash: config.api_hash.expose().to_owned(),
            settings: tl::types::CodeSettings {
                allow_flashcall: false,
                current_number: false,
                allow_app_hash: false,
                allow_missed_call: false,
                allow_firebase: false,
                logout_tokens: None,
                token: None,
                app_sandbox: None,
                unknown_number: false,
            }
            .into(),
        };
        let send = |client: Client| async move {
            match client.invoke(&request).await {
                Err(InvocationError::Rpc(e)) if e.code == 303 => {
                    let home = e.value.and_then(|dc| i32::try_from(dc).ok());
                    Ok(Err(home.ok_or(ReaderError::Unexpected)?))
                }
                sent => Ok(Ok(sent?)),
            }
        };
        self.connection.call(CALL, send).await
    }

    /// Ends the session at Telegram. A stored [`SavedSession`] is of no use after it.
    ///
    /// # Errors
    ///
    /// [`ReaderError`] when Telegram did not confirm it.
    pub async fn sign_out(&self) -> Result<(), ReaderError> {
        let sign_out = |client: Client| async move {
            client.sign_out().await?;
            Ok(())
        };
        self.connection.call(CALL, sign_out).await
    }

    /// The session of an account that is signed in, to store it.
    ///
    /// A sign-in gives it as well. Ask for it here when the answer to a code or password got lost: the
    /// account can be signed in all the same, and its code is used up.
    ///
    /// # Errors
    ///
    /// [`ReaderError::SignedOut`], and the general ones.
    pub async fn saved_session(&self) -> Result<SavedSession, ReaderError> {
        if self.signed_in().await? {
            self.session()
        } else {
            Err(ReaderError::SignedOut)
        }
    }

    fn session(&self) -> Result<SavedSession, ReaderError> {
        let session = &self.connection.session;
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
        let list = |client: Client| async move {
            let mut chats = client.iter_dialogs().limit(CHATS);
            let mut channels = Vec::new();
            while let Some(chat) = chats.next().await? {
                if let Peer::Channel(channel) = chat.peer() {
                    channels.extend(wire::channel(channel.raw.clone().into()));
                }
            }
            Ok(channels)
        };
        self.connection.call(LIST, list).await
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
        let find = |client: Client| async move {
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
        };
        self.connection.call(CALL, find).await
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
        let join = |client: Client| async move {
            match client.invoke(&request).await? {
                tl::enums::messages::ChatInviteJoinResult::Ok(_) => Ok(()),
                // The channel wants something that only a person can do.
                _ => Err(ReaderError::Refused("CONFIRMATION_NEEDED".to_owned())),
            }
        };
        self.connection.call(CALL, join).await
    }

    /// Reads these channels, each from its position or, without one, from now on. A channel that is
    /// there twice counts once.
    ///
    /// It takes the place of an earlier feed of this reader, which stops. So to read other channels, call
    /// it again with the stored positions.
    pub fn watch(&self, channels: Vec<(Channel, Option<Position>)>, options: FeedOptions) -> Feed {
        let mut current = self.feed.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(earlier) = current.take() {
            earlier.abort();
        }
        let source = Telegram {
            connection: Arc::clone(&self.connection),
            used: 0,
            pushes: None,
            waiting: VecDeque::new(),
            subscribed: None,
        };
        let (feed, work) = feed::feed(source, channels, options);
        *current = Some(tokio::spawn(work).abort_handle());
        feed
    }
}

/// A sign-in that waits for its code. It lives in memory only.
pub struct SignIn {
    reader: Reader,
    phone: Secret,
    hash: String,
}

impl fmt::Debug for SignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignIn").finish_non_exhaustive()
    }
}

/// What follows a right code.
#[derive(Debug)]
#[non_exhaustive]
pub enum SignInStep {
    /// Signed in. Store this.
    Done(SavedSession),
    /// The account has a password as well.
    Password(PasswordNeeded),
}

impl SignIn {
    /// Checks the code that Telegram sent. After [`ReaderError::Connection`], or when the wait was given up,
    /// see [`Reader::saved_session`].
    ///
    /// # Errors
    ///
    /// [`ReaderError::WrongCode`], [`ReaderError::ExpiredCode`], [`ReaderError::NoAccount`], and the
    /// general ones.
    pub async fn code(&self, code: &Secret) -> Result<SignInStep, ReaderError> {
        let request = tl::functions::auth::SignIn {
            phone_number: self.phone.expose().to_owned(),
            phone_code_hash: self.hash.clone(),
            phone_code: Some(code.expose().trim().to_owned()),
            email_verification: None,
        };
        let sign_in = |client: Client| async move {
            match client.invoke(&request).await {
                Err(e) if e.is("SESSION_PASSWORD_NEEDED") => {
                    // The code was right and is used up, so a missing hint is no reason to fail.
                    let question = client.invoke(&tl::functions::account::GetPassword {}).await;
                    let hint = question
                        .ok()
                        .and_then(|tl::enums::account::Password::Password(question)| question.hint);
                    Ok(Some(hint))
                }
                Ok(tl::enums::auth::Authorization::SignUpRequired(_)) => {
                    Err(ReaderError::NoAccount)
                }
                signed_in => {
                    signed_in?;
                    Ok(None)
                }
            }
        };
        let hint = self.reader.connection.call(CALL, sign_in).await?;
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

    /// Checks the password, which is not sent, only a proof of it. After [`ReaderError::Connection`], or when
    /// the wait was given up, see [`Reader::saved_session`].
    ///
    /// # Errors
    ///
    /// [`ReaderError::WrongPassword`], [`ReaderError::RateLimited`] after a few of those, and the
    /// general ones.
    pub async fn password(&self, password: &Secret) -> Result<SavedSession, ReaderError> {
        let password = password.clone();
        let check = |client: Client| async move {
            // Each question of Telegram is good for one answer.
            let tl::enums::account::Password::Password(question) = client
                .invoke(&tl::functions::account::GetPassword {})
                .await?;
            let token = PasswordToken::new(question);
            match client.check_password(token, password.expose()).await {
                Ok(_) => Ok(()),
                Err(SignInError::InvalidPassword(_)) => Err(ReaderError::WrongPassword),
                Err(SignInError::Other(e)) => Err(e.into()),
                Err(_) => Err(ReaderError::Unexpected),
            }
        };
        self.reader.connection.call(CALL, check).await?;
        self.reader.session()
    }
}

/// Telegram as the source of a feed.
struct Telegram {
    connection: Arc<Connection>,
    /// The pool of the last call.
    used: u64,
    /// The pushes of the pool with this number. Taken once an earlier feed has let go of them.
    pushes: Option<(u64, OwnedMutexGuard<mpsc::Receiver<UpdatesLike>>)>,
    waiting: VecDeque<Pushed>,
    /// Which pool was asked for pushes, and when.
    subscribed: Option<(u64, Instant)>,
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
        let Pool { client, number, .. } = self.connection.pool();
        self.used = number;
        let asked = |(pool, at): (u64, Instant)| pool == number && at.elapsed() < SUBSCRIBE;
        if !self.subscribed.is_some_and(asked) {
            // Telegram pushes to a connection only after this. It comes before the history, so that
            // nothing falls between the two.
            let state = client.invoke(&tl::functions::updates::GetState {}).await;
            state.map_err(|e| wire::source_error(&e))?;
            self.subscribed = Some((number, Instant::now()));
        }
        let messages = client.invoke(&request).await;
        let messages = messages.map_err(|e| wire::history_error(&e))?;
        Ok(wire::entries(messages))
    }

    fn reset(&mut self) {
        self.connection.renew(self.used);
    }

    async fn pushed(&mut self) -> Pushed {
        loop {
            if let Some(pushed) = self.waiting.pop_front() {
                return pushed;
            }
            let Pool { pushes, number, .. } = self.connection.pool();
            if self.pushes.as_ref().is_none_or(|(pool, _)| *pool != number) {
                self.pushes = None;
                self.pushes = Some((number, pushes.lock_owned().await));
            }
            let Some((_, pushes)) = &mut self.pushes else {
                continue;
            };
            if let Some(updates) = pushes.recv().await {
                if matches!(updates, UpdatesLike::ConnectionClosed) {
                    self.subscribed = None;
                }
                self.waiting.extend(wire::pushed(updates));
            } else {
                // This pool has ended, and what it would have pushed is in the history.
                self.connection.renew(number);
                self.waiting.push_back(Pushed::Look(None));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::timeout;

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

    #[tokio::test(start_paused = true)]
    async fn a_call_without_an_answer_makes_the_connection_anew() {
        let reader = reader();
        let first = reader.connection.pool();
        let hang = |_| std::future::pending::<Result<(), _>>();
        let result = reader.connection.call(CALL, hang).await;
        assert_eq!(result, Err(ReaderError::Connection));
        let second = reader.connection.pool();
        assert_eq!(second.number, first.number + 1);
        // Who waited for the same one is late, and changes nothing.
        reader.connection.renew(first.number);
        assert_eq!(reader.connection.pool().number, second.number);
        // The pushes of the first have ended, so a feed moves on to the second.
        assert!(first.pushes.lock().await.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_panic_of_the_library_is_an_error() {
        let panics = |_| async { panic!("unexpected answer") };
        let result: Result<(), _> = reader().connection.call(CALL, panics).await;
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
        let connection = Arc::downgrade(&reader.connection);
        drop(reader);
        let waiting = timeout(Duration::from_millis(50), second.next()).await;
        assert!(waiting.is_err() && connection.upgrade().is_some());
        drop(second);
        while connection.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    }
}
