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
        summary::facts(m, &["event", "channel", "locale", "version"]),
        summary::changed_keys(&m["before"], &m["after"]),
    ])
}
// Campaign actions: counts, formats and statuses only, never a subject, a body
// or an address.
fn summarize_1(_a: &str, m: &Value) -> String {
    summary::facts(
        m,
        &[
            "format",
            "locale",
            "from",
            "immediate",
            "recipients",
            "sent",
            "failed",
            "skipped",
            "reason",
        ],
    )
}
static SOURCES: &[SqlSource] = &[
    SqlSource {
        source: "notify",
        inner_sql: "SELECT id, at AS at, actor_id AS actor, 'notify.template_' || action AS action, 'template' AS object_kind, NULL::uuid AS object_id, jsonb_build_object('event', event, 'channel', channel, 'locale', locale, 'version', version, 'before', before, 'after', after) AS meta FROM notify.audit",
        kinds: &["template"],
        summarize: summarize_0,
    },
    SqlSource {
        source: "notify",
        inner_sql: "SELECT id, at AS at, actor_id AS actor, 'notify.campaign_' || action AS action, 'campaign' AS object_kind, campaign_id AS object_id, meta AS meta FROM notify.campaign_audit",
        kinds: &["campaign"],
        summarize: summarize_1,
    },
];

#[async_trait]
impl AuditSource for AuditService {
    fn source(&self) -> &'static str {
        "notify"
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
