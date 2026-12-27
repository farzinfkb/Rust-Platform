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
    summary::facts(
        m,
        &[
            "from",
            "to",
            "role",
            "name",
            "name_before",
            "name_after",
            "roles",
            "sessions_revoked",
            "lock_cleared",
            "throttle_cleared",
            "passkey_id",
            "passkeys_removed",
            "notice_id",
            "kind",
            "kyc_level",
            "description_changed",
            "display_name_changed",
            "method",
            "via",
        ],
    )
}
static SOURCES: &[SqlSource] = &[SqlSource {
    source: "auth",
    inner_sql: "SELECT id, created_at AS at, actor_id AS actor, 'auth.' || action AS action, target_kind AS object_kind, target_id AS object_id, detail AS meta FROM auth.admin_audit",
    kinds: &["role", "staff", "user"],
    summarize: summarize_0,
}];

#[async_trait]
impl AuditSource for AuditService {
    fn source(&self) -> &'static str {
        "auth"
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
