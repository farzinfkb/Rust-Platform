//! The limits of a workspace.

use std::collections::HashSet;

use kit_db::{Uuid, new_id};
use kit_tenant::ScopeId;
use serde::Serialize;
use sqlx::{Connection as _, PgConnection};

use crate::core::{LimitRule, MAX_LIMITS, Period};
use crate::ledger::signed;
use crate::{AiUsage, UsageError};

/// A limit as it is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Limit {
    /// Its id. A new one each time the limits are replaced.
    pub id: Uuid,
    /// What it says.
    #[serde(flatten)]
    pub rule: LimitRule,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    task: Option<String>,
    model: Option<String>,
    period: String,
    cap_micro_usd: Option<i64>,
    cap_requests: Option<i64>,
    warn_percent: Option<i32>,
}

impl From<Row> for Limit {
    fn from(row: Row) -> Self {
        Self {
            id: row.id,
            rule: LimitRule {
                task: row.task,
                model: row.model,
                period: Period::parse(&row.period).unwrap_or(Period::Day),
                cap_micro_usd: row.cap_micro_usd.map(i64::unsigned_abs),
                cap_requests: row.cap_requests.map(i64::unsigned_abs),
                warn_percent: row.warn_percent.and_then(|percent| percent.try_into().ok()),
            },
        }
    }
}

/// One change or one call of a workspace at a time, until the end of the transaction.
pub(crate) async fn lock(conn: &mut PgConnection, scope: ScopeId) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('ai_usage:' || $1::text, 0))")
        .bind(scope.as_uuid())
        .execute(conn)
        .await?;
    Ok(())
}

impl AiUsage {
    /// The limits of a workspace, in their order.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn limits(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
    ) -> Result<Vec<Limit>, UsageError> {
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, task, model, period, cap_micro_usd, cap_requests, warn_percent
               FROM ai_usage.limits WHERE scope_id = $1 ORDER BY position LIMIT $2",
        )
        .bind(scope.as_uuid())
        .bind(signed(MAX_LIMITS as u64))
        .fetch_all(conn)
        .await?;
        Ok(rows.into_iter().map(Limit::from).collect())
    }

    /// Replaces all limits of a workspace. When a call hits several, it is refused by the first.
    ///
    /// # Errors
    ///
    /// [`UsageError::InvalidField`], [`UsageError::DuplicateLimit`], [`UsageError::TooManyLimits`], or a database error.
    pub async fn set_limits(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        rules: &[LimitRule],
    ) -> Result<Vec<Limit>, UsageError> {
        if rules.len() > MAX_LIMITS {
            return Err(UsageError::TooManyLimits);
        }
        let mut seen = HashSet::new();
        for rule in rules {
            rule.check().map_err(UsageError::InvalidField)?;
            if rule
                .task
                .as_deref()
                .is_some_and(|task| self.task(task).is_none())
            {
                return Err(UsageError::InvalidField("task"));
            }
            if !seen.insert(rule.key()) {
                return Err(UsageError::DuplicateLimit);
            }
        }
        let ids: Vec<_> = rules.iter().map(|_| new_id()).collect();
        let of = |pick: fn(&LimitRule) -> Option<u64>| -> Vec<Option<i64>> {
            rules.iter().map(|rule| pick(rule).map(signed)).collect()
        };
        let mut tx = conn.begin().await?;
        lock(&mut tx, scope).await?;
        sqlx::query("DELETE FROM ai_usage.limits WHERE scope_id = $1")
            .bind(scope.as_uuid())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO ai_usage.limits
                    (id, scope_id, task, model, period, cap_micro_usd, cap_requests, warn_percent, position)
             SELECT r.id, $2, r.task, r.model, r.period, r.money, r.requests, r.warn::integer, r.n
               FROM unnest($1::uuid[], $3::text[], $4::text[], $5::text[], $6::bigint[], $7::bigint[], $8::bigint[])
                    WITH ORDINALITY AS r (id, task, model, period, money, requests, warn, n)",
        )
        .bind(&ids)
        .bind(scope.as_uuid())
        .bind(rules.iter().map(|rule| rule.task.as_deref()).collect::<Vec<_>>())
        .bind(rules.iter().map(|rule| rule.model.as_deref()).collect::<Vec<_>>())
        .bind(rules.iter().map(|rule| rule.period.as_str()).collect::<Vec<_>>())
        .bind(of(|rule| rule.cap_micro_usd))
        .bind(of(|rule| rule.cap_requests))
        .bind(of(|rule| rule.warn_percent.map(u64::from)))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let rules = rules.iter().cloned();
        let limits = ids
            .into_iter()
            .zip(rules)
            .map(|(id, rule)| Limit { id, rule });
        Ok(limits.collect())
    }
}
