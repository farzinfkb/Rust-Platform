//! Idempotent creation of the tenant role and the `kit` helper functions.

use std::time::Duration;

use kit_db::Db;
use kit_db::sqlx::{self, Connection, PgConnection};

use crate::TenantError;
use crate::error::sqlstate;
use crate::role::RoleName;

const INSTALL_SQL: &str = include_str!("install.sql");

/// Advisory lock serialising installs within one database ("kittenan").
const LOCK_KEY: i64 = 0x6b69_7474_656e_616e;

/// Attempts before a lost catalog race is reported.
const ATTEMPTS: u32 = 10;

/// Roles are cluster-wide, so another database may create or grant the same role at the same
/// moment: `duplicate_object`, `unique_violation` and "tuple concurrently updated".
fn is_race(error: &sqlx::Error) -> bool {
    matches!(
        sqlstate(error).as_deref(),
        Some("42710" | "23505" | "XX000")
    )
}

pub(crate) async fn run(db: &Db, role: &RoleName) -> Result<(), TenantError> {
    let mut attempt = 1;
    loop {
        match once(db, role).await {
            Err(TenantError::Sqlx(e) | TenantError::RoleNotGrantable { source: e, .. })
                if is_race(&e) && attempt < ATTEMPTS =>
            {
                tracing::debug!(
                    attempt,
                    error = kit_db::describe(&e),
                    "tenant install raced, retrying"
                );
                tokio::time::sleep(pause(attempt)).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// A few milliseconds, longer with each attempt and different for each caller, so that installs
/// that collided do not meet again.
fn pause(attempt: u32) -> Duration {
    let random = kit_db::new_id()
        .as_bytes()
        .last()
        .copied()
        .unwrap_or_default();
    Duration::from_millis(1) + Duration::from_micros(40) * attempt * u32::from(random)
}

async fn once(db: &Db, role: &RoleName) -> Result<(), TenantError> {
    let mut conn = db.pool().acquire().await?;
    // Before anything is created: roles belong to the whole cluster.
    refuse_other_role(&mut conn, role).await?;
    ensure_role(&mut conn, role).await?;
    ensure_member(&mut conn, role).await?;
    ensure_objects(&mut conn, role).await
}

/// Creates the role if it is missing, then refuses an unsafe one.
async fn ensure_role(conn: &mut PgConnection, role: &RoleName) -> Result<(), TenantError> {
    let mut found = role.inspect(conn).await?;
    if found.is_none() {
        let sql = format!(
            "CREATE ROLE \"{}\" NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOLOGIN NOREPLICATION NOBYPASSRLS",
            role.as_str()
        );
        // The name is validated by `RoleName`.
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *conn)
            .await?;
        found = role.inspect(conn).await?;
    }
    match found {
        Some(None) => Ok(()),
        Some(Some(reason)) => Err(TenantError::UnsafeRole {
            role: role.as_str().to_owned(),
            reason,
        }),
        None => Err(TenantError::NotInstalled {
            role: role.as_str().to_owned(),
            source: None,
        }),
    }
}

/// Fails if the database was installed for another role.
async fn refuse_other_role(conn: &mut PgConnection, role: &RoleName) -> Result<(), TenantError> {
    let (installed,): (bool,) =
        sqlx::query_as("SELECT to_regprocedure('kit.tenant_role()') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await?;
    if !installed {
        return Ok(());
    }
    let (current,): (String,) = sqlx::query_as("SELECT kit.tenant_role()::text")
        .fetch_one(conn)
        .await?;
    if current == role.as_str() {
        return Ok(());
    }
    Err(TenantError::RoleMismatch {
        installed: current,
        requested: role.as_str().to_owned(),
    })
}

/// Lets the connecting user `SET ROLE` to the tenant role, from PostgreSQL 16 on without inheriting
/// from it. On 15 a login that inherits holds the role's privileges too, but without a scope the
/// policy shows it no row.
async fn ensure_member(conn: &mut PgConnection, role: &RoleName) -> Result<(), TenantError> {
    let (version,): (i32,) = sqlx::query_as("SELECT current_setting('server_version_num')::int")
        .fetch_one(&mut *conn)
        .await?;
    // PostgreSQL 16 split membership into ADMIN, INHERIT and SET; a role's creator gets ADMIN only.
    let (privilege, options) = if version >= 160_000 {
        ("SET", " WITH INHERIT FALSE, SET TRUE")
    } else {
        ("MEMBER", "")
    };
    let (member,): (bool,) = sqlx::query_as("SELECT pg_has_role(current_user, $1::name, $2)")
        .bind(role.as_str())
        .bind(privilege)
        .fetch_one(&mut *conn)
        .await?;
    if member {
        return Ok(());
    }
    let sql = format!("GRANT \"{}\" TO CURRENT_USER{options}", role.as_str());
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(conn)
        .await
        .map_err(|source| TenantError::RoleNotGrantable {
            role: role.as_str().to_owned(),
            source,
        })?;
    Ok(())
}

/// Creates the schema, the functions and the two grants, in one transaction.
async fn ensure_objects(conn: &mut PgConnection, role: &RoleName) -> Result<(), TenantError> {
    let mut tx = conn.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LOCK_KEY)
        .execute(&mut *tx)
        .await?;
    // Again under the lock: another install may have come first.
    refuse_other_role(&mut tx, role).await?;
    // The only substitution is a validated identifier.
    let sql = INSTALL_SQL.replace("{role}", role.as_str());
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
