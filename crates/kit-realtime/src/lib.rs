//! Live events for the pages of an application, as server-sent events.
//!
//! - **Rooms** are chosen by the server: the application's [`Gate`] says who a client is and what they may hear. A client
//!   never names one.
//! - **Messages** are sent in the transaction of the change ([`send`]), by any process. They reach the streams of all
//!   processes through Postgres `LISTEN/NOTIFY` when it commits, and never if it does not.
//! - **Rights** are looked at again while a stream is open, without prolonging the session, and streams of a user or a
//!   session can be ended at once.
//! - **Losses** are told: whoever read too slowly, or was served by a process that lost its connection, gets `resync`.
//!
//! [`core`] has rooms and messages as plain types and functions.
//!
//! # What a client sees
//!
//! It opens the route with an `EventSource`. Beside the application's events there are:
//!
//! | Event | Data | What to do |
//! |---|---|---|
//! | `ready` | `{"scope": id or null}` | The stream is open: read what the page shows. |
//! | `resync` | `{}` | Events were lost: read it again. |
//! | `scope.switched` | `{"scope": id or null}` | The session works in another scope now: load the page anew. The stream ends. |
//!
//! Nothing is replayed after a lost connection, so events are hints to read something again rather than the only place where
//! it is said. An `EventSource` connects again when a stream ends, but not after an answer other than 200: open a new one
//! then, except after 401.
//!
//! # Left to the application
//!
//! - The [`Gate`], over its own sessions and permissions, and the route. It must not be compressed.
//! - What the events are called and say: ids rather than contents, never a secret.
//! - A connection to Postgres itself for [`Hub::listen`]: a pooler that shares connections between transactions does not
//!   pass notifications on.
#![cfg_attr(
    feature = "server",
    doc = r#"
# Example

```no_run
use std::sync::Arc;
use axum::{Router, http::HeaderMap, routing::get};
use kit_db::{Db, Uuid};
use kit_realtime::{Gate, Hub, HubConfig, core::{Message, Room}, send};
use serde_json::json;

# async fn example(db: Db, gate: Arc<dyn Gate>, scope: Uuid, order: Uuid) -> Result<(), Box<dyn std::error::Error>> {
let config = HubConfig {
    origins: vec!["https://app.example.com".into()],
    ..HubConfig::default()
};
let hub = Hub::new(gate, config);
let listener = hub.listen(&db, async { /* the server's shutdown */ }).await;
let app: Router = Router::new().route(
    "/api/v1/live",
    get(move |headers: HeaderMap| async move { hub.open(&headers).await }),
);

let mut tx = db.pool().begin().await?;
// ... the change itself ...
let paid = Message::new([Room::in_scope(scope, "orders")], "order.paid", &json!({"id": order}))?;
send(&mut tx, &[paid]).await?;
tx.commit().await?;
# Ok(())
# }
```
"#
)]

pub mod core;
#[cfg(feature = "server")]
mod hub;
#[cfg(feature = "server")]
mod line;
#[cfg(feature = "server")]
mod registry;
#[cfg(feature = "server")]
mod send;

#[cfg(feature = "server")]
pub use hub::{Gate, Hub, HubConfig, Visit};
#[cfg(feature = "server")]
pub use send::{send, send_later};
