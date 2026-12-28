//! A workspace with one account, contacts in a plain table and a platform that answers as it is told to.

#![allow(dead_code, reason = "each test binary uses a part of the helpers")]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use kit_db::sqlx::{self, AssertSqlSafe, PgConnection, PgPool, Postgres, pool::PoolConnection};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use mod_conversations::core::{
    ActionRules, AfterUnclear, Direction, Draft, ReplyWindow, TextLimits, Then,
};
use mod_conversations::{
    AccountRef, Arrival, Change, ChangeSink, Channel, ChannelProvider, ConversationError,
    Conversations, Event, MIGRATIONS, Message, MessageEvent, NewAccount, NewMessage, Outgoing,
    Participant, Revision, SendError, Target, Writer,
};
use ports::PortError;
use ports::contacts::{ContactHint, ContactResolution, ContactsPort};

pub(crate) const HOUR: Duration = Duration::from_secs(3600);
/// Everything for a day, answers of a person for a week.
pub(crate) const WINDOW: ReplyWindow = ReplyWindow::Rolling {
    open: Duration::from_secs(24 * 3600),
    then: Then::Person(Duration::from_secs(7 * 24 * 3600)),
};

/// Contacts in the table `contacts`; a phone number finds an earlier one.
pub(crate) struct Contacts;

#[async_trait]
impl ContactsPort for Contacts {
    async fn resolve_for_identity(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        hint: &ContactHint,
    ) -> Result<ContactResolution, PortError> {
        let found: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM contacts WHERE scope_id = $1 AND phone = $2")
                .bind(scope.as_uuid())
                .bind(&hint.phone)
                .fetch_optional(&mut *conn)
                .await?;
        if let Some(contact) = found {
            return Ok(ContactResolution::Existing {
                contact,
                matched_digits: hint.phone.clone(),
            });
        }
        let id = new_id();
        sqlx::query("INSERT INTO contacts (id, scope_id, phone) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(scope.as_uuid())
            .bind(&hint.phone)
            .execute(conn)
            .await?;
        Ok(ContactResolution::Created(id))
    }

    async fn touch_activity(
        &self,
        conn: &mut PgConnection,
        _scope: ScopeId,
        contact: Uuid,
        at: DateTime<Utc>,
    ) -> Result<(), PortError> {
        sqlx::query("UPDATE contacts SET active_at = GREATEST(active_at, $2) WHERE id = $1")
            .bind(contact)
            .bind(at)
            .execute(conn)
            .await?;
        Ok(())
    }

    async fn record_auto_link(
        &self,
        conn: &mut PgConnection,
        _scope: ScopeId,
        contact: Uuid,
        identity: Uuid,
        matched_digits: &str,
    ) -> Result<(), PortError> {
        sqlx::query("INSERT INTO links (contact_id, identity_id, digits) VALUES ($1, $2, $3)")
            .bind(contact)
            .bind(identity)
            .bind(matched_digits)
            .execute(conn)
            .await?;
        Ok(())
    }
}

type Answer = Result<Option<String>, SendError>;

/// A platform. Without a script it takes everything and answers with the ids `p1`, `p2`, …
pub(crate) struct Platform {
    can: AfterUnclear,
    count: AtomicU32,
    /// What it answers to the next sends.
    pub(crate) sends: Mutex<VecDeque<Answer>>,
    /// The same for changes.
    pub(crate) changes: Mutex<VecDeque<Result<(), SendError>>>,
    /// The copies that a look finds.
    pub(crate) copies: Mutex<Result<Vec<String>, SendError>>,
    /// What it takes is never answered.
    pub(crate) silent: Mutex<bool>,
    pub(crate) last_inbound: Mutex<Option<DateTime<Utc>>>,
    /// While somebody holds this, it answers no send and no change.
    pub(crate) gate: tokio::sync::Mutex<()>,
    /// A send or a change reached it.
    pub(crate) reached: tokio::sync::Notify,
    /// What it was asked, in order.
    pub(crate) calls: Mutex<Vec<String>>,
    /// The messages it got.
    pub(crate) got: Mutex<Vec<(Target, Outgoing)>>,
}

impl Platform {
    fn new(can: AfterUnclear) -> Self {
        Self {
            can,
            count: AtomicU32::new(0),
            sends: Mutex::default(),
            changes: Mutex::default(),
            copies: Mutex::new(Ok(Vec::new())),
            silent: Mutex::new(false),
            last_inbound: Mutex::new(None),
            gate: tokio::sync::Mutex::default(),
            reached: tokio::sync::Notify::new(),
            calls: Mutex::default(),
            got: Mutex::default(),
        }
    }

    pub(crate) fn answers(&self, answers: impl IntoIterator<Item = Answer>) {
        self.sends.lock().unwrap().extend(answers);
    }

    /// What it was asked since the last time.
    pub(crate) fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    fn note(&self, call: impl Into<String>) {
        self.calls.lock().unwrap().push(call.into());
    }

    async fn change(&self) -> Result<(), SendError> {
        let silent = *self.silent.lock().unwrap();
        if silent {
            std::future::pending::<()>().await;
        }
        self.reached.notify_one();
        drop(self.gate.lock().await);
        self.changes.lock().unwrap().pop_front().unwrap_or(Ok(()))
    }
}

#[async_trait]
impl ChannelProvider for Platform {
    fn after_unclear(&self) -> AfterUnclear {
        self.can
    }

    fn action_rules(&self) -> ActionRules {
        ActionRules {
            edit: Some(HOUR),
            delete: Some(HOUR * 48),
        }
    }

    async fn send(&self, to: &Target, message: &Outgoing) -> Answer {
        self.note("send");
        self.got.lock().unwrap().push((to.clone(), message.clone()));
        let silent = *self.silent.lock().unwrap();
        if silent {
            std::future::pending::<()>().await;
        }
        self.reached.notify_one();
        drop(self.gate.lock().await);
        let scripted = self.sends.lock().unwrap().pop_front();
        scripted.unwrap_or_else(|| {
            let nth = self.count.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(Some(format!("p{nth}")))
        })
    }

    async fn find_sent(
        &self,
        _to: &Target,
        _message: &Outgoing,
        _since: DateTime<Utc>,
    ) -> Result<Vec<String>, SendError> {
        self.note("find");
        self.copies.lock().unwrap().clone()
    }

    async fn edit(&self, _to: &Target, message: &Revision) -> Result<(), SendError> {
        let files = if message.has_files { " with files" } else { "" };
        self.note(format!(
            "edit {} {}{files}",
            message.external_id, message.text
        ));
        self.change().await
    }

    async fn delete(&self, _to: &Target, external_id: &str) -> Result<(), SendError> {
        self.note(format!("delete {external_id}"));
        self.change().await
    }

    async fn last_inbound(&self, _to: &Target) -> Result<Option<DateTime<Utc>>, SendError> {
        self.note("last");
        Ok(*self.last_inbound.lock().unwrap())
    }
}

/// Keeps what it is told, after it failed as often as it should.
#[derive(Default)]
pub(crate) struct Sink(pub(crate) Mutex<Vec<Change>>, pub(crate) AtomicU32);

#[async_trait]
impl ChangeSink for Sink {
    async fn changed(
        &self,
        _conn: &mut PgConnection,
        _scope: ScopeId,
        changes: &[Change],
    ) -> Result<(), PortError> {
        let left = |left: u32| left.checked_sub(1);
        if self
            .1
            .try_update(Ordering::Relaxed, Ordering::Relaxed, left)
            .is_ok()
        {
            return Err(PortError("no feed".to_owned()));
        }
        self.0.lock().unwrap().extend(changes);
        Ok(())
    }
}

pub(crate) struct World {
    pub(crate) test: TestDb,
    pub(crate) app: Conversations,
    pub(crate) platform: Arc<Platform>,
    pub(crate) sink: Arc<Sink>,
    pub(crate) scope: ScopeId,
    pub(crate) account: Uuid,
}

impl World {
    pub(crate) async fn new() -> Self {
        Self::with(AfterUnclear::LookUp).await
    }

    pub(crate) async fn with(can: AfterUnclear) -> Self {
        let test = TestDb::new(&[&MIGRATIONS]).await;
        kit_jobs::migrate(test.db().pool()).await.unwrap();
        let platform = Arc::new(Platform::new(can));
        let limits = TextLimits {
            text: 100,
            caption: 10,
        };
        let channels = vec![
            Channel::new("chat", "api", WINDOW, limits).adapter(platform.clone()),
            Channel::new("mail", "imap", ReplyWindow::Always, limits),
        ];
        let app = Conversations::new(channels, Arc::new(Contacts));
        let mut world = Self {
            test,
            app,
            platform,
            sink: Arc::default(),
            scope: ScopeId::from_uuid(new_id()),
            account: Uuid::nil(),
        };
        world
            .exec(
                "CREATE TABLE contacts (id uuid PRIMARY KEY, scope_id uuid, phone text, active_at timestamptz);
                 CREATE TABLE links (contact_id uuid, identity_id uuid, digits text)",
            )
            .await;
        world.account = world.connect(world.scope, "chat", "api", "shop").await;
        world
    }

    pub(crate) fn pool(&self) -> &PgPool {
        self.test.db().pool()
    }

    pub(crate) async fn conn(&self) -> PoolConnection<Postgres> {
        self.pool().acquire().await.unwrap()
    }

    pub(crate) async fn exec(&self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
            .execute(self.pool())
            .await
            .unwrap();
    }

    pub(crate) async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {sql}")))
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    pub(crate) async fn connect(
        &self,
        scope: ScopeId,
        channel: &str,
        provider: &str,
        external_id: &str,
    ) -> Uuid {
        let new = new_account(channel, provider, external_id);
        let mut conn = self.conn().await;
        let account = self.app.connect_account(&mut conn, scope, &new).await;
        account.unwrap().id
    }

    /// Applies an event that the platform just told, in a transaction of its own.
    pub(crate) async fn apply(&self, event: Event) -> Result<Vec<Change>, ConversationError> {
        self.arrive(event, Arrival::Told(Utc::now())).await
    }

    pub(crate) async fn arrive(
        &self,
        event: Event,
        arrival: Arrival,
    ) -> Result<Vec<Change>, ConversationError> {
        let mut tx = self.pool().begin().await.unwrap();
        let changes = self.app.apply(&mut tx, self.scope, &event, arrival).await?;
        tx.commit().await.unwrap();
        Ok(changes)
    }

    /// A message to the account, by the person `who` in the conversation of the same name.
    pub(crate) fn from(&self, who: &str, external_id: &str, text: &str) -> MessageEvent {
        let mut event = self.echo(who, external_id, text);
        event.direction = Direction::In;
        event.participant = Some(Participant::new(who));
        event
    }

    /// Our own message in that conversation, as the platform tells about it.
    pub(crate) fn echo(&self, who: &str, external_id: &str, text: &str) -> MessageEvent {
        let account = AccountRef::Id(self.account);
        let mut event = MessageEvent::new(account, who, external_id, Direction::Out, Utc::now());
        event.text = Some(text.to_owned());
        event
    }

    /// A conversation in which the contact `who` just wrote `hi`.
    pub(crate) async fn greeted(&self, who: &str) -> Uuid {
        let hi = self.from(who, &format!("hi-{who}"), "hi");
        let changes = self.apply(Event::Message(hi)).await.unwrap();
        conversation_of(&changes)
    }

    /// The contact last wrote `hours` ago, as far as is known here.
    pub(crate) async fn last_wrote(&self, conversation: Uuid, hours: i64) {
        self.exec(&format!(
            "UPDATE conversations.conversations SET last_inbound_at = now() - interval '{hours} hours'
              WHERE id = '{conversation}'"
        ))
        .await;
    }

    pub(crate) async fn try_send(
        &self,
        conversation: Uuid,
        new: &NewMessage,
    ) -> Result<(Message, Vec<Change>), ConversationError> {
        let mut tx = self.pool().begin().await.unwrap();
        let sent = self
            .app
            .send(&mut tx, self.scope, conversation, new)
            .await?;
        tx.commit().await.unwrap();
        Ok(sent)
    }

    /// Writes a text and returns the id of the message.
    pub(crate) async fn send(&self, conversation: Uuid, text: &str) -> Uuid {
        let new = write(text, &new_id().to_string());
        self.try_send(conversation, &new).await.unwrap().0.id
    }

    pub(crate) async fn deliver(&self, message: Uuid) -> Option<Duration> {
        let sink = self.sink.as_ref();
        self.app.deliver(self.pool(), sink, message).await.unwrap()
    }

    /// Writes a text that arrives.
    pub(crate) async fn sent(&self, conversation: Uuid, text: &str) -> Uuid {
        let id = self.send(conversation, text).await;
        assert_eq!(self.deliver(id).await, None);
        self.platform.asked();
        id
    }

    /// Does not wait for the time of the next attempt.
    pub(crate) async fn due(&self, message: Uuid) {
        self.exec(&format!(
            "UPDATE conversations.messages SET due_at = now(), remind_at = now() WHERE id = '{message}'"
        ))
        .await;
    }

    pub(crate) async fn message(&self, id: Uuid) -> Message {
        let mut conn = self.conn().await;
        self.app.message(&mut conn, self.scope, id).await.unwrap()
    }

    /// The state of a message in short: its status and why it failed.
    pub(crate) async fn state(&self, id: Uuid) -> (&'static str, &'static str) {
        let message = self.message(id).await;
        let why = message.failure.map_or("", |failure| failure.as_str());
        (message.status.as_str(), why)
    }

    pub(crate) async fn conversation(&self, id: Uuid) -> mod_conversations::Conversation {
        let mut conn = self.conn().await;
        let found = self.app.conversation(&mut conn, self.scope, id).await;
        found.unwrap()
    }
}

pub(crate) fn new_account(channel: &str, provider: &str, external_id: &str) -> NewAccount {
    let mut new = NewAccount::new(channel, provider, external_id);
    new.display_name = Some("Shop".to_owned());
    new
}

/// A text by a person of the team.
pub(crate) fn write(text: &str, key: &str) -> NewMessage {
    NewMessage::new(Draft::text(text), Writer::Person(Uuid::from_u128(1)), key)
}

/// The same, by the assistant.
pub(crate) fn write_ai(text: &str, key: &str) -> NewMessage {
    NewMessage::new(Draft::text(text), Writer::Ai, key)
}

#[track_caller]
pub(crate) fn conversation_of(changes: &[Change]) -> Uuid {
    let id = changes.iter().find_map(|change| match change {
        Change::ConversationUpdated(id) => Some(*id),
        _ => None,
    });
    id.unwrap()
}

#[track_caller]
pub(crate) fn message_of(changes: &[Change]) -> Uuid {
    let id = changes.iter().find_map(|change| match change {
        Change::MessageCreated(id) => Some(*id),
        _ => None,
    });
    id.unwrap()
}

#[track_caller]
pub(crate) fn refusal<T>(result: Result<T, ConversationError>) -> &'static str {
    match result {
        Ok(_) => panic!("was not refused"),
        Err(error) => error.code().1,
    }
}

pub(crate) fn ago(seconds: i64) -> DateTime<Utc> {
    Utc::now() - TimeDelta::seconds(seconds)
}
