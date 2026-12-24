//! Fixtures for the source scans: what must be refused and what must pass.

#![allow(
    clippy::unwrap_used,
    reason = "test helpers: a failing test is the point"
)]

use std::fs;
use std::path::{Path, PathBuf};

use kit_tenant::boundary::{Check, scan, scan_dirs};

fn constructs(source: &str, check: Check) -> Vec<&'static str> {
    scan(source, &[check]).iter().map(|f| f.construct).collect()
}

#[test]
fn scope_escapes_are_refused_in_any_spelling() {
    for (source, expected) in [
        ("SELECT set_config('app.scope_id', $1, true)", "set_config("),
        (
            "select PG_CATALOG.Set_Config\n\t ('role','x',true)",
            "set_config(",
        ),
        (r#"SELECT "set_config" ('a','b',true)"#, "set_config("),
        ("SELECT set_config/* hi */('a','b',true)", "set_config("),
        ("SET ROLE admin", "SET ROLE"),
        ("sEt   \n  rOlE none", "SET ROLE"),
        ("SET LOCAL ROLE x", "SET ROLE"),
        ("SET SESSION ROLE x", "SET ROLE"),
        ("SET/* a /* nested */ b */ROLE x", "SET ROLE"),
        ("SET -- why\n ROLE x", "SET ROLE"),
        (r#"query("SET\n\tROLE x")"#, "SET ROLE"),
        ("\"SET \\\n   ROLE x\"", "SET ROLE"),
        ("SET role = 'x'", "SET ROLE"),
        (r#"query("SET role TO x")"#, "SET ROLE"),
        ("UPDATE t SET a = 1; SET role = 'x'", "SET ROLE"),
        ("SET LOCAL role = 'x'", "SET ROLE"),
        // The word `update` alone does not make it a column.
        (
            r#"pub async fn update(tx: &mut TenantTx) { sqlx::query("SET role = 'app_owner'")"#,
            "SET ROLE",
        ),
        ("fn update() { run(\"SET role = 'x'\") }", "SET ROLE"),
        ("SELECT 1 FOR UPDATE\", \"SET role = 'x'", "SET ROLE"),
        ("-- then update members\nSET role = 'x'", "SET ROLE"),
        ("update SET role = 'x'", "SET ROLE"),
        ("UPDATE a.b.c SET role = 'x'", "SET ROLE"),
        ("UPDATE t SET a = 1, b = 2 SET role = 'x'", "SET ROLE"),
        ("UPDATE t SET LOCAL role = 'x'", "SET ROLE"),
        ("UPDATE {table} SET role = $1", "SET ROLE"),
        ("RESET ROLE", "RESET ROLE"),
        ("reset\r\nrole;", "RESET ROLE"),
        ("RESET /* c */ ROLE", "RESET ROLE"),
        ("SET SESSION AUTHORIZATION bob", "SET SESSION AUTHORIZATION"),
        (
            "set local session authorization default",
            "SET SESSION AUTHORIZATION",
        ),
        ("RESET SESSION AUTHORIZATION", "RESET SESSION AUTHORIZATION"),
        (
            "CREATE FUNCTION f() ... security\n definer",
            "SECURITY DEFINER",
        ),
        ("EXTERNAL SECURITY DEFINER", "SECURITY DEFINER"),
        ("SET app.scope_id = 'x'", "SET app.scope_id"),
        ("set local APP . SCOPE_ID to ''", "SET app.scope_id"),
        // What stays on the connection for the next transaction.
        (
            "CREATE TEMP TABLE IF NOT EXISTS batch (id int)",
            "CREATE TEMP",
        ),
        ("create local temporary table b as select 1", "CREATE TEMP"),
        (
            "CREATE TEMP TABLE a (i int); CREATE TABLE b () ON COMMIT DROP",
            "CREATE TEMP",
        ),
        (
            "CREATE TEMP TABLE a (i int) ON COMMIT DELETE ROWS",
            "CREATE TEMP",
        ),
        ("CREATE OR REPLACE TEMP VIEW v AS SELECT 1", "CREATE TEMP"),
        ("CREATE TABLE pg_temp.batch (id int)", "pg_temp."),
        ("SELECT * INTO TEMP batch FROM notes", "INTO TEMP"),
        ("DECLARE c CURSOR WITH HOLD FOR SELECT 1", "WITH HOLD"),
        // Comments and strings are scanned too.
        ("// never RESET ROLE here", "RESET ROLE"),
        (r#"let url = "https://x"; run("RESET ROLE")"#, "RESET ROLE"),
        ("'-- not a comment' RESET ROLE", "RESET ROLE"),
    ] {
        assert_eq!(
            constructs(source, Check::ScopeEscape),
            [expected],
            "{source:?}"
        );
    }
}

#[test]
fn ordinary_sql_and_code_pass() {
    for source in [
        "UPDATE members SET role = $1 WHERE id = $2",
        "UPDATE \"members\" AS m\n   SET role = 'admin'",
        "update only app.members * as m set ROLE = $1",
        "UPDATE app.members m SET role = $1",
        "UPDATE ONLY members SET role = $1",
        "WITH x AS (SELECT 1) UPDATE members /* why */ SET name = 'a', role = 'b'",
        "INSERT INTO m VALUES (1) ON CONFLICT (id) DO UPDATE SET role = excluded.role",
        "UPDATE members SET name = $1, role = $2",
        "ALTER TABLE m ALTER COLUMN role SET DEFAULT 'member'",
        "REFERENCES users ON DELETE SET NULL",
        "SELECT current_setting('app.scope_id', true)",
        "CREATE FUNCTION f() ... SECURITY INVOKER",
        "let settings_config = set_configuration(x); // offset role",
        "SET LOCAL statement_timeout = 5; SET search_path = app",
        "/* roles are set by the guard */ SELECT 1",
        "CREATE TEMP TABLE batch (id int) ON COMMIT DROP",
        "CREATE TEMPORARY TABLE batch ON COMMIT DROP AS SELECT 1",
        "INSERT INTO temperatures VALUES (1)",
        "SET LOCAL search_path = pg_catalog, pg_temp",
        "WITH hold AS (SELECT 1) SELECT * FROM hold",
        "",
    ] {
        assert_eq!(
            constructs(source, Check::ScopeEscape),
            [""; 0],
            "{source:?}"
        );
    }
}

#[test]
fn root_database_types_are_refused() {
    assert_eq!(
        constructs("use kit_db::{Db, new_id};", Check::RootAccess),
        ["Db"]
    );
    assert_eq!(
        constructs(
            "fn f(p: &sqlx::PgPool, m: &MaintenanceDb) { PgPoolOptions::new(); }",
            Check::RootAccess
        ),
        ["MaintenanceDb", "PgPool", "PgPoolOptions"]
    );
    assert_eq!(
        constructs("state.db.pool().begin().await", Check::RootAccess),
        [".pool()"]
    );
    assert_eq!(
        constructs("state.sweeps\n    .db()\n    .pool()", Check::RootAccess),
        [".db()", ".pool()"]
    );
    for allowed in [
        "use kit_tenant::{Tenant, TenantTx}; use kit_db::sqlx; let db = 1;",
        "async fn f(conn: &mut PgConnection) { conn.connect_timeout(); }",
        "use sqlx::{Connection, PgConnection}; let pool = 1;",
    ] {
        assert_eq!(constructs(allowed, Check::RootAccess), [""; 0], "{allowed}");
    }
}

#[test]
fn connections_of_ones_own_are_refused() {
    for (source, expected) in [
        ("fn f(p: &sqlx::Pool<sqlx::Postgres>) {}", "Pool"),
        ("PoolOptions::<Postgres>::new()", "PoolOptions"),
        (
            "let o: PgConnectOptions = url.parse()?;",
            "PgConnectOptions",
        ),
        ("PgListener::connect(url)", "PgListener"),
        ("sqlx::AnyPool::connect(url)", "AnyPool"),
        ("AnyPoolOptions::new()", "AnyPoolOptions"),
        ("AnyConnectOptions::from_str(url)", "AnyConnectOptions"),
        ("PgConnection::connect(url).await", "Connection::connect"),
        (
            "PgConnection ::\n connect_with(&options)",
            "Connection::connect",
        ),
        (
            "<PgConnection as Connection>::connect(url)",
            "Connection::connect",
        ),
        ("AnyConnection::connect(url)", "Connection::connect"),
    ] {
        assert_eq!(
            constructs(source, Check::RootAccess),
            [expected],
            "{source:?}"
        );
    }
}

#[test]
fn grant_issuing_is_refused() {
    assert_eq!(
        constructs("let i = GrantIssuer::new_for_guard();", Check::GrantIssue),
        ["GrantIssuer"]
    );
    assert_eq!(
        constructs("ScopeGrant ::\n issue(&i, s)", Check::GrantIssue),
        ["ScopeGrant::issue"]
    );
    let holder = "fn f(g: &ScopeGrant) { g.scope(); }";
    assert_eq!(constructs(holder, Check::GrantIssue), [""; 0]);
}

/// An empty directory below Cargo's scratch space.
fn tree(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("guard")).unwrap();
    root
}

#[test]
fn directories_are_scanned_with_lines_and_allowed_paths() {
    let root = tree("scan");
    fs::write(root.join("a.rs"), "fn f() {}\n// RESET ROLE\n").unwrap();
    fs::write(root.join("b.sql"), "SELECT 1;\nSET ROLE x;").unwrap();
    fs::write(root.join("notes.md"), "RESET ROLE").unwrap();
    fs::write(root.join("guard/g.rs"), "GrantIssuer RESET ROLE").unwrap();

    let found = scan_dirs(&[&root], &["guard"], Check::ALL).unwrap();
    let lines: Vec<String> = found.iter().map(ToString::to_string).collect();
    assert_eq!(
        lines,
        [
            format!("{}:2: RESET ROLE", root.join("a.rs").display()),
            format!("{}:2: SET ROLE", root.join("b.sql").display()),
        ]
    );
    let all = scan_dirs(&[&root], &["a.rs", "b.sql"], Check::ALL).unwrap();
    assert_eq!(all.len(), 2, "the guard is scanned when not allowed");
}

#[test]
fn a_scan_that_would_read_nothing_is_an_error() {
    let root = tree("nothing");
    assert!(scan_dirs(&[&root], &[], Check::ALL).is_err());
    fs::write(root.join("a.rs"), "RESET ROLE").unwrap();
    assert!(scan_dirs(&[&root], &[""], Check::ALL).is_err());
    assert_eq!(scan_dirs(&[&root], &[], Check::ALL).unwrap().len(), 1);
}

#[test]
fn a_tree_that_cannot_be_fully_read_is_an_error() {
    let root = tree("broken");
    assert!(scan_dirs(&[&root.join("absent")], &[], Check::ALL).is_err());
    fs::write(root.join("binary.rs"), [0xff, 0xfe]).unwrap();
    assert!(scan_dirs(&[&root], &[], Check::ALL).is_err());
    #[cfg(unix)]
    {
        let root = tree("linked");
        std::os::unix::fs::symlink(root.join("guard"), root.join("link")).unwrap();
        assert!(scan_dirs(&[&root], &[], Check::ALL).is_err());
    }
}
