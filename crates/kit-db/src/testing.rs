//! Throwaway-database harness (feature `testing`).
//!
//! ```ignore
//! let t = kit_db::testing::TestDb::new(&[&catalog::MIGRATIONS]).await;
//! sqlx::query("SELECT 1").execute(t.db().pool()).await?;
//! // dropped (database removed) at end of scope, or call `t.cleanup().await`
//! ```

use std::str::FromStr;

use sqlx::Connection;
use sqlx::postgres::{PgConnectOptions, PgConnection};

use crate::{Db, ModuleMigrations, migrate, new_id};

/// A freshly created, uniquely named database, dropped when this value is.
#[derive(Debug)]
pub struct TestDb {
    db: Db,
    name: String,
    admin: PgConnectOptions,
    dropped: bool,
}

impl TestDb {
    /// Creates an empty database on the server of `DATABASE_URL` (dev default if unset) and
    /// runs the given migrations in it. Panics on failure (test helper).
    #[allow(clippy::expect_used)]
    pub async fn new(modules: &[&ModuleMigrations]) -> Self {
        let url = crate::database_url(true).expect("DATABASE_URL");
        let admin = PgConnectOptions::from_str(&url).expect("parse DATABASE_URL");
        let name = format!("kit_test_{}", new_id().simple());

        let mut conn = PgConnection::connect_with(&admin)
            .await
            .expect("connect to admin database");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&mut conn)
            .await
            .expect("create test database");
        let _ = conn.close().await;

        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect_with(admin.clone().database(&name))
            .await
            .expect("connect to test database");
        let db = Db::from_pool(pool);
        // Register the guard first so a failing migration still drops the database.
        let this = Self {
            db,
            name,
            admin,
            dropped: false,
        };
        migrate(&this.db, modules)
            .await
            .expect("migrate test database");
        this
    }

    #[must_use]
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Unique database name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Connect options pointing at the test database (for opening extra connections).
    #[must_use]
    pub fn connect_options(&self) -> PgConnectOptions {
        self.admin.clone().database(&self.name)
    }

    /// Async cleanup: closes the pool and drops the database. Prefer this over relying on
    /// `Drop` when the runtime is about to shut down.
    #[allow(clippy::expect_used)]
    pub async fn cleanup(mut self) {
        self.dropped = true;
        self.db.close().await;
        drop_database(&self.admin, &self.name)
            .await
            .expect("drop test database");
    }
}

async fn drop_database(admin: &PgConnectOptions, name: &str) -> Result<(), sqlx::Error> {
    let mut conn = PgConnection::connect_with(admin).await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"
    )))
    .execute(&mut conn)
    .await?;
    let _ = conn.close().await;
    Ok(())
}

impl Drop for TestDb {
    fn drop(&mut self) {
        if self.dropped {
            return;
        }
        // Drop may run inside a tokio runtime: do the work on a separate thread with its own
        // runtime, and wait for it so the database is gone when drop returns.
        let admin = self.admin.clone();
        let name = self.name.clone();
        let handle = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            if let Err(e) = rt.block_on(drop_database(&admin, &name)) {
                tracing::warn!(database = %name, error = %e, "failed to drop test database");
            }
        });
        let _ = handle.join();
    }
}
