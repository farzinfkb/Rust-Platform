//! What a tenant transaction can and cannot reach, against a real Postgres.

#![allow(
    clippy::unwrap_used,
    reason = "test helpers: a failing test is the point"
)]

mod common;

use std::future::Future;
use std::task::Poll;
use std::time::Duration;

use common::{Fixture, Role, admin, code, exec, grant, scope, unique};
use kit_db::sqlx;
use kit_tenant::boundary::{Check, scan};
use kit_tenant::{Tenant, TenantTx};

const INSERT: &str = "INSERT INTO app.notes (body) VALUES ($1)";

async fn insert(tx: &mut TenantTx, body: &str) {
    sqlx::query(INSERT)
        .bind(body)
        .execute(tx.conn())
        .await
        .unwrap();
}

async fn bodies(tx: &mut TenantTx) -> Vec<String> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT body FROM app.notes ORDER BY id")
        .fetch_all(tx.conn())
        .await
        .unwrap();
    rows.into_iter().map(|(b,)| b).collect()
}

/// Runs a statement expected to fail and returns its SQLSTATE.
async fn refused(tenant: &Tenant, sql: &'static str) -> String {
    let mut tx = tenant.begin(&grant(scope())).await.unwrap();
    let error = sqlx::raw_sql(sql).execute(tx.conn()).await.unwrap_err();
    code(&error)
}

#[tokio::test]
async fn settings_last_exactly_as_long_as_the_transaction() {
    let (fixture, _) = Fixture::with_tables().await;
    let db = fixture.single_connection().await;
    let tenant = Tenant::with_role(&db, &fixture.role.0).unwrap();
    let state = "SELECT current_user::text, coalesce(current_setting('app.scope_id', true), '')";
    let login: (String, String) = sqlx::query_as(state).fetch_one(db.pool()).await.unwrap();

    let scope_id = scope();
    let grant = grant(scope_id);
    for commit in [true, false] {
        let mut tx = tenant.begin(&grant).await.unwrap();
        assert_eq!(tx.scope(), scope_id);
        let inside: (String, String) = sqlx::query_as(state).fetch_one(tx.conn()).await.unwrap();
        assert_eq!(inside, (fixture.role.0.clone(), scope_id.to_string()));
        if commit {
            tx.commit().await.unwrap();
        } else {
            tx.rollback().await.unwrap();
        }
        let after: (String, String) = sqlx::query_as(state).fetch_one(db.pool()).await.unwrap();
        assert_eq!(after, (login.0.clone(), String::new()));
    }
    db.close().await;
}

#[tokio::test]
async fn scopes_cannot_read_or_write_each_other() {
    let (_fixture, tenant) = Fixture::with_tables().await;
    let (a, b) = (grant(scope()), grant(scope()));

    let mut tx = tenant.begin(&a).await.unwrap();
    insert(&mut tx, "of a").await;
    tx.commit().await.unwrap();

    let mut tx = tenant.begin(&b).await.unwrap();
    assert_eq!(bodies(&mut tx).await, [""; 0]);
    for sql in [
        "UPDATE app.notes SET body = 'taken'",
        "DELETE FROM app.notes",
    ] {
        let done = sqlx::query(sql).execute(tx.conn()).await.unwrap();
        assert_eq!(done.rows_affected(), 0, "{sql}");
    }
    let error = sqlx::query("INSERT INTO app.notes (scope_id, body) VALUES ($1, 'planted')")
        .bind(a.scope().as_uuid())
        .execute(tx.conn())
        .await
        .unwrap_err();
    assert_eq!(code(&error), "42501");
    drop(tx);

    let mut tx = tenant.begin(&a).await.unwrap();
    assert_eq!(bodies(&mut tx).await, ["of a"]);
    let error = sqlx::query("UPDATE app.notes SET scope_id = $1")
        .bind(b.scope().as_uuid())
        .execute(tx.conn())
        .await
        .unwrap_err();
    assert_eq!(code(&error), "42501", "a row cannot move");
}

#[tokio::test]
async fn rollback_and_drop_discard_writes() {
    let (_fixture, tenant) = Fixture::with_tables().await;
    let grant = grant(scope());
    let mut tx = tenant.begin(&grant).await.unwrap();
    insert(&mut tx, "rolled back").await;
    tx.rollback().await.unwrap();
    let mut tx = tenant.begin(&grant).await.unwrap();
    insert(&mut tx, "dropped").await;
    drop(tx);
    let mut tx = tenant.begin(&grant).await.unwrap();
    assert_eq!(bodies(&mut tx).await, [""; 0]);
}

#[tokio::test]
async fn missing_or_malformed_scope_fails_closed() {
    let (fixture, tenant) = Fixture::with_tables().await;
    let grant = grant(scope());
    let mut tx = tenant.begin(&grant).await.unwrap();
    insert(&mut tx, "kept").await;
    tx.commit().await.unwrap();

    // The tenant role with no setting at all, on a connection that never had one.
    let db = fixture.single_connection().await;
    let mut raw = db.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('role', $1, true)")
        .bind(&fixture.role.0)
        .execute(&mut *raw)
        .await
        .unwrap();
    let count = "SELECT count(*) FROM app.notes";
    let (n,): (i64,) = sqlx::query_as(count).fetch_one(&mut *raw).await.unwrap();
    assert_eq!(n, 0);
    let error = sqlx::query(INSERT)
        .bind("orphan")
        .execute(&mut *raw)
        .await
        .unwrap_err();
    assert!(
        ["23502", "42501"].contains(&code(&error).as_str()),
        "{error}"
    );
    drop(raw);
    db.close().await;

    let mut tx = tenant.begin(&grant).await.unwrap();
    sqlx::query("SELECT set_config('app.scope_id', '', true)")
        .execute(tx.conn())
        .await
        .unwrap();
    assert_eq!(bodies(&mut tx).await, [""; 0], "empty setting");
    sqlx::query("SELECT set_config('app.scope_id', 'not-a-uuid', true)")
        .execute(tx.conn())
        .await
        .unwrap();
    let error = sqlx::query(count).execute(tx.conn()).await.unwrap_err();
    assert_eq!(code(&error), "22P02", "a malformed setting raises");
}

#[tokio::test]
async fn global_tables_and_the_kit_schema_are_out_of_reach() {
    let (fixture, tenant) = Fixture::with_tables().await;
    assert_eq!(refused(&tenant, "SELECT * FROM app.users").await, "42501");
    assert_eq!(
        refused(&tenant, "SELECT * FROM kit.schema_migrations").await,
        "42501"
    );
    assert_eq!(
        refused(&tenant, "CREATE TABLE kit.x (i int)").await,
        "42501"
    );
    assert_eq!(refused(&tenant, "TRUNCATE app.notes").await, "42501");

    exec(
        fixture.db(),
        "SELECT kit.grant_tenant_read('app.users', ARRAY['id', 'name'])",
    )
    .await;
    let mut tx = tenant.begin(&grant(scope())).await.unwrap();
    let user: (i32, String) = sqlx::query_as("SELECT id, name FROM app.users")
        .fetch_one(tx.conn())
        .await
        .unwrap();
    assert_eq!(user, (1, "Ann".to_owned()));
    drop(tx);
    assert_eq!(
        refused(&tenant, "SELECT email FROM app.users").await,
        "42501"
    );
}

#[tokio::test]
async fn sequences_are_granted_only_for_the_named_tables() {
    let (fixture, tenant) = Fixture::with_tables().await;
    exec(
        fixture.db(),
        "CREATE TABLE app.invoices (id bigserial, number bigint GENERATED ALWAYS AS IDENTITY)",
    )
    .await;
    // The fixture granted the sequence of `app.notes`.
    let mut tx = tenant.begin(&grant(scope())).await.unwrap();
    sqlx::query("SELECT nextval('app.notes_id_seq')")
        .execute(tx.conn())
        .await
        .unwrap();
    drop(tx);
    let setval = "SELECT setval('app.notes_id_seq', 1)";
    assert_eq!(refused(&tenant, setval).await, "42501");
    let other = "SELECT nextval('app.invoices_id_seq')";
    assert_eq!(refused(&tenant, other).await, "42501");
}

#[tokio::test]
async fn helpers_refuse_the_kit_schema_and_an_empty_column_list() {
    let (fixture, _) = Fixture::with_tables().await;
    for sql in [
        "SELECT kit.enable_tenant_rls('kit.schema_migrations')",
        "SELECT kit.grant_tenant_read('kit.schema_migrations', ARRAY['name'])",
        "CREATE TABLE kit.counters (id bigserial); SELECT kit.grant_tenant_sequences('{kit.counters}')",
        "SELECT kit.grant_tenant_sequences('{app.users}')",
        "SELECT kit.grant_tenant_sequences('{}')",
        "SELECT kit.grant_tenant_read('app.users', ARRAY[]::text[])",
    ] {
        let error = sqlx::raw_sql(sql)
            .execute(fixture.db().pool())
            .await
            .unwrap_err();
        assert_eq!(code(&error), "P0001", "{sql}");
    }
}

#[tokio::test]
async fn forced_rls_hides_rows_from_the_owner_outside_a_tenant_transaction() {
    // The login of the tests may be a superuser, which no policy binds, so the table gets an
    // ordinary owner. Declared first: the role is dropped after the database that uses it.
    let owner = Role(unique("kt_owner"));
    let name = &owner.0;
    let (fixture, tenant) = Fixture::with_tables().await;
    admin(&format!(
        "CREATE ROLE \"{name}\" NOSUPERUSER NOBYPASSRLS; GRANT \"{name}\" TO CURRENT_USER"
    ))
    .await;
    exec(
        fixture.db(),
        &format!(
            "GRANT USAGE, CREATE ON SCHEMA app TO \"{name}\"; \
             ALTER TABLE app.notes OWNER TO \"{name}\""
        ),
    )
    .await;
    let mut tx = tenant.begin(&grant(scope())).await.unwrap();
    insert(&mut tx, "hidden").await;
    tx.commit().await.unwrap();

    let count = "SELECT count(*) FROM app.notes";
    let mut tx = fixture.db().pool().begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET LOCAL ROLE \"{name}\"")))
        .execute(&mut *tx)
        .await
        .unwrap();
    let (n,): (i64,) = sqlx::query_as(count).fetch_one(&mut *tx).await.unwrap();
    assert_eq!(n, 0);
    sqlx::query("SET LOCAL row_security = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let error = sqlx::query(count).execute(&mut *tx).await.unwrap_err();
    assert_eq!(code(&error), "42501");
}

/// The documented gap: hostile SQL leaves the scope at run time; the source scan is what stops
/// such a statement from being written.
#[tokio::test]
async fn leaving_the_scope_works_at_run_time_and_is_caught_by_the_scan() {
    const SWITCH_SCOPE: &str = "SELECT set_config('app.scope_id', $1, true)";
    const RESET: &str = "RESET ROLE";

    let (_fixture, tenant) = Fixture::with_tables().await;
    let (a, b) = (grant(scope()), grant(scope()));
    let mut tx = tenant.begin(&b).await.unwrap();
    insert(&mut tx, "of b").await;
    tx.commit().await.unwrap();

    let mut tx = tenant.begin(&a).await.unwrap();
    sqlx::query(SWITCH_SCOPE)
        .bind(b.scope().to_string())
        .execute(tx.conn())
        .await
        .unwrap();
    assert_eq!(bodies(&mut tx).await, ["of b"]);
    sqlx::query(RESET).execute(tx.conn()).await.unwrap();
    let (user,): (bool,) = sqlx::query_as("SELECT current_user = session_user")
        .fetch_one(tx.conn())
        .await
        .unwrap();
    assert!(user, "the restricted role was left");

    for sql in [SWITCH_SCOPE, RESET] {
        assert_eq!(scan(sql, &[Check::ScopeEscape]).len(), 1, "{sql}");
    }
}

#[tokio::test]
async fn advisory_lock_serialises_transactions() {
    let (_fixture, tenant) = Fixture::with_tables().await;
    let grant = grant(scope());
    let mut first = tenant.begin(&grant).await.unwrap();
    first.lock("account-1").await.unwrap();

    let mut second = tenant.begin(&grant).await.unwrap();
    let waiter = tokio::spawn(async move {
        second.lock("account-1").await.unwrap();
        second.commit().await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiter.is_finished());
    first.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .unwrap()
        .unwrap();
}

/// Dropped at any point of `begin` or of a statement, a transaction leaves nothing to the next user
/// of its connection.
#[tokio::test]
async fn a_cancelled_transaction_leaves_the_connection_clean() {
    let (fixture, _) = Fixture::with_tables().await;
    let db = fixture.single_connection().await;
    let tenant = Tenant::with_role(&db, &fixture.role.0).unwrap();
    let state = "SELECT current_user::text, coalesce(current_setting('app.scope_id', true), '')";
    let clean: (String, String) = sqlx::query_as(state).fetch_one(db.pool()).await.unwrap();
    let grant = grant(scope());
    // Every wait of the transaction for the server is one poll more.
    for polls in 0..12 {
        let work = async {
            let mut tx = tenant.begin(&grant).await.unwrap();
            insert(&mut tx, "cancelled").await;
            assert_eq!(bodies(&mut tx).await, ["cancelled"]);
        };
        let mut work = Box::pin(work);
        let mut left = polls;
        std::future::poll_fn(|cx| {
            if left == 0 {
                return Poll::Ready(());
            }
            left -= 1;
            work.as_mut().poll(cx)
        })
        .await;
        // Wherever it is.
        drop(work);
        let after: (String, String) = sqlx::query_as(state).fetch_one(db.pool()).await.unwrap();
        assert_eq!(after, clean, "cancelled after {polls} polls");
    }
    let mut tx = tenant.begin(&grant).await.unwrap();
    assert_eq!(bodies(&mut tx).await, [""; 0]);
    drop(tx);
    db.close().await;
}

#[tokio::test]
async fn a_savepoint_keeps_the_scope() {
    let (fixture, tenant) = Fixture::with_tables().await;
    let scope_id = scope();
    let mut tx = tenant.begin(&grant(scope_id)).await.unwrap();
    insert(&mut tx, "kept").await;
    let mut savepoint = sqlx::Connection::begin(tx.conn()).await.unwrap();
    sqlx::query(INSERT)
        .bind("undone")
        .execute(&mut *savepoint)
        .await
        .unwrap();
    savepoint.rollback().await.unwrap();
    let state: (String, String) =
        sqlx::query_as("SELECT current_user::text, current_setting('app.scope_id')")
            .fetch_one(tx.conn())
            .await
            .unwrap();
    assert_eq!(state, (fixture.role.0.clone(), scope_id.to_string()));
    assert_eq!(bodies(&mut tx).await, ["kept"]);
}

#[tokio::test]
async fn partitions_are_read_and_written_under_the_policy_of_the_parent() {
    let (fixture, tenant) = Fixture::with_tables().await;
    exec(
        fixture.db(),
        "CREATE TABLE app.events (scope_id uuid NOT NULL DEFAULT kit.current_scope(), at int NOT NULL)
           PARTITION BY RANGE (at);
         CREATE TABLE app.events_1 PARTITION OF app.events FOR VALUES FROM (0) TO (10);
         SELECT kit.enable_tenant_rls('app.events');",
    )
    .await;
    let (a, b) = (grant(scope()), grant(scope()));
    for grant in [&a, &a, &b] {
        let mut tx = tenant.begin(grant).await.unwrap();
        sqlx::query("INSERT INTO app.events (at) VALUES (1)")
            .execute(tx.conn())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let mut tx = tenant.begin(&b).await.unwrap();
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM app.events")
        .fetch_one(tx.conn())
        .await
        .unwrap();
    assert_eq!(seen, 1);
    let moved = sqlx::query("UPDATE app.events SET at = 2")
        .execute(tx.conn())
        .await
        .unwrap();
    assert_eq!(moved.rows_affected(), 1);
    drop(tx);
    assert_eq!(
        refused(&tenant, "SELECT * FROM app.events_1").await,
        "42501"
    );
}

#[tokio::test]
async fn an_upsert_cannot_take_the_row_of_another_scope() {
    let (_fixture, tenant) = Fixture::with_tables().await;
    let (a, b) = (grant(scope()), grant(scope()));
    let upsert = "INSERT INTO app.notes (id, body) VALUES (1, $1)
                  ON CONFLICT (id) DO UPDATE SET body = excluded.body";
    let mut tx = tenant.begin(&a).await.unwrap();
    sqlx::query(upsert)
        .bind("of a")
        .execute(tx.conn())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut tx = tenant.begin(&b).await.unwrap();
    let error = sqlx::query(upsert)
        .bind("taken")
        .execute(tx.conn())
        .await
        .unwrap_err();
    assert_eq!(code(&error), "42501");
    drop(tx);
    let mut tx = tenant.begin(&a).await.unwrap();
    assert_eq!(bodies(&mut tx).await, ["of a"]);
}
