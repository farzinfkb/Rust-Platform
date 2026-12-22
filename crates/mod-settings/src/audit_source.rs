//! Read-only audit source over this module's own audit tables. Summaries are
//! masked: only allow-listed keys and identifier-shaped values, never reasons, notes or contact data.

use async_trait::async_trait;
use ports::audit::{self, AuditCursor, AuditEntry, AuditFilter, AuditSource, SqlSource, summary};
use ports::{PgConnection, PortError};
use serde_json::Value;

/// Stateless: reads inside the caller's connection.
#[derive(Debug, Clone, Copy, Default)]
pub struct AuditService;

fn summarize_0(_a: &str, m: &Value) -> String {
    summary::join(&[
        summary::facts(m, &["group"]),
        summary::changed_keys(&m["before"], &m["after"]),
    ])
}
static SOURCES: &[SqlSource] = &[SqlSource {
    source: "settings",
    inner_sql: "SELECT id, at AS at, actor_id AS actor, 'settings.update' AS action, 'settings' AS object_kind, NULL::uuid AS object_id, jsonb_build_object('group', group_key, 'before', before, 'after', after) AS meta FROM settings.audit",
    kinds: &["settings"],
    summarize: summarize_0,
}];

#[async_trait]
impl AuditSource for AuditService {
    fn source(&self) -> &'static str {
        "settings"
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
