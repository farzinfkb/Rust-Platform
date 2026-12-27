//! Read-only audit source over this module's own audit tables. Summaries are
//! masked: only allow-listed keys and identifier-shaped values, never reasons, notes or contact data.

use async_trait::async_trait;
use ports::audit::{self, AuditCursor, AuditEntry, AuditFilter, AuditSource, SqlSource, summary};
use ports::{PgConnection, PortError};
use serde_json::Value;

/// Stateless: reads inside the caller's connection.
#[derive(Debug, Clone, Copy, Default)]
pub struct AuditService;

fn summarize_credit_limit(_a: &str, m: &Value) -> String {
    summary::facts(m, &["old_limit", "new_limit"])
}

/// The amount is signed and in the currency's minor unit (rials, cents).
fn summarize_adjustment(_a: &str, m: &Value) -> String {
    summary::facts(m, &["amount_minor", "currency"])
}

static SOURCES: &[SqlSource] = &[
    SqlSource {
        source: "wallet",
        inner_sql: "SELECT id, created_at AS at, actor AS actor, 'wallet.credit_limit_change' AS action, 'wallet_account' AS object_kind, account_id AS object_id, jsonb_build_object('old_limit', old_limit, 'new_limit', new_limit) AS meta FROM wallet.credit_changes",
        kinds: &["wallet_account"],
        summarize: summarize_credit_limit,
    },
    // Staff adjustments: the ledger is their record. The object is the customer. Only a customer's
    // entry has a balance_after, so the sign is the customer's side.
    SqlSource {
        source: "wallet",
        inner_sql: "SELECT t.id, t.created_at AS at, t.actor AS actor, 'wallet.adjustment' AS action, 'user' AS object_kind, t.subject_id AS object_id, COALESCE((SELECT jsonb_build_object('amount_minor', e.amount, 'currency', e.currency) FROM wallet.entries e WHERE e.transaction_id = t.id AND e.balance_after IS NOT NULL LIMIT 1), '{}'::jsonb) AS meta FROM wallet.transactions t WHERE t.kind = 'adjustment'",
        kinds: &["user"],
        summarize: summarize_adjustment,
    },
];

#[async_trait]
impl AuditSource for AuditService {
    fn source(&self) -> &'static str {
        "wallet"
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
