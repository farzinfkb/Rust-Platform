//! The front door: who is it for, did the service send it, and only then into the database.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use kit_db::Redacted;
use kit_http::ApiError;
use kit_tenant::ScopeId;
use ports::PortError;
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::core::Verify;
use crate::front::{Counts, Known, Turn, Turns, Wait};
use crate::store::{Accepted, store};

/// How long what the application said about a subject is used without asking again.
const FRESH: Duration = Duration::from_secs(10);
/// The same after a signature that does not match, for the secret may have changed just now.
const DOUBTED: Duration = Duration::from_secs(1);
/// The same for a name that nobody has.
const NOBODY: Duration = Duration::from_secs(30);
/// How long an answer of the application may take, with the wait for the ones before.
const ASKING: Duration = Duration::from_secs(10);
/// How many names that were not found before are asked for at the same time, so that invented ones leave the database to
/// others.
const STRANGERS: usize = 4;
/// Longest name of a subject, in bytes.
const MAX_SUBJECT: usize = 200;
/// Longest id and kind of an event, in bytes.
const MAX_NAME: usize = 200;
/// Most events in one request.
const MAX_EVENTS: usize = 1_000;

/// Whom webhooks of one service are for: a bot, a connected account.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Subject {
    /// The workspace that has it.
    pub scope: ScopeId,
    /// How its requests are signed.
    pub verify: Verify,
    /// What happens to a request that is genuine.
    pub then: Then,
}

impl Subject {
    /// One whose requests are signed so.
    #[must_use]
    pub fn new(scope: ScopeId, verify: Verify, then: Then) -> Self {
        Self {
            scope,
            verify,
            then,
        }
    }
}

/// What happens to a genuine request, by the state its subject is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Then {
    /// Its events are stored and handled.
    Store,
    /// The service hears 200 and nothing is stored: for a workspace that is suspended, or a connection that is on its way
    /// out.
    Drop,
    /// The service hears this status and code. With 503 most of them send it again later: for a bot that has a pause.
    Refuse(StatusCode, &'static str),
}

/// One thing that happened, as its service tells it.
#[derive(Clone)]
#[non_exhaustive]
pub struct NewEvent {
    /// The id that the service gave it, by which a repetition is known. It has to be the same each time and different from
    /// that of any other event for this subject.
    pub external_id: String,
    /// What kind of event it is, for the handler and for people.
    pub kind: String,
    /// The event.
    pub payload: Value,
}

impl NewEvent {
    /// With all that an event has to have.
    #[must_use]
    pub fn new(external_id: impl Into<String>, kind: impl Into<String>, payload: Value) -> Self {
        Self {
            external_id: external_id.into(),
            kind: kind.into(),
            payload,
        }
    }
}

/// Without the content, which is that of a customer.
impl fmt::Debug for NewEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewEvent")
            .field("external_id", &self.external_id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// The body is not what the service sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed;

/// What the application knows about one service.
#[async_trait]
pub trait Source: Send + Sync {
    /// Whom the name in the address belongs to; `None` when nobody has it, or not any more. The answer is used for ten
    /// seconds, so a pause or a new secret can take that long; after a signature that does not match, a second. That nobody
    /// has a name is used for half a minute.
    ///
    /// # Errors
    ///
    /// When it cannot be told, or not within ten seconds. The service hears 500 and sends the event again.
    async fn subject(&self, name: &str) -> Result<Option<Subject>, PortError>;

    /// The events in the body of a genuine request. None is a good answer too, for a body that only says hello.
    ///
    /// # Errors
    ///
    /// [`Malformed`] when it is no body of this service. It hears 400.
    fn read(&self, headers: &HeaderMap, body: &[u8]) -> Result<Vec<NewEvent>, Malformed>;
}

/// How often somebody may come in a minute, for each process. Zero lets nobody in.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Limits {
    /// Requests with a signature that does not match, from one network for one subject. Beyond it they are refused as before,
    /// but the application is not asked whether the secret has changed. 60 by default.
    pub forged: u32,
    /// Different names that nobody has, from one network. Beyond it only names that it asked for before are looked for. 60 by
    /// default.
    pub unknown: u32,
    /// Genuine requests for one subject. 600 by default.
    pub genuine: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            forged: 60,
            unknown: 60,
            genuine: 600,
        }
    }
}

impl Limits {
    /// Another limit for genuine requests for one subject.
    #[must_use]
    pub fn genuine(mut self, a_minute: u32) -> Self {
        self.genuine = a_minute;
        self
    }
}

/// Why a request was not accepted.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum IntakeError {
    /// Nobody has the name.
    #[error("nobody has this address")]
    NotFound,
    /// The service did not send it.
    #[error("the signature does not match")]
    InvalidSignature,
    /// The body is not what the service sends, or an id in it is empty or too long.
    #[error("the body is not one of this service")]
    Malformed,
    /// Somebody came too often.
    #[error("too many requests")]
    TooMany {
        /// When to come again, in seconds.
        retry_after: u64,
    },
    /// The state of the subject says so: [`Then::Refuse`].
    #[error("refused with {0}: {1}")]
    Refused(StatusCode, &'static str),
    /// The application could not tell whom it is for.
    #[error("subject: {0}")]
    Source(PortError),
    /// The database failed. Shown without the text of the server, which can quote input; for the same reason this is
    /// no [`source`](std::error::Error::source), which a logger would print in full.
    #[error("database: {}", Redacted(.0))]
    Db(sqlx::Error),
}

/// The text, never what the server of the database said.
impl fmt::Debug for IntakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IntakeError({self})")
    }
}

impl From<sqlx::Error> for IntakeError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl From<Wait> for IntakeError {
    fn from(retry_after: Wait) -> Self {
        Self::TooMany { retry_after }
    }
}

/// What the service hears. Failures of the database and the application are logged here.
impl From<IntakeError> for ApiError {
    fn from(error: IntakeError) -> Self {
        let (status, code) = match error {
            IntakeError::NotFound => return ApiError::not_found(),
            IntakeError::InvalidSignature => (StatusCode::UNAUTHORIZED, "invalid_signature"),
            IntakeError::Malformed => (StatusCode::BAD_REQUEST, "malformed_webhook"),
            IntakeError::TooMany { .. } => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            IntakeError::Refused(status, code) => (status, code),
            IntakeError::Source(_) | IntakeError::Db(_) => {
                return ApiError::logged("webhook intake", error);
            }
        };
        let answer = ApiError::new(status, code, error.to_string());
        match error {
            IntakeError::TooMany { retry_after } => answer.retry_after(retry_after),
            _ => answer,
        }
    }
}

/// Takes in the webhooks of one service. Clones share what they remember.
#[derive(Clone)]
pub struct Intake {
    shared: Arc<Shared>,
}

struct Shared {
    pool: PgPool,
    provider: &'static str,
    source: Arc<dyn Source>,
    limits: Limits,
    subjects: Known<Subject>,
    asking: Arc<Turns>,
    strangers: Arc<Semaphore>,
    forged: Counts,
    unknown: Counts,
    genuine: Counts,
}

impl fmt::Debug for Intake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Intake")
            .field("provider", &self.shared.provider)
            .field("limits", &self.shared.limits)
            .finish_non_exhaustive()
    }
}

impl Intake {
    /// For the service `provider`, a name that also finds the [`Handler`](crate::Handler) of its events.
    #[must_use]
    pub fn new(
        pool: PgPool,
        provider: &'static str,
        source: Arc<dyn Source>,
        limits: Limits,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                pool,
                provider,
                source,
                limits,
                subjects: Known::default(),
                asking: Arc::default(),
                strangers: Arc::new(Semaphore::new(STRANGERS)),
                forged: Counts::default(),
                unknown: Counts::default(),
                genuine: Counts::default(),
            }),
        }
    }

    /// Checks a request and stores its events. When this returns, they are safe and the service can hear 200.
    ///
    /// `name` is the one in the address, `client` the address the request comes from, and `body` what was sent, byte for byte:
    /// a body that was parsed and written again has another signature. Those whose address is not known share one limit.
    ///
    /// # Errors
    ///
    /// Every [`IntakeError`]. It becomes a [`kit_http::ApiError`] with the status for the service.
    pub async fn accept(
        &self,
        name: &str,
        client: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<Accepted, IntakeError> {
        let this = &self.shared;
        if !is_name(name, MAX_SUBJECT) {
            return Err(IntakeError::NotFound);
        }
        let client = kit_http::client_network(client);
        let subject = this.genuine(name, &client, headers, body).await?;
        this.genuine
            .hit(name, this.limits.genuine, Instant::now())?;
        match subject.then {
            Then::Store => {}
            Then::Drop => return Ok(Accepted::default()),
            Then::Refuse(status, code) => return Err(IntakeError::Refused(status, code)),
        }
        let events = this.source.read(headers, body);
        let events = events.map_err(|Malformed| IntakeError::Malformed)?;
        let named = |event: &NewEvent| {
            is_name(&event.external_id, MAX_NAME) && is_name(&event.kind, MAX_NAME)
        };
        if events.len() > MAX_EVENTS || !events.iter().all(named) {
            return Err(IntakeError::Malformed);
        }
        Ok(store(&this.pool, subject.scope, this.provider, name, &events).await?)
    }
}

/// Neither empty nor long, and without the NUL that the database refuses.
fn is_name(text: &str, most: usize) -> bool {
    !text.is_empty() && text.len() <= most && !text.contains('\0')
}

impl Shared {
    /// The subject, once the request is known to be from its service.
    async fn genuine(
        self: &Arc<Self>,
        name: &str,
        client: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<Arc<Subject>, IntakeError> {
        let matches = |subject: &Subject| subject.verify.matches(headers, body, unix_now());
        let subject = self.subject(name, client, FRESH).await?;
        if matches(&subject) {
            return Ok(subject);
        }
        // The secret may have changed a moment ago. Whoever forges must not have the application asked each time, but is not a
        // reason to refuse the real sender either, who can come from the same network.
        let key = format!("{client} {name}");
        self.forged.hit(&key, self.limits.forged, Instant::now())?;
        let now = self.subject(name, client, DOUBTED).await?;
        if !Arc::ptr_eq(&subject, &now) && matches(&now) {
            return Ok(now);
        }
        Err(IntakeError::InvalidSignature)
    }

    /// Whom `name` belongs to, as the application said at most `fresh` ago.
    async fn subject(
        self: &Arc<Self>,
        name: &str,
        client: &str,
        fresh: Duration,
    ) -> Result<Arc<Subject>, IntakeError> {
        if let Some(answer) = self.remembered(name, fresh) {
            return answer;
        }
        let mut turn = self.asking.of(name);
        let answer = async {
            turn.come().await;
            // Whoever had the turn before may have the answer.
            match self.remembered(name, fresh) {
                Some(answer) => answer,
                None => self.ask(name, client, turn).await,
            }
        };
        let answer = timeout(ASKING, answer).await;
        answer.unwrap_or_else(|_| Err(IntakeError::Source(no_answer())))
    }

    fn remembered(&self, name: &str, fresh: Duration) -> Option<Result<Arc<Subject>, IntakeError>> {
        let seen = self.subjects.get(name)?;
        let age = seen.at.elapsed();
        match seen.found {
            Some(found) => (age < fresh).then_some(Ok(found)),
            None => (age < NOBODY).then_some(Err(IntakeError::NotFound)),
        }
    }

    /// Asks the application. Only one at a time does so for a name.
    async fn ask(
        self: &Arc<Self>,
        name: &str,
        client: &str,
        turn: Turn,
    ) -> Result<Arc<Subject>, IntakeError> {
        let seen = self.subjects.get(name);
        let new = seen.is_none();
        let limit = self.limits.unknown;
        let mut place = None;
        if seen.is_none_or(|seen| seen.found.is_none()) {
            if new {
                self.unknown.full(client, limit, Instant::now())?;
            }
            // Never closed, so this always waits for its place.
            place = Arc::clone(&self.strangers).acquire_owned().await.ok();
            // Counted before the answer: those who ask at the same time must not all find room. A name that is asked for
            // again, such as that of a removed account, counts once.
            if new {
                self.unknown.hit(client, limit, Instant::now())?;
            }
        }
        let (this, name, client) = (Arc::clone(self), name.to_owned(), client.to_owned());
        // On a task of its own. A request ends when its client hangs up, but the question goes on in the database: its turn,
        // its place and its count stay until there is an answer, and the next one uses it.
        let asked = tokio::spawn(async move {
            let _held = (turn, place);
            let now = Instant::now();
            let found = timeout(ASKING, this.source.subject(&name)).await;
            let found = found.unwrap_or_else(|_| Err(no_answer()));
            if new && !matches!(found, Ok(None)) {
                this.unknown.give_back(&client);
            }
            let found = found.map_err(IntakeError::Source)?.map(Arc::new);
            this.subjects.put(&name, found.clone(), now);
            found.ok_or(IntakeError::NotFound)
        });
        asked.await.unwrap_or_else(|_| {
            let text = "the application panicked".to_owned();
            Err(IntakeError::Source(PortError(text)))
        })
    }
}

fn no_answer() -> PortError {
    PortError("no answer in time".to_owned())
}

fn unix_now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
    })
}
