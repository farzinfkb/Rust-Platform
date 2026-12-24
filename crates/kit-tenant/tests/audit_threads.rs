//! The audit beside other threads. A test binary of its own, because `tracing` remembers for the
//! whole process who wants an event.

use kit_tenant::TableRegistry;
use kit_tenant::audit::SqlAudit;

/// An event like the one `sqlx` emits for a statement.
fn execute() {
    tracing::debug!(target: "sqlx::query", summary = "SELECT 1");
}

#[tokio::test]
async fn an_event_first_reached_by_another_thread_is_still_recorded() {
    let audit = SqlAudit::new(TableRegistry::default());
    let watched = audit.watch(async { execute() });
    std::thread::spawn(execute).join().expect("the thread runs");
    watched.await;
    assert_eq!(audit.statements(), ["SELECT 1"]);
}
