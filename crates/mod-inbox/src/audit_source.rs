//! Read-only audit source over this module's own audit tables. Summaries are
//! masked: only allow-listed keys and identifier-shaped values, never reasons, notes or contact data.

use async_trait::async_trait;
use ports::audit::{self, AuditCursor, AuditEntry, AuditFilter, AuditSource, SqlSource, summary};
use ports::{PgConnection, PortError};
use serde_json::Value;

/// Stateless: reads inside the caller's connection.
#[derive(Debug, Clone, Copy, Default)]
pub struct AuditService;

/// `audience` of a new broadcast, `fields` a change touched (names only), `recipients` of a send.
fn summarize_0(_a: &str, m: &Value) -> String {
    summary::facts(m, &["audience", "fields", "recipients"])
}
static SOURCES: &[SqlSource] = &[
    SqlSource {
        source: "inbox",
        inner_sql: "SELECT id, created_at AS at, actor_id AS actor, 'inbox.' || action AS action, 'broadcast' AS object_kind, broadcast_id AS object_id, meta AS meta FROM inbox.broadcast_audit",
        kinds: &["broadcast"],
        summarize: summarize_0,
    },
    // A staff message to chosen users: the count only, never the reason, the
    // text or an id of a recipient.
    SqlSource {
        source: "inbox",
        inner_sql: "SELECT id, created_at AS at, actor_id AS actor, 'inbox.send' AS action, 'notification_send' AS object_kind, id AS object_id, jsonb_build_object('recipients', delivered) AS meta FROM inbox.targeted_sends",
        kinds: &["notification_send"],
        summarize: summarize_0,
    },
];

#[async_trait]
impl AuditSource for AuditService {
    fn source(&self) -> &'static str {
        "inbox"
    }

    fn sql_sources(&self) -> &'static [SqlSource] {
        SOURCES
    }

    async fn entries(
        &self,
        conn: &mut PgConnection,
        filter: &AuditFilter,
        after: Option<&AuditCursor>,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, PortError> {
        audit::run_all(SOURCES, conn, filter, after, limit).await
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_kinds_written_in_the_sql_are_listed() {
        for source in super::SOURCES {
            let written = source.literal_kinds();
            assert!(!written.is_empty(), "{}", source.source);
            for kind in written {
                assert!(source.kinds.contains(&kind.as_str()), "{kind}");
            }
        }
    }
}
