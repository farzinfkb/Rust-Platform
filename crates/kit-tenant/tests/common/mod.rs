//! A throwaway database with its own tenant role, both removed at the end.

#![allow(dead_code, reason = "each test binary uses a part of the helpers")]

use kit_db::sqlx::{self, Connection, PgConnection, postgres::PgConnectOptions};
use kit_db::testing::TestDb;
use kit_db::{Db, SessionTimeouts, database_url, new_id};
use kit_tenant::{GrantIssuer, SCOPE_COLUMN_DDL, ScopeGrant, ScopeId, Tenant};

/// A role name no other test or application uses.
pub(crate) fn unique(prefix: &str) -> String {
    format!("{prefix}_{}", new_id().simple())
}

/// Runs statements on the maintenance database, for cluster-wide objects.
pub(crate) async fn admin(sql: &str) {
    try_admin(sql).await.unwrap();
}

async fn try_admin(sql: &str) -> Result<(), sqlx::Error> {
    let options: PgConnectOptions = database_url(true).unwrap().parse()?;
    let mut conn = PgConnection::connect_with(&options).await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(&mut conn)
        .await?;
    conn.close().await
}

/// Drops the role when it goes out of scope. Declare it before the databases that grant to it,
/// so that it is dropped after them.
#[derive(Debug)]
pub(crate) struct Role(pub(crate) String);

impl Drop for Role {
    #[allow(
        clippy::print_stderr,
        reason = "a leftover must be visible in test output"
    )]
    fn drop(&mut self) {
        let sql = format!("DROP ROLE IF EXISTS \"{}\"", self.0);
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            // `TestDb` only warns when it cannot drop a database (a busy server); the role then
            // stays too. Report it without failing a test whose assertions passed.
            if let Err(error) = rt.block_on(try_admin(&sql)) {
                eprintln!("left behind after the test: {sql}: {error}");
            }
        })
        .join()
        .unwrap();
    }
}

pub(crate) async fn exec(db: &Db, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(db.pool())
        .await
        .unwrap();
}

/// The SQLSTATE of a database error.
pub(crate) fn code(error: &sqlx::Error) -> String {
    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .unwrap()
        .into_owned()
}

pub(crate) fn grant(scope: ScopeId) -> ScopeGrant {
    ScopeGrant::issue(&GrantIssuer::new_for_guard(), scope)
}

pub(crate) fn scope() -> ScopeId {
    ScopeId::from_uuid(new_id())
}

// Field order is drop order: the database first, then the role.
pub(crate) struct Fixture {
    pub(crate) test: TestDb,
    pub(crate) role: Role,
}

impl Fixture {
    /// An empty database, not yet installed, with a role name reserved for it.
    pub(crate) async fn bare() -> Self {
        let role = Role(unique("kt"));
        Self {
            test: TestDb::new(&[]).await,
            role,
        }
    }

    pub(crate) fn db(&self) -> &Db {
        self.test.db()
    }

    pub(crate) async fn install(&self) -> Tenant {
        Tenant::install_with_role(self.db(), &self.role.0)
            .await
            .unwrap()
    }

    /// Installed, with a tenant table `app.notes` and a global table `app.users`.
    pub(crate) async fn with_tables() -> (Self, Tenant) {
        let fixture = Self::bare().await;
        let tenant = fixture.install().await;
        exec(
            fixture.db(),
            &format!(
                "CREATE SCHEMA app;
                 CREATE TABLE app.notes (id bigserial PRIMARY KEY, {SCOPE_COLUMN_DDL}, body text NOT NULL);
                 SELECT kit.enable_tenant_rls('app.notes');
                 SELECT kit.grant_tenant_sequences('{{app.notes}}');
                 CREATE TABLE app.users (id int PRIMARY KEY, name text, email text);
                 INSERT INTO app.users VALUES (1, 'Ann', 'ann@example.test');"
            ),
        )
        .await;
        (fixture, tenant)
    }

    /// A pool with a single connection, to observe what a transaction leaves behind.
    pub(crate) async fn single_connection(&self) -> Db {
        Db::connect_options_with(self.test.connect_options(), 1, SessionTimeouts::NONE)
            .await
            .unwrap()
    }
}
