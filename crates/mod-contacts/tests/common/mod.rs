//! A workspace with contacts and the real conversations: a chat, and a channel where people are phone numbers.

#![allow(dead_code, reason = "each test binary uses a part of the helpers")]

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, TimeDelta, Utc};
use kit_db::sqlx::{self, AssertSqlSafe, PgConnection, PgPool, Postgres, pool::PoolConnection};
use kit_db::testing::TestDb;
use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use mod_contacts::core::{ExtraField, MergeRule};
use mod_contacts::{
    Actor, Contact, ContactError, ContactPatch, Contacts, MIGRATIONS, MergeOptions, Merged, Split,
    SplitOptions, Suggested, Suggestion, Undone,
};
use mod_conversations::core::{Direction, ReplyWindow, TextLimits};
use mod_conversations::{
    AccountRef, Arrival, Channel, Conversations, Event, MessageEvent, NewAccount, Participant,
};
use ports::contacts::{ContactChannels, FollowTable};
use serde_json::json;

pub(crate) const PERSON: Uuid = Uuid::from_u128(1);
pub(crate) const BY: Actor = Actor::User(PERSON);

pub(crate) struct World {
    pub(crate) test: TestDb,
    pub(crate) app: Contacts,
    pub(crate) inbox: Conversations,
    pub(crate) scope: ScopeId,
    /// The account of the chat.
    pub(crate) chat: Uuid,
    /// The account of the channel with numbers.
    pub(crate) phone: Uuid,
}

pub(crate) fn now() -> DateTime<Utc> {
    SystemTime::now().into()
}

pub(crate) fn ago(minutes: i64) -> DateTime<Utc> {
    now() - TimeDelta::minutes(minutes)
}

fn extra() -> Vec<ExtraField> {
    vec![
        ExtraField::new("company", MergeRule::Choice),
        ExtraField::new("assistant", MergeRule::Stricter(&["free", "asks", "off"])),
    ]
}

impl World {
    pub(crate) async fn new() -> Self {
        let test = TestDb::new(&[&MIGRATIONS, &mod_conversations::MIGRATIONS]).await;
        let pool = test.db().pool();
        kit_jobs::migrate(pool).await.unwrap();
        sqlx::raw_sql(
            "CREATE SCHEMA shop;
             CREATE TABLE shop.orders (id uuid PRIMARY KEY, scope_id uuid, contact_id uuid)",
        )
        .execute(pool)
        .await
        .unwrap();
        let limits = TextLimits {
            text: 1000,
            caption: 1000,
        };
        let channels = vec![
            Channel::new("chat", "api", ReplyWindow::Always, limits),
            Channel::new("phone", "api", ReplyWindow::Always, limits).phone_numbers(),
        ];
        let base = Contacts::new(extra());
        let inbox = Conversations::new(channels, Arc::new(base.clone()));
        let app = base
            .channels(Arc::new(inbox.clone()))
            .follower(FollowTable::new("orders", "shop.orders").shared());
        let scope = ScopeId::from_uuid(new_id());
        let mut world = Self {
            test,
            app,
            inbox,
            scope,
            chat: Uuid::nil(),
            phone: Uuid::nil(),
        };
        world.chat = world.connect("chat").await;
        world.phone = world.connect("phone").await;
        world
    }

    async fn connect(&self, channel: &str) -> Uuid {
        let new = NewAccount::new(channel, "api", format!("our-{channel}"));
        let mut conn = self.conn().await;
        let account = self.inbox.connect_account(&mut conn, self.scope, &new);
        account.await.unwrap().id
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

    /// Whose a row is.
    pub(crate) async fn owner(&self, table: &str, id: Uuid) -> Uuid {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT contact_id FROM {table} WHERE id = '{id}'"
        )))
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    /// Does something in a transaction, which is gone after an error.
    pub(crate) async fn tx<T>(
        &self,
        work: impl AsyncFnOnce(&mut PgConnection) -> Result<T, ContactError>,
    ) -> Result<T, ContactError> {
        let mut tx = self.pool().begin().await.unwrap();
        let done = work(&mut tx).await?;
        tx.commit().await.unwrap();
        Ok(done)
    }

    pub(crate) async fn make(&self, patch: &ContactPatch) -> Uuid {
        let made = self
            .tx(async |conn| self.app.create(conn, self.scope, patch).await)
            .await;
        made.unwrap().id
    }

    pub(crate) async fn named(&self, name: &str) -> Uuid {
        self.make(&named(name)).await
    }

    pub(crate) async fn change(&self, contact: Uuid, patch: &ContactPatch) -> Contact {
        self.tx(async |conn| self.app.update(conn, self.scope, contact, patch).await)
            .await
            .unwrap()
    }

    pub(crate) async fn contact(&self, id: Uuid) -> Contact {
        let mut conn = self.conn().await;
        self.app.get(&mut conn, self.scope, id).await.unwrap()
    }

    pub(crate) async fn is_there(&self, id: Uuid) -> bool {
        self.count(&format!("contacts.contacts WHERE id = '{id}'"))
            .await
            == 1
    }

    pub(crate) async fn order(&self, contact: Uuid) -> Uuid {
        let id = new_id();
        let scope = self.scope.as_uuid();
        self.exec(&format!(
            "INSERT INTO shop.orders VALUES ('{id}', '{scope}', '{contact}')"
        ))
        .await;
        id
    }

    /// `who` writes to an account.
    pub(crate) fn message(&self, account: Uuid, who: &str, text: &str) -> MessageEvent {
        let account = AccountRef::Id(account);
        let id = new_id().to_string();
        let mut event = MessageEvent::new(account, who, id, Direction::In, now());
        event.participant = Some(Participant::new(who));
        event.text = Some(text.to_owned());
        event
    }

    /// Somebody writes from a phone number, for which the channel vouches.
    pub(crate) fn by_number(&self, digits: &str) -> MessageEvent {
        let mut event = self.message(self.phone, digits, "hi");
        if let Some(who) = &mut event.participant {
            who.phone = Some(format!("+{digits}"));
        }
        event
    }

    pub(crate) async fn arrives(&self, event: MessageEvent) {
        let mut tx = self.pool().begin().await.unwrap();
        let event = Event::Message(event);
        let told = Arrival::Told(now());
        let done = self.inbox.apply(&mut tx, self.scope, &event, told).await;
        done.unwrap();
        tx.commit().await.unwrap();
    }

    /// `who` wrote in the chat: their contact.
    pub(crate) async fn writes(&self, who: &str) -> Uuid {
        self.arrives(self.message(self.chat, who, "hi")).await;
        self.contact_of(who).await
    }

    pub(crate) async fn contact_of(&self, who: &str) -> Uuid {
        self.find("contact_id", "identities", who).await
    }

    pub(crate) async fn identity_of(&self, who: &str) -> Uuid {
        self.find("id", "identities", who).await
    }

    pub(crate) async fn conversation_of(&self, who: &str) -> Uuid {
        self.find("id", "conversations", who).await
    }

    async fn find(&self, what: &str, table: &str, who: &str) -> Uuid {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {what} FROM conversations.{table} WHERE external_id = '{who}'"
        )))
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    pub(crate) async fn try_merge(
        &self,
        source: Uuid,
        into: Uuid,
        options: &MergeOptions,
    ) -> Result<Merged, ContactError> {
        self.tx(async |conn| {
            self.app
                .merge(conn, self.scope, source, into, options, BY)
                .await
        })
        .await
    }

    pub(crate) async fn merge(&self, source: Uuid, into: Uuid) -> Merged {
        let options = MergeOptions::default();
        self.try_merge(source, into, &options).await.unwrap()
    }

    pub(crate) async fn try_undo(&self, event: Uuid) -> Result<Undone, ContactError> {
        self.tx(async |conn| self.app.undo_merge(conn, self.scope, event, BY).await)
            .await
    }

    pub(crate) async fn try_split(
        &self,
        contact: Uuid,
        identity: Uuid,
        options: &SplitOptions,
    ) -> Result<Split, ContactError> {
        self.tx(async |conn| {
            self.app
                .split(conn, self.scope, contact, identity, options, BY)
                .await
        })
        .await
    }

    /// Runs the search for one contact, after a message of it.
    pub(crate) async fn matched(&self, contact: Uuid, message: Option<Uuid>) -> Vec<Suggested> {
        let mut payload = json!({"scope": self.scope.as_uuid(), "contact": contact});
        if let Some(message) = message {
            payload["message"] = json!(message);
        }
        self.app.run_match(self.pool(), payload).await.unwrap()
    }

    /// Everything open.
    pub(crate) async fn open(&self) -> Vec<Suggestion> {
        let mut conn = self.conn().await;
        let list = self
            .app
            .suggestions(&mut conn, self.scope, None, None, 100)
            .await;
        list.unwrap().items
    }

    /// Somebody says that these two are one person.
    pub(crate) async fn hint(&self, one: Uuid, other: Uuid) -> Suggested {
        self.tx(async |conn| {
            self.app
                .hint(conn, self.scope, (one, other), PERSON, None)
                .await
        })
        .await
        .unwrap()
    }

    pub(crate) async fn dismiss(&self, suggestion: Uuid) -> bool {
        self.tx(async |conn| {
            self.app
                .dismiss_suggestion(conn, self.scope, suggestion, BY)
                .await
        })
        .await
        .unwrap()
        .1
    }

    /// The channels, as the module of contacts sees them.
    pub(crate) fn channels(&self) -> &dyn ContactChannels {
        &self.inbox
    }
}

pub(crate) fn named(name: &str) -> ContactPatch {
    ContactPatch {
        display_name: Some(name.to_owned()),
        ..ContactPatch::default()
    }
}

pub(crate) fn with_phone(name: &str, phone: &str) -> ContactPatch {
    ContactPatch {
        phone: Some(Some(phone.to_owned())),
        ..named(name)
    }
}

#[track_caller]
pub(crate) fn refusal<T>(result: Result<T, ContactError>) -> String {
    match result {
        Ok(_) => panic!("was not refused"),
        Err(error) => error.code().1.to_owned(),
    }
}

/// Long enough for whatever a test waits for.
pub(crate) const LONG: Duration = Duration::from_secs(60);
