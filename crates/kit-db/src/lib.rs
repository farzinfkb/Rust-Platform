//! Database layer shared by every module: Postgres pool, per-module forward-only migrations,
//! UUIDv7 ids and (behind the `testing` feature) a throwaway-database test harness.
//!
//! Money is deliberately not handled here.

mod db;
mod error;
mod id;
pub mod jalali;
mod migrate;
pub mod ratelimit;
pub mod report_range;
#[cfg(feature = "testing")]
pub mod testing;

pub use db::{DEFAULT_DATABASE_URL, Db, database_url};
pub use error::{Error, Result};
pub use id::new_id;
pub use migrate::{Baseline, Migration, ModuleMigrations, migrate};

/// Re-exported so modules use exactly the sqlx version this crate was built against.
pub use sqlx;
pub use uuid::Uuid;
