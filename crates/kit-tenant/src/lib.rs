//! Tenant transactions on Postgres row-level security (RLS), and a check that every table is
//! classified.
//!
//! A multi-tenant application stores each tenant's rows with a `uuid` scope column. Code that
//! serves a tenant gets a [`ScopeGrant`] from the application's guard and opens a [`TenantTx`]
//! with it. Inside that transaction the session runs as a restricted role (default
//! `kit_tenant`) with `app.scope_id` set to the granted scope, so RLS policies filter every
//! statement. Both settings are local to the transaction and end with it.
//!
//! # Threat model
//!
//! **The wall guards against forgotten `WHERE` predicates, not against hostile SQL.** A query
//! that omits the scope condition still returns only the granted scope's rows, a write cannot
//! create or move a row into another scope, and a table that was never granted to the tenant
//! role answers `permission denied`.
//!
//! It does **not** stop SQL that sets out to leave the scope. Inside a [`TenantTx`] any
//! statement can run `RESET ROLE`, `SET ROLE ...` or `set_config('app.scope_id', ..., true)`
//! and read other tenants' rows. SQL text must therefore never be built from untrusted input,
//! and [`boundary`] provides source scans, meant to run as tests, that refuse those statements
//! in module sources. The scans are a review aid over text, not a sandbox.
//!
//! Also outside the wall:
//!
//! - `COMMIT` or `ROLLBACK` sent as SQL through [`TenantTx::conn`]: the transaction, and with it
//!   the role and scope, ends, and later statements run as the login user;
//! - work on the plain [`kit_db::Db`] (sweeps, retention, "whose row is this" lookups), which
//!   does not switch role;
//! - `SECURITY DEFINER` functions and views without `security_invoker`, which run with their
//!   owner's rights;
//! - unique and foreign-key constraints, which Postgres checks without RLS, so a conflict can
//!   reveal that a value exists in another scope. A foreign key without the scope column also
//!   accepts a reference into another scope, and its `ON DELETE` or `ON UPDATE` action then
//!   changes rows across scopes. Put the scope column in such keys; [`Tenant::check_registry`]
//!   reports foreign keys that leave it out;
//! - temporary tables and `WITH HOLD` cursors, which outlive the transaction and stay on the pooled
//!   connection for whoever gets it next. Create temporary tables with `ON COMMIT DROP`;
//!   [`boundary`] refuses them without it;
//! - other state of the connection that a statement leaves behind, such as `SET` without `LOCAL`,
//!   `LISTEN` and `pg_advisory_lock`;
//! - advisory locks ([`TenantTx::lock`]), whose key space is shared by the whole database.
//!
//! # Install and migration order
//!
//! 1. [`Tenant::install`] (or [`Tenant::install_with_role`]): creates the role if it is
//!    missing and the helper functions in schema `kit`. Idempotent. It needs PostgreSQL 15 or
//!    newer and, the first time, `CREATEROLE` or a role that an operator created and granted to
//!    the connecting user.
//! 2. [`kit_db::migrate`]: each tenant table declares [`SCOPE_COLUMN_DDL`] and its migration
//!    ends with `SELECT kit.enable_tenant_rls('schema.table');`.
//! 3. In the application's tests, [`Tenant::check_registry`] must return no problem.
//!
//! SQL helpers created by the install:
//!
//! | Function | Effect |
//! |---|---|
//! | `kit.current_scope()` | The transaction's scope; `NULL` when unset (no row matches), an error when malformed. |
//! | `kit.tenant_role()` | The tenant role installed in this database. |
//! | `kit.enable_tenant_rls(table, scope_column DEFAULT 'scope_id')` | Forced RLS, policy `kit_scope`, row privileges for the tenant role. |
//! | `kit.grant_tenant_read(table, columns)` | Column-level `SELECT` on a global table. |
//! | `kit.grant_tenant_sequences(tables)` | `USAGE` on the sequences the listed tables own, for `serial` columns. |
//!
//! # Forced RLS and work outside a tenant transaction
//!
//! RLS is *forced*, so it also applies to the table owner, and the only policy is for the
//! tenant role. Outside a tenant transaction a login that is neither superuser nor `BYPASSRLS`
//! therefore sees **no rows** of a tenant table and cannot insert any.
//!
//! Sweeps and backfills across tenants use a login of their own with `BYPASSRLS` and a small pool,
//! wrapped in [`MaintenanceDb`], which refuses at startup a login that would see nothing. Do not
//! give the attribute to the application's login: one forgotten tenant transaction would then read
//! every tenant.
//!
//! # Backups
//!
//! `pg_dump` turns `row_security` off, so that a dump is either complete or refused. With the
//! application's login it stops at the first tenant table: "query would be affected by row-level
//! security policy". Being the table's owner does not help, since RLS is forced. Dumps therefore
//! need a login of their own with `BYPASSRLS` and read access to every schema; give the backup job
//! that login's URL, not the application's. With the platform's `mod-backup` it is the URL passed
//! to `Backup::from_settings`.
//!
//! # Auditing queries
//!
//! [`audit`] is for tests: it records the statements a piece of code executes and reports those
//! that touch a tenant table without comparing its scope column.
//!
//! # Example
//!
//! ```no_run
//! use kit_db::{Db, sqlx};
//! use kit_tenant::{GrantIssuer, ScopeGrant, ScopeId, Tenant};
//!
//! # async fn run(db: Db, scope: ScopeId) -> Result<(), Box<dyn std::error::Error>> {
//! // At startup, before `kit_db::migrate`.
//! let tenant = Tenant::install(&db).await?;
//! // The guard holds the only issuer and grants a scope after checking membership.
//! let issuer = GrantIssuer::new_for_guard();
//! let grant = ScopeGrant::issue(&issuer, scope);
//!
//! let mut tx = tenant.begin(&grant).await?;
//! let notes: Vec<(String,)> = sqlx::query_as("SELECT body FROM app.notes")
//!     .fetch_all(tx.conn())
//!     .await?;
//! tx.commit().await?;
//! # let _ = notes;
//! # Ok(())
//! # }
//! ```

pub mod audit;
pub mod boundary;
mod error;
mod install;
mod maintenance;
mod registry;
mod role;
mod scope;
mod tx;

pub use error::TenantError;
pub use maintenance::MaintenanceDb;
pub use registry::{RegistryError, RegistryProblem, TableClass, TableEntry, TableRegistry};
pub use role::DEFAULT_ROLE;
pub use scope::{GrantIssuer, ScopeGrant, ScopeId};
pub use tx::{Tenant, TenantTx};

/// Column definition for the scope column of a tenant table.
///
/// The default stamps inserts with the transaction's scope; the policy's `WITH CHECK` refuses
/// any other value.
///
/// ```
/// let ddl = format!("CREATE TABLE app.notes ({}, body text)", kit_tenant::SCOPE_COLUMN_DDL);
/// assert!(ddl.contains("scope_id uuid NOT NULL"));
/// ```
pub const SCOPE_COLUMN_DDL: &str = "scope_id uuid NOT NULL DEFAULT kit.current_scope()";
