//! Conversations with one person at a time, and comments under posts, on any channel.
//!
//! An application turns what a platform tells it into events, and this module stores each of them once, however often
//! and in whatever order they come. What the team writes is stored first and then sent by a job. A message is not sent
//! twice: when nobody knows whether it arrived, the platform is asked, or drops the second copy, or somebody of the
//! team has to look. [`core`] has these rules as plain functions.
//!
//! Contacts belong to another module, behind `ports::contacts::ContactsPort`. Groups are no part of this.
//!
//! # Transactions
//!
//! Methods that take a connection run in the transaction of the caller and return what is different, by id, for the
//! application to announce after the commit. After an error the caller rolls back. The delivery has transactions of its
//! own and tells a `ChangeSink` inside them.
//!
//! The order of locks is: the comment, the person at an account, the conversation, the message, and last the contact,
//! which the port locks when it notes an activity. A module that moves the rows of a contact takes the locks of its
//! identities first, in the order of [`core::sender_lock_key`], then those of its conversations, and then the contact.
//! For somebody new the port gives a contact that no transaction is moving or deleting: it locks the row it returns.
//!
//! # Left to the application
//!
//! - Routes, and the check that somebody may read and answer. All methods take the workspace and find nothing of
//!   others.
//! - Turning events of a platform into those of this module, and applying one again later that was not ready.
//! - The credentials of the accounts, which its providers find by the id of the account.
//! - Running the job and the reminder, as below.
#![cfg_attr(
    feature = "db",
    doc = r#"
# Example

```no_run
use std::sync::Arc;
use std::time::Duration;
use kit_db::sqlx::PgPool;
use kit_jobs::{DueSweep, Worker};
use mod_conversations::core::{ReplyWindow, TextLimits, Then};
use mod_conversations::{ChangeSink, Channel, ChannelProvider, Conversations};
use ports::contacts::ContactsPort;

# fn example(pool: PgPool, chat: Arc<dyn ChannelProvider>, contacts: Arc<dyn ContactsPort>, sink: Arc<dyn ChangeSink>)
# -> Worker {
let day = Duration::from_secs(24 * 3600);
let window = ReplyWindow::Rolling { open: day, then: Then::Person(7 * day) };
let limits = TextLimits { text: 1000, caption: 1000 };
let channels = vec![Channel::new("chat", "chat-api", window, limits).adapter(chat)];
let conversations = Conversations::new(channels, contacts);

let worker = conversations.register(Worker::new(pool.clone()), sink);
let sweep = DueSweep::new().source("conversations", move |limit| {
    let (conversations, pool) = (conversations.clone(), pool.clone());
    async move { Ok(conversations.remind(&pool, limit).await?) }
});
// Every minute, by a `kit_jobs::Scheduler`.
sweep.register("sweep", worker)
# }
```
"#
)]

pub mod core;

#[cfg(feature = "db")]
mod accounts;
#[cfg(feature = "db")]
mod apply;
#[cfg(feature = "db")]
mod comments;
#[cfg(feature = "db")]
mod contacts;
#[cfg(feature = "db")]
mod deliver;
#[cfg(feature = "db")]
mod error;
#[cfg(feature = "db")]
mod event;
#[cfg(feature = "db")]
mod messages;
#[cfg(feature = "db")]
mod outbound;
#[cfg(feature = "db")]
mod people;
#[cfg(feature = "db")]
mod provider;
#[cfg(feature = "db")]
mod queries;
#[cfg(feature = "db")]
mod record;

#[cfg(feature = "db")]
pub use db::*;

#[cfg(feature = "db")]
mod db {
    use std::fmt;
    use std::sync::Arc;

    use chrono::{DateTime, Utc};
    use kit_db::{Migration, ModuleMigrations};
    use kit_tenant::{TableClass, TableEntry};
    use ports::contacts::ContactsPort;

    use crate::core::{Window, WindowState};

    pub use crate::accounts::{Account, NewAccount};
    pub use crate::comments::{Comment, CommentFilter, CommentThread};
    pub use crate::deliver::ChangeSink;
    pub use crate::error::ConversationError;
    pub use crate::event::{
        AccountRef, Arrival, Change, ChangedBy, CommentEvent, DeleteEvent, EditEvent, Event,
        MessageEvent, Participant, Post, StatusEvent,
    };
    pub use crate::messages::MESSAGES;
    pub use crate::outbound::{DELIVER_JOB, NewMessage, Writer};
    pub use crate::provider::{
        Channel, ChannelProvider, Outgoing, Quoted, Revision, SendError, Target,
    };
    pub use crate::queries::{
        Assignee, Conversation, ConversationFilter, ConversationPatch, MAX_PAGE,
        MAX_SEARCH_CONTACTS, Message, Ordering, Page, Search,
    };

    /// The conversations of all workspaces. Cheap to clone.
    #[derive(Clone)]
    pub struct Conversations {
        channels: Arc<[Channel]>,
        pub(crate) contacts: Arc<dyn ContactsPort>,
    }

    impl fmt::Debug for Conversations {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Conversations")
                .field("channels", &self.channels)
                .finish_non_exhaustive()
        }
    }

    impl Conversations {
        /// With these channels. Of two for one channel and provider the first counts. Events of an account whose
        /// channel is not among them are stored, and nothing can be sent there.
        #[must_use]
        pub fn new(channels: Vec<Channel>, contacts: Arc<dyn ContactsPort>) -> Self {
            Self {
                channels: channels.into(),
                contacts,
            }
        }

        fn channel(&self, channel: &str, provider: &str) -> Option<&Channel> {
            let mut channels = self.channels.iter();
            channels.find(|entry| entry.channel == channel && entry.provider == provider)
        }

        pub(crate) fn has_numbers(&self, channel: &str, provider: &str) -> bool {
            self.channel(channel, provider)
                .is_some_and(|entry| entry.numbers)
        }

        /// Names and providers of the channels whose ids are phone numbers.
        pub(crate) fn numbered(&self) -> (Vec<&str>, Vec<&str>) {
            let entries = self.channels.iter().filter(|entry| entry.numbers);
            entries
                .map(|entry| (&*entry.channel, &*entry.provider))
                .unzip()
        }

        pub(crate) fn sender(
            &self,
            channel: &str,
            provider: &str,
        ) -> Option<(&Channel, &dyn ChannelProvider)> {
            let entry = self.channel(channel, provider)?;
            Some((entry, entry.adapter.as_deref()?))
        }

        pub(crate) fn window_at(
            &self,
            channel: &str,
            provider: &str,
            last_inbound: Option<DateTime<Utc>>,
            now: DateTime<Utc>,
        ) -> Window {
            let closed = Window {
                state: WindowState::Closed,
                until: None,
            };
            self.channel(channel, provider)
                .map_or(closed, |entry| entry.window.at(last_inbound, now))
        }
    }

    /// Migrations of the schema `conversations`. The delivery also needs those of `kit-jobs`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "conversations",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    /// The tables of the module for the application's `kit_tenant::TableRegistry`. A tenant transaction reads none
    /// of them.
    pub const TABLES: &[TableEntry] = &[
        closed("channel_accounts"),
        closed("identities"),
        closed("conversations"),
        closed("messages"),
        closed("comments"),
    ];

    const fn closed(table: &'static str) -> TableEntry {
        TableEntry {
            schema: "conversations",
            table,
            class: TableClass::Global {
                tenant_readable_columns: &[],
            },
        }
    }
}
