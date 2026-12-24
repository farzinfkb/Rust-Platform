//! The classification check: one clean schema and a fixture for every kind of problem.

#![allow(
    clippy::unwrap_used,
    reason = "test helpers: a failing test is the point"
)]

mod common;

use common::{Fixture, admin, exec};
use kit_tenant::{RegistryProblem as P, TableClass, TableEntry, TableRegistry};

const TENANT: TableClass = TableClass::Tenant {
    scope_column: "scope_id",
};
const CLOSED: TableClass = TableClass::Global {
    tenant_readable_columns: &[],
};
const NAMES: TableClass = TableClass::Global {
    tenant_readable_columns: &["id", "name"],
};

const fn entry(schema: &'static str, table: &'static str, class: TableClass) -> TableEntry {
    TableEntry {
        schema,
        table,
        class,
    }
}

fn registry(entries: &[TableEntry]) -> TableRegistry {
    TableRegistry::new(&[entries]).unwrap()
}

#[tokio::test]
async fn a_correct_schema_has_no_problem() {
    let (fixture, tenant) = Fixture::with_tables().await;
    exec(
        fixture.db(),
        "SELECT kit.grant_tenant_read('app.users', ARRAY['id', 'name']);
         CREATE TABLE app.secrets (k text);
         CREATE VIEW app.notes_view WITH (security_invoker = true) AS SELECT * FROM app.notes;
         CREATE TABLE app.events (scope_id uuid NOT NULL, at int NOT NULL) PARTITION BY RANGE (at);
         CREATE TABLE app.events_1 PARTITION OF app.events FOR VALUES FROM (0) TO (10);
         SELECT kit.enable_tenant_rls('app.events');",
    )
    .await;
    let registry = registry(&[
        entry("app", "notes", TENANT),
        entry("app", "events", TENANT),
        entry("app", "users", NAMES),
        entry("app", "secrets", CLOSED),
        entry("app", "notes_view", TableClass::Internal),
        entry("kit", "schema_migrations", TableClass::Internal),
    ]);
    let problems = tenant
        .check_registry(&registry, &["app", "kit"])
        .await
        .unwrap();
    assert_eq!(problems, []);
}

#[tokio::test]
async fn unclassified_missing_and_unchecked_tables_are_reported() {
    let (fixture, tenant) = Fixture::with_tables().await;
    let registry = registry(&[
        entry("app", "notes", TENANT),
        entry("app", "gone", CLOSED),
        entry("other", "thing", CLOSED),
    ]);
    exec(fixture.db(), "CREATE SCHEMA other").await;
    let problems = tenant.check_registry(&registry, &["app"]).await.unwrap();
    assert_eq!(
        problems,
        [
            P::Unclassified {
                table: "app.users".into()
            },
            P::MissingTable {
                table: "app.gone".into()
            },
            P::SchemaNotChecked {
                table: "other.thing".into()
            },
        ]
    );
}

/// One table per defect of a tenant table, each with the single problem it must produce.
#[tokio::test]
async fn each_tenant_table_defect_is_reported() {
    let fixture = Fixture::bare().await;
    let tenant = fixture.install().await;
    let cases = [
        ("a_no_column", "ALTER TABLE t DROP COLUMN scope_id CASCADE"),
        ("b_nullable", "ALTER TABLE t ALTER scope_id DROP NOT NULL"),
        ("c_no_rls", "ALTER TABLE t DISABLE ROW LEVEL SECURITY"),
        ("d_not_forced", "ALTER TABLE t NO FORCE ROW LEVEL SECURITY"),
        ("e_no_policy", "DROP POLICY kit_scope ON t"),
        ("f_altered", "ALTER POLICY kit_scope ON t USING (true)"),
        ("g_to_public", "ALTER POLICY kit_scope ON t TO PUBLIC"),
        ("h_extra", "CREATE POLICY open ON t USING (true)"),
        ("i_no_grant", "REVOKE SELECT ON t FROM tenant_role"),
        ("j_truncate", "GRANT TRUNCATE ON t TO tenant_role"),
    ];
    exec(fixture.db(), "CREATE SCHEMA app").await;
    for (name, breakage) in cases {
        let breakage = breakage
            .replace("ON t", &format!("ON app.{name}"))
            .replace("TABLE t", &format!("TABLE app.{name}"))
            .replace("tenant_role", &format!("\"{}\"", fixture.role.0));
        exec(
            fixture.db(),
            &format!(
                "CREATE TABLE app.{name} (scope_id uuid NOT NULL);
                 SELECT kit.enable_tenant_rls('app.{name}');
                 {breakage};"
            ),
        )
        .await;
    }
    exec(
        fixture.db(),
        "CREATE TABLE app.k_text (scope_id text NOT NULL);
         ALTER TABLE app.k_text ENABLE ROW LEVEL SECURITY;
         ALTER TABLE app.k_text FORCE ROW LEVEL SECURITY;",
    )
    .await;
    let entries: Vec<TableEntry> = cases
        .iter()
        .map(|(name, _)| *name)
        .chain(["k_text"])
        .map(|name| entry("app", name, TENANT))
        .collect();

    let problems = tenant
        .check_registry(&registry(&entries), &["app"])
        .await
        .unwrap();
    let t = |name: &str| format!("app.{name}");
    assert_eq!(
        problems,
        [
            P::TenantNoScopeColumn {
                table: t("a_no_column")
            },
            // Dropping the column takes the policy with it.
            P::TenantNoPolicy {
                table: t("a_no_column")
            },
            P::TenantScopeNullable {
                table: t("b_nullable")
            },
            P::TenantRlsNotForced {
                table: t("c_no_rls")
            },
            P::TenantRlsNotForced {
                table: t("d_not_forced")
            },
            P::TenantNoPolicy {
                table: t("e_no_policy")
            },
            P::TenantPolicyMismatch {
                table: t("f_altered")
            },
            P::TenantPolicyMismatch {
                table: t("g_to_public")
            },
            P::TenantExtraPolicy {
                table: t("h_extra"),
                policy: "open".into()
            },
            P::TenantMissingGrant {
                table: t("i_no_grant")
            },
            P::TenantExcessGrant {
                table: t("j_truncate")
            },
            P::ScopeColumnWrongType { table: t("k_text") },
            P::TenantMissingGrant { table: t("k_text") },
            P::TenantNoPolicy { table: t("k_text") },
        ]
    );
}

#[tokio::test]
async fn privileges_and_relations_that_reach_past_rls_are_reported() {
    let (fixture, tenant) = Fixture::with_tables().await;
    let role = &fixture.role.0;
    exec(
        fixture.db(),
        &format!(
            "SELECT kit.grant_tenant_read('app.users', ARRAY['id', 'email']);
             CREATE TABLE app.writable (id int);
             GRANT UPDATE (id) ON app.writable TO \"{role}\";
             CREATE TABLE app.internal (id int);
             GRANT SELECT ON app.internal TO \"{role}\";
             CREATE VIEW app.owner_view AS SELECT * FROM app.notes;
             CREATE MATERIALIZED VIEW app.snapshot AS SELECT * FROM app.notes;
             CREATE TABLE app.parts (at int) PARTITION BY RANGE (at);
             CREATE TABLE app.parts_1 PARTITION OF app.parts FOR VALUES FROM (0) TO (10);
             GRANT SELECT ON app.parts_1 TO \"{role}\";"
        ),
    )
    .await;
    let registry = registry(&[
        entry("app", "notes", TENANT),
        entry("app", "users", NAMES),
        entry("app", "writable", CLOSED),
        entry("app", "internal", TableClass::Internal),
        entry("app", "owner_view", TableClass::Internal),
        entry("app", "snapshot", TableClass::Internal),
        entry("app", "parts", CLOSED),
    ]);
    let problems = tenant.check_registry(&registry, &["app"]).await.unwrap();
    let granted = |t: &str| P::GrantedToTenant { table: t.into() };
    let unsafe_relation = |t: &str| P::UnsafeRelation { table: t.into() };
    assert_eq!(
        problems,
        [
            granted("app.internal"),
            unsafe_relation("app.owner_view"),
            granted("app.parts_1"),
            unsafe_relation("app.snapshot"),
            granted("app.users"),
            // `name` was promised and `email` granted.
            P::GlobalMissingGrant {
                table: "app.users".into()
            },
            granted("app.writable"),
        ]
    );
}

#[tokio::test]
async fn a_promised_column_the_role_cannot_read_is_reported() {
    let (fixture, tenant) = Fixture::with_tables().await;
    let registry = registry(&[entry("app", "notes", TENANT), entry("app", "users", NAMES)]);
    let missing = [P::GlobalMissingGrant {
        table: "app.users".into(),
    }];
    let check = async || tenant.check_registry(&registry, &["app"]).await.unwrap();
    assert_eq!(check().await, missing, "no grant at all");
    exec(
        fixture.db(),
        "SELECT kit.grant_tenant_read('app.users', ARRAY['id']);",
    )
    .await;
    assert_eq!(check().await, missing, "one column of two");
    exec(
        fixture.db(),
        "SELECT kit.grant_tenant_read('app.users', ARRAY['name']);",
    )
    .await;
    assert_eq!(check().await, []);
}

#[tokio::test]
async fn a_promised_column_in_a_closed_schema_is_reported() {
    let (fixture, tenant) = Fixture::with_tables().await;
    exec(
        fixture.db(),
        &format!(
            "CREATE SCHEMA closed;
             CREATE TABLE closed.plans (id int, name text);
             GRANT SELECT (id, name) ON closed.plans TO \"{}\";",
            fixture.role.0
        ),
    )
    .await;
    let registry = registry(&[
        entry("app", "notes", TENANT),
        entry("app", "users", CLOSED),
        entry("closed", "plans", NAMES),
    ]);
    let problems = tenant.check_registry(&registry, &["app", "closed"]).await;
    assert_eq!(
        problems.unwrap(),
        [P::GlobalMissingGrant {
            table: "closed.plans".into()
        }]
    );
}

#[tokio::test]
async fn a_granted_table_in_a_forgotten_schema_is_reported() {
    let (fixture, tenant) = Fixture::with_tables().await;
    exec(
        fixture.db(),
        &format!(
            "CREATE SCHEMA billing;
             CREATE TABLE billing.bills (scope_id uuid NOT NULL);
             CREATE TABLE billing.runs (id int);
             GRANT SELECT ON billing.bills TO \"{}\";",
            fixture.role.0
        ),
    )
    .await;
    let registry = registry(&[entry("app", "notes", TENANT), entry("app", "users", CLOSED)]);
    assert_eq!(
        tenant.check_registry(&registry, &["app"]).await.unwrap(),
        [P::SchemaNotChecked {
            table: "billing.bills".into()
        }]
    );
}

#[tokio::test]
async fn foreign_keys_that_can_cross_scopes_are_reported() {
    let (fixture, tenant) = Fixture::with_tables().await;
    exec(
        fixture.db(),
        "ALTER TABLE app.notes ADD UNIQUE (scope_id, id), ADD parent bigint,
           ADD CONSTRAINT notes_parent FOREIGN KEY (parent) REFERENCES app.notes (id);
         CREATE TABLE app.tags (
           scope_id uuid NOT NULL, note bigint, author int REFERENCES app.users (id),
           CONSTRAINT loose FOREIGN KEY (note) REFERENCES app.notes (id) ON DELETE CASCADE,
           CONSTRAINT paired FOREIGN KEY (note, scope_id) REFERENCES app.notes (id, scope_id));
         SELECT kit.enable_tenant_rls('app.tags');
         CREATE TABLE app.events (scope_id uuid NOT NULL, at int NOT NULL, note bigint)
           PARTITION BY RANGE (at);
         CREATE TABLE app.events_1 PARTITION OF app.events FOR VALUES FROM (0) TO (10);
         ALTER TABLE app.events_1
           ADD CONSTRAINT of_a_part FOREIGN KEY (note) REFERENCES app.notes (id);
         SELECT kit.enable_tenant_rls('app.events');",
    )
    .await;
    let registry = registry(&[
        entry("app", "notes", TENANT),
        entry("app", "tags", TENANT),
        entry("app", "events", TENANT),
        entry("app", "users", CLOSED),
    ]);
    let crossing = |table: &str, constraint: &str| P::CrossScopeReference {
        table: table.into(),
        constraint: constraint.into(),
    };
    assert_eq!(
        tenant.check_registry(&registry, &["app"]).await.unwrap(),
        [
            crossing("app.events_1", "of_a_part"),
            crossing("app.notes", "notes_parent"),
            crossing("app.tags", "loose")
        ]
    );
}

#[tokio::test]
async fn a_tenant_table_below_a_shared_one_is_reported() {
    let (fixture, tenant) = Fixture::with_tables().await;
    exec(
        fixture.db(),
        "CREATE TABLE app.base (id int);
         SELECT kit.grant_tenant_read('app.base', ARRAY['id']);
         CREATE TABLE app.leaks (scope_id uuid NOT NULL) INHERITS (app.base);
         SELECT kit.enable_tenant_rls('app.leaks');
         CREATE TABLE app.more (extra int) INHERITS (app.notes);
         CREATE TABLE app.wider (name text) INHERITS (app.base);
         SELECT kit.grant_tenant_read('app.wider', ARRAY['id', 'name']);
         CREATE TABLE app.model (scope_id uuid NOT NULL);
         CREATE TABLE app.modelled () INHERITS (app.model);
         SELECT kit.enable_tenant_rls('app.modelled');
         CREATE TABLE app.log (scope_id uuid NOT NULL, at int NOT NULL) PARTITION BY RANGE (at);
         CREATE TABLE app.log_1 PARTITION OF app.log FOR VALUES FROM (0) TO (10)
           PARTITION BY RANGE (at);
         CREATE TABLE app.log_1_1 PARTITION OF app.log_1 FOR VALUES FROM (0) TO (5);
         SELECT kit.enable_tenant_rls('app.log');
         SELECT kit.enable_tenant_rls('app.log_1_1');",
    )
    .await;
    let registry = registry(&[
        entry("app", "notes", TENANT),
        entry("app", "users", CLOSED),
        entry(
            "app",
            "base",
            TableClass::Global {
                tenant_readable_columns: &["id"],
            },
        ),
        entry("app", "leaks", TENANT),
        // Read through `notes`, its rows are under the policy of `notes`.
        entry("app", "more", TableClass::Internal),
        // Shows more itself than its parent does.
        entry("app", "wider", NAMES),
        entry("app", "model", TableClass::Internal),
        entry("app", "modelled", TENANT),
        // Two levels below `log`.
        entry("app", "log", TENANT),
        entry("app", "log_1_1", TENANT),
    ]);
    assert_eq!(
        tenant.check_registry(&registry, &["app"]).await.unwrap(),
        [P::ParentOfOtherClass {
            table: "app.leaks".into(),
            parent: "app.base".into()
        }]
    );
}

#[tokio::test]
async fn a_role_made_unsafe_after_the_install_is_reported() {
    let fixture = Fixture::bare().await;
    let tenant = fixture.install().await;
    admin(&format!("ALTER ROLE \"{}\" LOGIN", fixture.role.0)).await;
    let problems = tenant
        .check_registry(&TableRegistry::default(), &[])
        .await
        .unwrap();
    assert_eq!(
        problems,
        [P::UnsafeRole {
            reason: "it can log in"
        }]
    );
}

#[test]
fn duplicates_are_refused() {
    let one = [entry("app", "notes", TENANT)];
    let two = [entry("app", "notes", CLOSED)];
    let error = TableRegistry::new(&[&one, &two]).unwrap_err();
    assert_eq!(error.to_string(), "table app.notes is classified twice");
}

#[test]
fn problems_read_as_sentences() {
    let table = || "app.t".to_owned();
    let all = [
        P::Unclassified { table: table() },
        P::MissingTable { table: table() },
        P::SchemaNotChecked { table: table() },
        P::UnsafeRelation { table: table() },
        P::TenantNoScopeColumn { table: table() },
        P::ScopeColumnWrongType { table: table() },
        P::TenantScopeNullable { table: table() },
        P::TenantRlsNotForced { table: table() },
        P::TenantNoPolicy { table: table() },
        P::TenantPolicyMismatch { table: table() },
        P::TenantMissingGrant { table: table() },
        P::TenantExcessGrant { table: table() },
        P::GlobalMissingGrant { table: table() },
        P::GrantedToTenant { table: table() },
        P::TenantExtraPolicy {
            table: table(),
            policy: "p".into(),
        },
        P::CrossScopeReference {
            table: table(),
            constraint: "c".into(),
        },
        P::ParentOfOtherClass {
            table: table(),
            parent: "app.p".into(),
        },
    ];
    for problem in all {
        assert!(problem.to_string().starts_with("app.t: "), "{problem:?}");
    }
    let role = P::UnsafeRole {
        reason: "it can log in",
    };
    assert_eq!(role.to_string(), "unsafe tenant role: it can log in");
}
