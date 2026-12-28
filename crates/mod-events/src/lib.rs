//! What happens in a workspace, for whoever wants to know.
//!
//! - **Record** an event in the transaction of the change: both are there or neither.
//! - **Consumers** say what they want to hear of. An event that nobody wants is not kept, so a workspace without
//!   webhooks and programs costs nothing. Those that want one get it in the same transaction and can enqueue a job there.
//! - **Feed**: public events in order, after a cursor, for programs that ask instead of being told. No event is skipped,
//!   however long the transaction took that wrote it.
//! - **Repeats** left out: an event that says the same as the last one about its subject is not recorded.
//!
//! [`core`] has the rules as plain functions.
//!
//! # The feed
//!
//! Events are committed in another order than they are written. A reader that remembers the last number would never see
//! one that has a smaller number and comes later. So an event gets its place when it is read for the first time, and
//! only committed ones do: what comes later has a later place. Readers of one workspace take turns for that moment.
//!
//! # Left to the application
//!
//! - Which kinds there are, and what each tells. The data is what a receiver outside may see, never a secret.
//! - A consumer that wants all public kinds while some key may read the feed. Without one nothing is kept for it.
//! - Routes and permissions. All methods take the workspace and find nothing of others.
//! - Running [`prune`](Events::prune), and [`forget`](Events::forget) when somebody's data is deleted.
#![cfg_attr(
    feature = "db",
    doc = r#"
# Example

```no_run
use std::sync::Arc;
use kit_db::sqlx::PgPool;
use kit_jobs::{DueSweep, Worker};
use kit_tenant::ScopeId;
use mod_events::{Events, core::EventType};
use ports::events::EventConsumer;
use serde_json::json;

# async fn example(pool: PgPool, scope: ScopeId, webhooks: Arc<dyn EventConsumer>, worker: Worker)
#     -> Result<Worker, Box<dyn std::error::Error>> {
let events = Events::new(&[
    EventType::public("order.paid"),
    EventType::internal("order.flagged"),
])
.consumer(webhooks);

let mut tx = pool.begin().await?;
// ... the change itself ...
events.record(&mut tx, scope, "order.paid", None, json!({"number": 17})).await?;
tx.commit().await?;

let sweep = DueSweep::new().source("old events", move |limit| {
    let (events, pool) = (events.clone(), pool.clone());
    async move { Ok(events.prune(&pool, limit).await?) }
});
// Every hour, by a `kit_jobs::Scheduler`.
# Ok(
sweep.register("sweep", worker)
# )
# }
```
"#
)]

pub mod core;

#[cfg(feature = "db")]
mod error;
#[cfg(feature = "db")]
mod feed;
#[cfg(feature = "db")]
mod record;

#[cfg(feature = "db")]
pub use db::*;

#[cfg(feature = "db")]
mod db {
    use std::fmt;
    use std::sync::Arc;
    use std::time::Duration;

    use kit_db::{Migration, ModuleMigrations};
    use kit_tenant::{TableClass, TableEntry};
    use ports::events::EventConsumer;

    use crate::core::{EventType, kind_is_valid};

    pub use crate::error::EventsError;
    pub use crate::feed::{Feed, FeedEvent, MAX_PAGE};
    pub use crate::record::Change;

    /// How long events are kept when nothing else is said.
    pub const DEFAULT_KEEP: Duration = Duration::from_hours(7 * 24);

    /// The events of all workspaces. Cheap to clone.
    #[derive(Clone)]
    pub struct Events {
        pub(crate) types: Arc<[EventType]>,
        pub(crate) consumers: Vec<Arc<dyn EventConsumer>>,
        pub(crate) keep: Duration,
    }

    impl fmt::Debug for Events {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Events")
                .field("types", &self.types)
                .field("consumers", &self.consumers.len())
                .field("keep", &self.keep)
                .finish()
        }
    }

    impl Events {
        /// With these kinds of events.
        ///
        /// # Panics
        ///
        /// When a name is not [valid](kind_is_valid) or comes twice.
        #[must_use]
        pub fn new(types: &[EventType]) -> Self {
            for (nth, one) in types.iter().enumerate() {
                assert!(
                    kind_is_valid(one.kind),
                    "not a kind of event: {:?}",
                    one.kind
                );
                let twice = types[..nth].iter().any(|other| other.kind == one.kind);
                assert!(!twice, "the kind {} is there twice", one.kind);
            }
            Self {
                types: types.into(),
                consumers: Vec::new(),
                keep: DEFAULT_KEEP,
            }
        }

        /// Somebody who wants to hear of events.
        #[must_use]
        pub fn consumer(mut self, consumer: Arc<dyn EventConsumer>) -> Self {
            self.consumers.push(consumer);
            self
        }

        /// How long events are kept: as long as a program may stay away without missing any. Repeats are known for as
        /// long.
        #[must_use]
        pub fn keep(mut self, keep: Duration) -> Self {
            self.keep = keep;
            self
        }

        /// The kinds that may leave the application, for the settings of webhooks and the documentation of the API.
        pub fn public_kinds(&self) -> impl Iterator<Item = &'static str> {
            self.types
                .iter()
                .filter(|one| one.public)
                .map(|one| one.kind)
        }
    }

    /// Migrations of the schema `events`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "events",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    /// The tables of the module for the application's `kit_tenant::TableRegistry`. A tenant transaction reads none
    /// of them.
    pub const TABLES: &[TableEntry] = &[closed("events"), closed("fingerprints")];

    const fn closed(table: &'static str) -> TableEntry {
        TableEntry {
            schema: "events",
            table,
            class: TableClass::Global {
                tenant_readable_columns: &[],
            },
        }
    }
}
