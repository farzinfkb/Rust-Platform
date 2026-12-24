//! The login for work across tenants: what it must have, and what it then sees.

#![allow(
    clippy::unwrap_used,
    clippy::print_stderr,
    reason = "test helpers: a failing test is the point, and a skipped one must be visible"
)]

mod common;

use common::{Fixture, Role, exec, grant, scope, unique};
use kit_db::{Db, SessionTimeouts, sqlx};
use kit_tenant::{MaintenanceDb, TenantError};

async fn connect(fixture: &Fixture, login: &str) -> Db {
    let options = fixture
        .test
        .connect_options()
        .username(login)
        .password("test-only");
    Db::connect_options_with(options, 1, SessionTimeouts::NONE)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_login_bound_by_rls_is_refused() {
    let login = Role(unique("kt_sweep"));
    let fixture = Fixture::bare().await;
    common::admin(&format!(
        "CREATE ROLE \"{}\" LOGIN PASSWORD 'test-only'",
        login.0
    ))
    .await;
    let db = connect(&fixture, &login.0).await;
    let error = MaintenanceDb::new(db.clone()).await.unwrap_err();
    assert!(
        matches!(&error, TenantError::MaintenanceBound(name) if *name == login.0),
        "{error}"
    );
    db.close().await;
}

/// Only a superuser, or a role that has the attribute, can create a login with `BYPASSRLS`. CI runs
/// this suite with both kinds of login.
#[tokio::test]
async fn a_login_with_the_attribute_sees_every_scope() {
    let login = Role(unique("kt_sweep"));
    let (fixture, tenant) = Fixture::with_tables().await;
    let create = format!(
        "CREATE ROLE \"{}\" LOGIN BYPASSRLS PASSWORD 'test-only'",
        login.0
    );
    if let Err(error) = sqlx::raw_sql(sqlx::AssertSqlSafe(create))
        .execute(fixture.db().pool())
        .await
    {
        assert_eq!(common::code(&error), "42501");
        eprintln!("skipped: this login may not create a role with BYPASSRLS");
        return;
    }
    exec(
        fixture.db(),
        &format!(
            "GRANT USAGE ON SCHEMA app TO \"{0}\"; GRANT SELECT ON app.notes TO \"{0}\"",
            login.0
        ),
    )
    .await;
    for _ in 0..2 {
        let mut tx = tenant.begin(&grant(scope())).await.unwrap();
        sqlx::query("INSERT INTO app.notes (body) VALUES ('x')")
            .execute(tx.conn())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let maintenance = MaintenanceDb::new(connect(&fixture, &login.0).await)
        .await
        .unwrap();
    let (rows,): (i64,) = sqlx::query_as("SELECT count(*) FROM app.notes")
        .fetch_one(maintenance.db().pool())
        .await
        .unwrap();
    assert_eq!(rows, 2);
    assert_eq!(dump_notes(maintenance.db()).await.unwrap(), 2);
    maintenance.db().close().await;
}

/// Reads `app.notes` as `pg_dump` does: with `row_security` off, so that rows a policy would hide
/// are an error instead of a hole in the dump.
async fn dump_notes(db: &Db) -> Result<i64, sqlx::Error> {
    let mut conn = db.pool().acquire().await?;
    sqlx::query("SET row_security = off")
        .execute(&mut *conn)
        .await?;
    let (rows,): (i64,) = sqlx::query_as("SELECT count(*) FROM app.notes")
        .fetch_one(&mut *conn)
        .await?;
    Ok(rows)
}

/// The application's login owns its tables, and still cannot dump them.
#[tokio::test]
async fn a_dump_by_the_table_owner_is_refused() {
    let login = Role(unique("kt_owner"));
    let (fixture, _tenant) = Fixture::with_tables().await;
    common::admin(&format!(
        "CREATE ROLE \"{0}\" LOGIN PASSWORD 'test-only'; GRANT \"{0}\" TO CURRENT_USER",
        login.0
    ))
    .await;
    exec(
        fixture.db(),
        &format!(
            "GRANT USAGE, CREATE ON SCHEMA app TO \"{0}\"; ALTER TABLE app.notes OWNER TO \"{0}\"",
            login.0
        ),
    )
    .await;
    let owner = connect(&fixture, &login.0).await;
    let error = dump_notes(&owner).await.unwrap_err();
    assert_eq!(common::code(&error), "42501");
    assert!(
        error.to_string().contains("row-level security policy"),
        "{error}"
    );
    owner.close().await;
}
