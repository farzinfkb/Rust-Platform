//! What is recorded: a trace of every issued grant, and the statements of a watched future.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "test helpers: a failing test is the point"
)]

mod common;

use std::io;
use std::sync::{Arc, Mutex};

use common::{Fixture, grant, scope};
use kit_db::{new_id, sqlx};
use kit_tenant::audit::SqlAudit;
use kit_tenant::{GrantIssuer, ScopeGrant, ScopeId, TableClass, TableEntry, TableRegistry, Tenant};

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn every_issued_grant_is_audited() {
    let buffer = Buffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let scope = ScopeId::from_uuid(new_id());
    let grant = tracing::subscriber::with_default(subscriber, || {
        ScopeGrant::issue(&GrantIssuer::new_for_guard(), scope)
    });
    assert_eq!(grant.scope(), scope);
    assert_eq!(scope.to_string(), scope.as_uuid().to_string());

    let log = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("kit::tenant::audit"), "{log}");
    assert!(log.contains(&format!("scope={scope}")), "{log}");
}

fn registry() -> TableRegistry {
    TableRegistry::new(&[&[TableEntry {
        schema: "app",
        table: "notes",
        class: TableClass::Tenant {
            scope_column: "scope_id",
        },
    }]])
    .unwrap()
}

async fn run(tenant: &Tenant, statements: &[&'static str]) {
    let mut tx = tenant.begin(&grant(scope())).await.unwrap();
    for sql in statements {
        sqlx::query(*sql).execute(tx.conn()).await.unwrap();
    }
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn the_statements_of_a_watched_future_are_recorded_and_judged() {
    // Four words and more than four take different fields of the event.
    const SHORT: &str = "DELETE FROM app.notes";
    const LONG: &str = "SELECT body FROM app.notes\n WHERE id = 1";

    let (_fixture, tenant) = Fixture::with_tables().await;
    let audit = SqlAudit::new(registry());
    run(&tenant, &["SELECT count(*) FROM app.notes"]).await;
    assert!(audit.statements().is_empty(), "nothing is watched yet");

    let scoped = "SELECT body FROM app.notes WHERE scope_id = kit.current_scope()";
    audit.watch(run(&tenant, &[scoped])).await;
    assert!(audit.statements().iter().any(|s| s.trim() == scoped));
    audit.assert_clean();

    audit.watch(run(&tenant, &[SHORT, LONG, SHORT])).await;
    let found = audit.violations();
    let statements: Vec<&str> = found.iter().map(|v| v.statement.trim()).collect();
    assert_eq!(statements, [SHORT, LONG], "a repetition is reported once");
    assert_eq!(
        found[0].to_string(),
        "no scope condition for app.notes in:\nDELETE FROM app.notes"
    );

    let excused = audit
        .clone()
        .exempt("SELECT body FROM app.notes WHERE id = 1")
        .violations();
    assert_eq!(excused.len(), 1, "white space aside, word for word");
}

#[test]
#[should_panic(expected = "the audit recorded no statement")]
fn an_audit_that_saw_nothing_fails() {
    SqlAudit::new(registry()).assert_clean();
}

#[tokio::test]
#[should_panic(expected = "no scope condition for app.notes")]
async fn a_violation_fails_the_assertion() {
    let (_fixture, tenant) = Fixture::with_tables().await;
    let audit = SqlAudit::new(registry());
    audit
        .watch(run(&tenant, &["UPDATE app.notes SET body = 'x'"]))
        .await;
    audit.assert_clean();
}
