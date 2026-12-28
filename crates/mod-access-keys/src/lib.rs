//! Keys with which programs work in a workspace.
//!
//! A person makes a key in their workspace, for the HTTP API, for tools of language models, or for both. It does what
//! it was made for, as far as its creator may still do that: whoever loses a permission takes it from their keys in
//! the same moment, and keys of somebody who may no longer manage keys do not work at all. Every key ends after a year
//! at the latest. Only the hash of its token is stored.
//!
//! [`key_layer`] guards the routes for programs. It counts the calls, refuses what a key may not do and writes one line
//! per call to a log that the workspace can read for [`RETENTION_DAYS`] days. [`refuse_keys`] belongs on all other
//! routes.
//!
//! # Transactions
//!
//! The methods that people cause take a connection of the caller, so that the application can write its own audit
//! entry in the same transaction. After an error the caller rolls back.
//!
//! In a transaction that also calls `mod-tenancy`, that comes first, also when an account or a workspace is deleted:
//! workspaces are locked before keys everywhere.
//!
//! # Left to the application
//!
//! - Routes for people, and the check that somebody may see, rename or revoke keys. [`AccessKeys::create`] checks its
//!   actor itself.
//! - Calling [`AccessKeys::revoke_of`] in `MembershipHooks::on_member_leaving`, [`AccessKeys::delete_workspace`] with
//!   the workspace and [`sweep`] once a day.
//! - `KeyValue::sweep` of the counters, as each key and each unknown network leaves entries every minute.
//! - Presets of permissions: it passes the list behind one.
//! - A `boundary` check of `kit-tenant` that allows this crate to issue grants.
#![cfg_attr(
    feature = "db",
    doc = r#"
# Example

```no_run
use std::sync::Arc;
use axum::{Router, middleware::from_fn_with_state, routing::get};
use kit_db::Db;
use kit_kv::PgKeyValue;
use mod_access_keys::core::KeyFormat;
use mod_access_keys::{AccessKeys, KeyGuard, KeyLimits, KeyPolicy, Surface, key_layer, refuse_keys};
use ports::tenancy::WorkspaceAccessPort;

# fn example(db: Db, tenancy: Arc<dyn WorkspaceAccessPort>, counters: PgKeyValue) -> Option<Router> {
let format = KeyFormat::new("acme")?;
let policy = KeyPolicy {
    format,
    permissions: &["notes.read", "notes.write"],
    manage_keys: "keys.manage",
    max_active: 25,
};
let keys = AccessKeys::new(policy, tenancy).ok()?;
let guard = KeyGuard::new(keys, db, Arc::new(counters), Surface::Api, KeyLimits::default(), "x-real-ip");
let programs = Router::new()
    .route("/api/v1/notes", get(|| async { "[]" }))
    .layer(from_fn_with_state(guard, key_layer));
let people = Router::new()
    .route("/app/notes", get(|| async { "[]" }))
    .layer(from_fn_with_state(format, refuse_keys));
Some(programs.merge(people))
# }
```
"#
)]

pub mod core;

#[cfg(feature = "db")]
mod account;
#[cfg(feature = "db")]
mod error;
#[cfg(feature = "db")]
mod guard;
#[cfg(feature = "db")]
mod keys;
#[cfg(feature = "db")]
mod log;
#[cfg(feature = "db")]
mod messages;

#[cfg(feature = "db")]
pub use db::*;

#[cfg(feature = "db")]
mod db {
    use kit_db::{Migration, ModuleMigrations};
    use kit_tenant::{TableClass, TableEntry};

    pub use crate::error::KeyError;
    pub use crate::guard::{
        CallNote, KeyCaller, KeyGuard, KeyLimits, Note, key_layer, refuse_keys,
    };
    pub use crate::keys::{
        AccessKeys, CreatedKey, DEFAULT_LIFETIME, Key, KeyPolicy, KeyStatus, KeyToken, LIFETIMES,
        MAX_PAGE, NewKey, PolicyError, Surface,
    };
    pub use crate::log::{Call, Outcome, RETENTION_DAYS, Swept, sweep};
    pub use crate::messages::MESSAGES;

    /// Migrations of the schema `access_keys`.
    pub static MIGRATIONS: ModuleMigrations = ModuleMigrations::new(
        "access_keys",
        &[Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        }],
    );

    /// The tables of the module for the application's `kit_tenant::TableRegistry`. A tenant transaction reads none
    /// of them.
    pub const TABLES: &[TableEntry] = &[closed("keys"), closed("calls")];

    const fn closed(table: &'static str) -> TableEntry {
        TableEntry {
            schema: "access_keys",
            table,
            class: TableClass::Global {
                tenant_readable_columns: &[],
            },
        }
    }
}
