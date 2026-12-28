//! Webhooks of other services: what they send is checked, stored once, and handled by a job.
//!
//! - **Checked** as the service signs: [an HMAC of the body, a secret token, or a signature with a
//!   time](core::Verify), with several secrets while they change.
//! - **Stored before the answer.** A service hears 200 once the event is safe, however long its handling takes.
//! - **Once**, by the id that the service gave it. An event that comes again is answered with 200 and dropped, or tried
//!   again if it had failed.
//! - **Handled in a transaction** that also marks it as done: what a [`Handler`] writes with the connection it gets happens
//!   exactly once.
//! - **Tried again** when it fails, eight attempts in about six minutes, then kept for somebody to look at.
//! - **Cheap to refuse**: a forged request costs an HMAC for each secret, and never shuts out the real sender. Whether the
//!   secret has changed is asked once in a second at most, for all of them together.
//!
//! [`core`] has the checks as plain functions.
//!
//! # Left to the application
//!
//! - The route. It has to pass on the body as it came, byte for byte, with a limit for its size: a limit of axum's
//!   `DefaultBodyLimit` or the one of the server.
//! - Finding who a webhook is for, and reading the events in a body: a [`Source`] for each service.
//! - A worker for [`QUEUE`] and the two sweeps, as below.
#![cfg_attr(
    feature = "server",
    doc = r#"
# Example

```no_run
use std::sync::Arc;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use kit_db::sqlx::PgPool;
use kit_http::ApiError;
use kit_jobs::{DueSweep, Worker};
use kit_webhook_in::{Handler, Inbox, Intake, Limits, QUEUE, Source};

async fn receive(
    State(intake): State<Intake>,
    Path(bot): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let client = kit_http::client_ip(&headers, "x-real-ip");
    intake.accept(&bot, &client, &headers, &body).await?;
    Ok(StatusCode::OK)
}

# fn example(pool: PgPool, bots: Arc<dyn Source>, updates: Arc<dyn Handler>) {
let intake = Intake::new(pool.clone(), "telegram", bots, Limits::default());
let inbox = Inbox::new().handler("telegram", updates);
let worker = inbox.register(Worker::new(pool.clone()).queues([QUEUE]));

// Every 30 seconds, by a `kit_jobs::Scheduler`.
let (due, on) = (inbox.clone(), pool.clone());
let often = DueSweep::new().source("webhooks in", move |limit| {
    let (due, on) = (due.clone(), on.clone());
    async move { Ok(due.sweep_due(&on, limit).await?) }
});
// Every hour.
let hourly = DueSweep::new().source("old webhooks in", move |limit| {
    let (old, on) = (inbox.clone(), pool.clone());
    async move { Ok(old.prune(&on, limit).await?) }
});
# let _ = (receive, intake, worker, often, hourly);
# }
```
"#
)]

pub mod core;

#[cfg(feature = "server")]
mod front;
#[cfg(feature = "server")]
mod inbox;
#[cfg(feature = "server")]
mod intake;
#[cfg(feature = "server")]
mod store;

#[cfg(feature = "server")]
pub use server::*;

#[cfg(feature = "server")]
mod server {
    use kit_db::{Migration, ModuleMigrations};
    use kit_tenant::{TableClass, TableEntry};

    pub use crate::inbox::{
        FailedEvent, Handled, Handler, Inbox, KEEP_DAYS, MAX_ATTEMPTS, MAX_PAGE, PROCESS_JOB,
        RawEvent, UNREADY_FOR,
    };
    pub use crate::intake::{
        Intake, IntakeError, Limits, Malformed, NewEvent, Source, Subject, Then,
    };
    pub use crate::store::Accepted;

    /// The queue of the jobs.
    pub const QUEUE: &str = "webhook_in";

    /// Migrations of the schema `webhook_in`. The crate also needs those of `kit-jobs`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "webhook_in",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    /// The table for the application's `kit_tenant::TableRegistry`. A tenant transaction does not read it.
    pub const TABLES: &[TableEntry] = &[TableEntry {
        schema: "webhook_in",
        table: "events",
        class: TableClass::Internal,
    }];
}
