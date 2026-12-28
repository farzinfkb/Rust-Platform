//! Database layer shared by every module: Postgres pool, per-module forward-only migrations,
//! UUIDv7 ids and (behind the `testing` feature) a throwaway-database test harness.
//!
//! Money is deliberately not handled here.

mod batches;
mod db;
mod error;
mod id;
pub mod jalali;
pub mod like;
pub mod listen;
mod migrate;
pub mod ratelimit;
mod redact;
pub mod report_range;
pub mod reseal;
#[cfg(feature = "testing")]
pub mod testing;

pub use batches::{Batched, Batches, delete_older_than};
pub use db::{DEFAULT_DATABASE_URL, Db, SessionTimeouts, database_url};
pub use error::{Error, Result, is_unique_violation};
pub use id::new_id;
pub use migrate::{
    Baseline, MigrateOptions, Migration, ModuleMigrations, NO_TRANSACTION, migrate, migrate_with,
};
pub use redact::{Redacted, describe};

/// Re-exported so modules use exactly the sqlx version this crate was built against.
pub use sqlx;
pub use uuid::Uuid;
