//! Installing: repetition, concurrency, prepared roles and every refusal.

#![allow(
    clippy::unwrap_used,
    reason = "test helpers: a failing test is the point"
)]

mod common;

use common::{Fixture, Role, admin, exec, grant, scope, unique};
use kit_db::{Db, SessionTimeouts, sqlx};
use kit_tenant::{DEFAULT_ROLE, TableRegistry, Tenant, TenantError};

#[tokio::test]
async fn installing_twice_is_fine() {
    let fixture = Fixture::bare().await;
    fixture.install().await;
    let tenant = fixture.install().await;
    assert_eq!(tenant.role(), fixture.role.0);
    tenant.begin(&grant(scope())).await.unwrap();
}

#[tokio::test]
async fn parallel_installs_in_several_databases_share_one_new_role() {
    let role = Role(unique("kt"));
    let mut databases = Vec::new();
    for _ in 0..4 {
        databases.push(kit_db::testing::TestDb::new(&[]).await);
    }
    let installs: Vec<_> = databases
        .iter()
        .chain(&databases)
        .map(|test| {
            let (db, role) = (test.db().clone(), role.0.clone());
            tokio::spawn(async move { Tenant::install_with_role(&db, &role).await })
        })
        .collect();
    for install in installs {
        install.await.unwrap().unwrap();
    }
    for database in databases {
        database.cleanup().await;
    }
}

#[tokio::test]
async fn a_role_created_beforehand_is_accepted() {
    let fixture = Fixture::bare().await;
    admin(&format!("CREATE ROLE \"{}\" NOLOGIN", fixture.role.0)).await;
    let tenant = fixture.install().await;
    tenant.begin(&grant(scope())).await.unwrap();
}

#[tokio::test]
async fn the_default_role_installs() {
    let existed: (bool,) = {
        let test = kit_db::testing::TestDb::new(&[]).await;
        let existed = sqlx::query_as("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)")
            .bind(DEFAULT_ROLE)
            .fetch_one(test.db().pool())
            .await
            .unwrap();
        test.cleanup().await;
        existed
    };
    // Remove the role afterwards only if this test created it.
    let _cleanup = (!existed.0).then(|| Role(DEFAULT_ROLE.to_owned()));
    let test = kit_db::testing::TestDb::new(&[]).await;
    let installed = Tenant::install(test.db()).await.unwrap();
    assert_eq!(installed.role(), DEFAULT_ROLE);
    Tenant::new(test.db())
        .begin(&grant(scope()))
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
}

/// An application login without `CREATEROLE`, and a role the operator prepared.
#[tokio::test]
async fn an_unprivileged_login_needs_the_operator_to_grant_the_role() {
    // Dropped after the database, in this order: login, then tenant role.
    let login = Role(unique("kt_login"));
    let fixture = Fixture::bare().await;
    admin(&format!(
        "CREATE ROLE \"{}\" NOLOGIN; CREATE ROLE \"{}\" LOGIN PASSWORD 'test-only'",
        fixture.role.0, login.0
    ))
    .await;
    exec(
        fixture.db(),
        &format!(
            "GRANT CREATE ON DATABASE \"{}\" TO \"{}\"; GRANT USAGE, CREATE ON SCHEMA kit TO \"{}\"",
            fixture.test.name(),
            login.0,
            login.0
        ),
    )
    .await;
    let options = fixture
        .test
        .connect_options()
        .username(&login.0)
        .password("test-only");
    let db = Db::connect_options_with(options, 2, SessionTimeouts::NONE)
        .await
        .unwrap();

    let error = Tenant::install_with_role(&db, &fixture.role.0)
        .await
        .unwrap_err();
    assert!(
        matches!(error, TenantError::RoleNotGrantable { .. }),
        "{error}"
    );
    let error = Tenant::with_role(&db, &fixture.role.0)
        .unwrap()
        .begin(&grant(scope()))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            TenantError::NotInstalled {
                source: Some(_),
                ..
            }
        ),
        "{error}"
    );

    admin(&format!("GRANT \"{}\" TO \"{}\"", fixture.role.0, login.0)).await;
    let tenant = Tenant::install_with_role(&db, &fixture.role.0)
        .await
        .unwrap();
    tenant.begin(&grant(scope())).await.unwrap();
    db.close().await;
}

#[tokio::test]
async fn an_unsafe_role_is_refused() {
    for (attributes, expected) in [
        ("LOGIN", "it can log in"),
        ("CREATEDB", "it has CREATEDB"),
        ("CREATEROLE", "it has CREATEROLE"),
    ] {
        let fixture = Fixture::bare().await;
        admin(&format!("CREATE ROLE \"{}\" {attributes}", fixture.role.0)).await;
        let error = Tenant::install_with_role(fixture.db(), &fixture.role.0)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, TenantError::UnsafeRole { reason, .. } if *reason == expected),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_role_that_is_a_member_of_another_is_refused() {
    let parent = Role(unique("kt_parent"));
    let fixture = Fixture::bare().await;
    admin(&format!(
        "CREATE ROLE \"{}\"; CREATE ROLE \"{}\" NOLOGIN IN ROLE \"{}\"",
        parent.0, fixture.role.0, parent.0
    ))
    .await;
    let error = Tenant::install_with_role(fixture.db(), &fixture.role.0)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            TenantError::UnsafeRole {
                reason: "it is a member of another role",
                ..
            }
        ),
        "{error}"
    );
}

#[tokio::test]
async fn one_database_has_one_tenant_role() {
    let other = Role(unique("kt_other"));
    let fixture = Fixture::bare().await;
    fixture.install().await;
    let error = Tenant::install_with_role(fixture.db(), &other.0)
        .await
        .unwrap_err();
    assert!(matches!(error, TenantError::RoleMismatch { .. }), "{error}");
    let created: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)")
            .bind(&other.0)
            .fetch_one(fixture.db().pool())
            .await
            .unwrap();
    assert!(!created, "a refused install must not create the role");
}

#[tokio::test]
async fn bad_names_and_missing_roles_are_errors() {
    let fixture = Fixture::bare().await;
    for name in ["none", "x\"; DROP ROLE y; --", "Upper"] {
        let installed = Tenant::install_with_role(fixture.db(), name).await;
        assert!(matches!(installed, Err(TenantError::InvalidRole(_))));
        let handle = Tenant::with_role(fixture.db(), name);
        assert!(matches!(handle, Err(TenantError::InvalidRole(_))));
    }
    let missing = Tenant::with_role(fixture.db(), &fixture.role.0).unwrap();
    let error = missing.begin(&grant(scope())).await.unwrap_err();
    assert!(matches!(error, TenantError::NotInstalled { .. }), "{error}");
    let error = missing
        .check_registry(&TableRegistry::default(), &[])
        .await
        .unwrap_err();
    assert!(matches!(error, TenantError::NotInstalled { .. }), "{error}");
}

/// Inside a tenant transaction only the scope function is callable; the migration helpers are
/// refused before they run, whatever they would try to do.
#[tokio::test]
async fn the_tenant_role_cannot_call_the_admin_functions() {
    let (fixture, tenant) = Fixture::with_tables().await;
    for call in [
        "SELECT kit.enable_tenant_rls('app.users')",
        "SELECT kit.grant_tenant_read('app.users', ARRAY['email'])",
        "SELECT kit.grant_tenant_sequences('{app.notes}')",
        "SELECT kit.tenant_role()",
    ] {
        let mut tx = tenant.begin(&grant(scope())).await.unwrap();
        let error = sqlx::query(call).execute(tx.conn()).await.unwrap_err();
        assert_eq!(common::code(&error), "42501", "{call}");
        tx.rollback().await.unwrap();
    }
    let mut tx = tenant.begin(&grant(scope())).await.unwrap();
    sqlx::query("SELECT kit.current_scope()")
        .execute(tx.conn())
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    drop(fixture);
}
