//! Webhooks: a workspace names addresses that are told what happens in it.
//!
//! - **Endpoints** with the kinds of events they want. Each has a secret that is shown once and can be changed without
//!   losing a message.
//! - **Signed** requests, as Standard Webhooks or with a hex signature over the time and the body.
//! - **Retries** over almost two days: nine attempts, further and further apart.
//! - **Pauses** for an endpoint that fails several times in a row, up to ten minutes. Then one request is made, and when it
//!   arrives the rest follows. So one that does not answer hardly takes time from others. A receiver that turns down single
//!   messages, with 400 or 422 for example, gets no pause.
//! - **Off by itself**: an endpoint that says it is gone is not asked any more, nor is one where nothing arrived for three
//!   days and a message came to its last attempt or a hundred failed.
//! - **A log** of deliveries for 30 days, with the start of each answer; failed ones can be sent again.
//!
//! [`core`] has the rules as plain functions.
//!
//! # What a receiver has to know
//!
//! - The body is `{"id", "type", "timestamp", "data"}`. Any status from 200 to 299 means that it arrived. A redirect is a
//!   failure, and 410 switches the endpoint off.
//! - An event can come twice, always with the same id, and events can come in another order than they happened.
//! - After a change of the secret both sign for 24 hours. With [`Standard`](core::Scheme::Standard) one header has both
//!   signatures; with [`Timestamped`](core::Scheme::Timestamped) the one of the old secret has a header of its own.
//!
//! # Left to the application
//!
//! - Recording events: the module is a `ports::events::EventConsumer`, for `mod-events` or another source.
//! - Routes and permissions. All methods take the workspace and find nothing of others.
//! - Showing the secret once, and telling the team when an endpoint was switched off.
//! - A worker for the queue and the two sweeps, as below.
#![cfg_attr(
    feature = "db",
    doc = r#"
# Example

```no_run
use std::sync::Arc;
use kit_crypto::Key;
use kit_db::sqlx::PgPool;
use kit_egress::{Guard, GuardPolicy};
use kit_jobs::{DueSweep, Worker};
use mod_webhooks_out::{QUEUE, WebhooksOut};

# fn example(pool: PgPool, master: &Key) -> Result<(), Box<dyn std::error::Error>> {
let webhooks = WebhooksOut::new(
    Arc::new(master.derive("webhooks")),
    Arc::new(Guard::new(GuardPolicy::any_public())?),
    &["order.paid", "order.sent"],
);
let sender = webhooks.register(Worker::new(pool.clone()).queues([QUEUE]).concurrency(16));

// Every 30 seconds, by a `kit_jobs::Scheduler`.
let (due, on) = (webhooks.clone(), pool.clone());
let often = DueSweep::new().source("webhooks", move |_| {
    let (due, on) = (due.clone(), on.clone());
    async move { Ok(due.sweep_due(&on).await?) }
});
// Every hour.
let hourly = DueSweep::new().source("old webhooks", move |limit| {
    let (old, on) = (webhooks.clone(), pool.clone());
    async move { Ok(old.prune(&on, limit).await?) }
});
# let _ = (sender, often, hourly);
# Ok(())
# }
```
"#
)]

pub mod core;

#[cfg(feature = "db")]
mod account;
#[cfg(feature = "db")]
mod consumer;
#[cfg(feature = "db")]
mod deliver;
#[cfg(feature = "db")]
mod endpoint;
#[cfg(feature = "db")]
mod error;
#[cfg(feature = "db")]
mod log;
#[cfg(feature = "db")]
mod messages;
#[cfg(feature = "db")]
mod outside;

#[cfg(feature = "db")]
pub use db::*;

#[cfg(feature = "db")]
mod db {
    use std::fmt;
    use std::sync::Arc;

    use kit_db::{Migration, ModuleMigrations};
    use kit_egress::header::{HeaderName, HeaderValue};
    use kit_tenant::{TableClass, TableEntry};

    use crate::core::HeaderNames;

    pub use crate::consumer::FAN_OUT_JOB;
    pub use crate::deliver::{ATTEMPT_LIMIT, Attempt, DELIVER_JOB};
    pub use crate::endpoint::{
        CheckedUrl, Endpoint, EndpointPatch, MAX_DESCRIPTION, MAX_ENDPOINTS, NewEndpoint,
        OffReason, ROTATION_HOURS,
    };
    pub use crate::error::WebhookError;
    pub use crate::log::{Delivery, DeliveryStatus, KEEP_DAYS, MAX_PAGE, TEST_KIND};
    pub use crate::messages::MESSAGES;
    pub use crate::outside::{Answer, SecretVault, Transport};

    /// The queue of the module's jobs.
    pub const QUEUE: &str = "webhooks";

    /// The webhooks of all workspaces. Cheap to clone.
    #[derive(Clone)]
    pub struct WebhooksOut {
        pub(crate) vault: Arc<dyn SecretVault>,
        pub(crate) transport: Arc<dyn Transport>,
        pub(crate) kinds: Arc<[&'static str]>,
        pub(crate) headers: HeaderNames,
        pub(crate) user_agent: Arc<str>,
    }

    impl fmt::Debug for WebhooksOut {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("WebhooksOut")
                .field("kinds", &self.kinds)
                .field("headers", &self.headers)
                .finish_non_exhaustive()
        }
    }

    impl WebhooksOut {
        /// With the kinds of events that an endpoint can choose from.
        #[must_use]
        pub fn new(
            vault: Arc<dyn SecretVault>,
            transport: Arc<dyn Transport>,
            kinds: &[&'static str],
        ) -> Self {
            Self {
                vault,
                transport,
                kinds: kinds.into(),
                headers: HeaderNames::default(),
                user_agent: "webhooks/1".into(),
            }
        }

        /// Other headers for [`Scheme::Timestamped`](crate::core::Scheme::Timestamped).
        ///
        /// # Panics
        ///
        /// When one is no name of a header, or two are the same.
        #[must_use]
        pub fn header_names(mut self, names: HeaderNames) -> Self {
            let all = [names.timestamp, names.signature, names.previous, names.id];
            let mut parsed = Vec::with_capacity(all.len());
            for name in all {
                let header = HeaderName::try_from(name);
                assert!(header.is_ok(), "not the name of a header: {name:?}");
                assert!(
                    !parsed.contains(&header.ok()),
                    "the header {name} is there twice"
                );
                parsed.push(HeaderName::try_from(name).ok());
            }
            self.headers = names;
            self
        }

        /// The `User-Agent` of the requests, by which a receiver knows the application.
        ///
        /// # Panics
        ///
        /// When it cannot be the value of a header.
        #[must_use]
        pub fn user_agent(mut self, name: impl Into<Arc<str>>) -> Self {
            self.user_agent = name.into();
            let valid = HeaderValue::from_str(&self.user_agent).is_ok();
            assert!(valid, "not a user agent: {:?}", self.user_agent);
            self
        }

        /// The kinds of events that an endpoint can choose from.
        #[must_use]
        pub fn kinds(&self) -> &[&'static str] {
            &self.kinds
        }

        pub(crate) fn knows(&self, kind: &str) -> bool {
            self.kinds.contains(&kind)
        }
    }

    /// Migrations of the schema `webhooks_out`. The module also needs those of `kit-jobs`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "webhooks_out",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    /// The tables of the module for the application's `kit_tenant::TableRegistry`. A tenant transaction reads none
    /// of them.
    pub const TABLES: &[TableEntry] = &[
        closed("endpoints"),
        closed("messages"),
        closed("deliveries"),
        closed("rate_limits"),
    ];

    const fn closed(table: &'static str) -> TableEntry {
        TableEntry {
            schema: "webhooks_out",
            table,
            class: TableClass::Global {
                tenant_readable_columns: &[],
            },
        }
    }
}
