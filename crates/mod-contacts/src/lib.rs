//! Contacts: the people behind the messages of several channels, one entry for each person.
//!
//! - **Merge** two contacts that are one person, and undo it for half a year. The one that was merged comes back with its
//!   id and all that belongs to it.
//! - **Split** an identity off that turned out to be somebody else.
//! - **Suggestions** who may be the same person, from numbers, addresses, names and messages. Nothing is merged on its
//!   own: a person decides, and "these are two people" stays true through later merges.
//! - Tags, notes and a history of all these decisions.
//!
//! [`core`] has the rules as plain functions.
//!
//! What belongs to a contact can be in any module: whatever has a `contact_id` is registered as a
//! `ports::contacts::FollowsContact` and moves with a merge. The channels are behind
//! `ports::contacts::ContactChannels`, which `mod-conversations` implements. Without channels, contacts are merged all
//! the same and there is nothing to split.
//!
//! # Transactions
//!
//! Methods that take a connection run in the transaction of the caller and return what is different, for the application
//! to announce after the commit. After an error the caller rolls back.
//!
//! Merge, undo, split and the deletion of a contact take locks in this order: the senders, the conversations, the
//! contacts by id. Whoever holds a later one must not call them. A sender who writes during a merge waits, and the
//! message lands at the contact that stays. [`ContactError::Changed`] means that the same call can work when it is made
//! again.
//!
//! # Left to the application
//!
//! - Routes and permissions. All methods take the workspace and find nothing of others.
//! - Fields of its own, which it names with their [`MergeRule`](core::MergeRule), and the check of their values.
//! - Telling its clients what changed.
//! - Running the job, the sweep and the deletion of old snapshots, as below.
//! - An import that writes into the tables: `name_key`, `phone_digits` and `email_key` are what the functions of these
//!   names in [`core`] return.
#![cfg_attr(
    feature = "db",
    doc = r#"
# Example

```no_run
use std::sync::Arc;
use kit_db::sqlx::PgPool;
use kit_jobs::{DueSweep, Worker};
use mod_contacts::Contacts;
use mod_contacts::core::{ExtraField, MergeRule};
use mod_conversations::{Channel, Conversations};
use ports::contacts::FollowTable;

# fn example(pool: PgPool, channels: Vec<Channel>) -> Worker {
let contacts = Contacts::new(vec![ExtraField::new("company", MergeRule::Choice)]);
let conversations = Conversations::new(channels, Arc::new(contacts.clone()));
let contacts = contacts
    .channels(Arc::new(conversations))
    .follower(FollowTable::new("orders", "shop.orders").shared());

let worker = contacts.register(Worker::new(pool.clone()));
let sweep = DueSweep::new().source("contact snapshots", move |limit| {
    let (contacts, pool) = (contacts.clone(), pool.clone());
    async move { Ok(contacts.prune_snapshots(&pool, limit).await?) }
});
// Every day, by a `kit_jobs::Scheduler`.
sweep.register("sweep", worker)
# }
```
"#
)]

pub mod core;

#[cfg(feature = "db")]
mod account;
#[cfg(feature = "db")]
mod contact;
#[cfg(feature = "db")]
mod error;
#[cfg(feature = "db")]
mod history;
#[cfg(feature = "db")]
mod labels;
#[cfg(feature = "db")]
mod matching;
#[cfg(feature = "db")]
mod merge;
#[cfg(feature = "db")]
mod messages;
#[cfg(feature = "db")]
mod port;
#[cfg(feature = "db")]
mod split;
#[cfg(feature = "db")]
mod suggestions;
#[cfg(feature = "db")]
mod undo;

#[cfg(feature = "db")]
pub use db::*;

#[cfg(feature = "db")]
mod db {
    use std::fmt;
    use std::sync::Arc;

    use kit_db::{Migration, ModuleMigrations};
    use kit_tenant::{TableClass, TableEntry};
    use ports::contacts::{ContactChannels, FollowTable, FollowsContact};

    use crate::core::ExtraField;

    pub use crate::contact::{
        Contact, ContactFilter, ContactPatch, MAX_NAME_CHARS, MAX_PAGE, Page,
    };
    pub use crate::error::ContactError;
    pub use crate::history::{Actor, ContactEvent, EventKind};
    pub use crate::labels::{ContactTag, MAX_NOTE_CHARS, MAX_TAGS, Note, Tag, TagCount};
    pub use crate::matching::MATCH_JOB;
    pub use crate::merge::{MergeOptions, Merged};
    pub use crate::messages::MESSAGES;
    pub use crate::split::{Split, SplitOptions};
    pub use crate::suggestions::{Suggested, Suggestion, SuggestionCounts};
    pub use crate::undo::Undone;

    /// The contacts of all workspaces. Cheap to clone.
    #[derive(Clone)]
    pub struct Contacts {
        pub(crate) extra: Arc<[ExtraField]>,
        pub(crate) channels: Option<Arc<dyn ContactChannels>>,
        pub(crate) followers: Vec<Arc<dyn FollowsContact>>,
    }

    impl fmt::Debug for Contacts {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let followers: Vec<_> = self.followers.iter().map(|one| one.name()).collect();
            f.debug_struct("Contacts")
                .field("extra", &self.extra)
                .field("channels", &self.channels.is_some())
                .field("followers", &followers)
                .finish()
        }
    }

    impl Contacts {
        /// With these fields of the application. This much is a `ports::contacts::ContactsPort`; to merge and split it
        /// needs the [`channels`](Self::channels) and [followers](Self::follower), too.
        #[must_use]
        pub fn new(extra: Vec<ExtraField>) -> Self {
            Self {
                extra: extra.into(),
                channels: None,
                followers: vec![FollowTable::new("notes", "contacts.notes").shared()],
            }
        }

        /// The channels over which contacts write, and what follows contacts there.
        ///
        /// # Panics
        ///
        /// As [`follower`](Self::follower).
        #[must_use]
        pub fn channels(mut self, channels: Arc<dyn ContactChannels>) -> Self {
            let followers = channels.followers();
            self.channels = Some(channels);
            followers.into_iter().fold(self, Self::follower)
        }

        /// Rows of another module that move with a contact.
        ///
        /// # Panics
        ///
        /// When something with this name is there already.
        #[must_use]
        pub fn follower(mut self, follower: Arc<dyn FollowsContact>) -> Self {
            let name = follower.name();
            let taken = self.followers.iter().any(|other| other.name() == name);
            assert!(!taken, "two followers with the name {name}");
            self.followers.push(follower);
            self
        }
    }

    /// Migrations of the schema `contacts`. The module also needs those of `kit-jobs`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "contacts",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    /// The tables of the module for the application's `kit_tenant::TableRegistry`. A tenant transaction reads none
    /// of them.
    pub const TABLES: &[TableEntry] = &[
        closed("contacts"),
        closed("tags"),
        closed("contact_tags"),
        closed("notes"),
        closed("events"),
        closed("suggestions"),
    ];

    const fn closed(table: &'static str) -> TableEntry {
        TableEntry {
            schema: "contacts",
            table,
            class: TableClass::Global {
                tenant_readable_columns: &[],
            },
        }
    }
}
