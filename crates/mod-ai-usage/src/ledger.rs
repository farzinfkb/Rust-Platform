//! The rows of calls: adding up what was used, and the periods it is added up over.

use chrono::{DateTime, Utc};
use kit_tenant::ScopeId;
use sqlx::{Connection as _, PgConnection, PgPool};

use crate::AiUsage;
use crate::core::{KeySource, LimitRule, Period, Tokens, Usage};
use crate::limits::lock;

/// How long calls are kept, in days.
pub const KEEP_DAYS: i32 = 400;

/// How many of the last calls of a model an estimate looks at.
const SAMPLE: i64 = 20;

/// Highest cost of one call that is believed, in millionths of a US dollar: a million dollars. Sums stay in range.
const MAX_COST: u64 = 1_000_000_000_000;

/// The first moment of a period and the first one after it.
pub(crate) type Span = (DateTime<Utc>, DateTime<Utc>);

/// The start and the end of the day and the month of now, and of those before.
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub(crate) struct Windows {
    day_before: DateTime<Utc>,
    day: DateTime<Utc>,
    day_end: DateTime<Utc>,
    month_before: DateTime<Utc>,
    month: DateTime<Utc>,
    month_end: DateTime<Utc>,
}

impl Windows {
    /// In a time zone that Postgres knows. A change of the clocks makes a day longer or shorter.
    pub(crate) async fn now(conn: &mut PgConnection, zone: &str) -> Result<Self, sqlx::Error> {
        Self::at(conn, zone, None).await
    }

    /// Those of a moment, and of now without one. Where the clocks go back at midnight, there are two of them on that
    /// day, and it begins with the first.
    pub(crate) async fn at(
        conn: &mut PgConnection,
        zone: &str,
        moment: Option<DateTime<Utc>>,
    ) -> Result<Self, sqlx::Error> {
        sqlx::query_as(
            "SELECT b.at[1] AS day_before, b.at[2] AS day, b.at[3] AS day_end,
                    b.at[4] AS month_before, b.at[5] AS month, b.at[6] AS month_end
               FROM (SELECT COALESCE($2, statement_timestamp()) AT TIME ZONE $1 AS here) x
              CROSS JOIN LATERAL (
                    SELECT date_trunc('day', here) AS day, date_trunc('month', here) AS month) y
              CROSS JOIN LATERAL (
                    SELECT array_agg(CASE WHEN (m.at - interval '1 hour') AT TIME ZONE $1 = m.here
                                          THEN m.at - interval '1 hour' ELSE m.at END ORDER BY m.n) AS at
                      FROM (SELECT t.here, t.here AT TIME ZONE $1 AS at, t.n
                              FROM unnest(ARRAY[day - interval '1 day', day, day + interval '1 day',
                                                month - interval '1 month', month, month + interval '1 month'])
                                   WITH ORDINALITY AS t (here, n)) m) b",
        )
        .bind(zone)
        .bind(moment)
        .fetch_one(conn)
        .await
    }

    pub(crate) fn current(&self, period: Period) -> Span {
        match period {
            Period::Day => (self.day, self.day_end),
            Period::Month => (self.month, self.month_end),
        }
    }

    pub(crate) fn previous(&self, period: Period) -> Span {
        match period {
            Period::Day => (self.day_before, self.day),
            Period::Month => (self.month_before, self.month),
        }
    }
}

/// What counts against each limit in its time, in the order given.
pub(crate) async fn used(
    conn: &mut PgConnection,
    scope: ScopeId,
    limits: &[(&LimitRule, Span)],
) -> Result<Vec<Usage>, sqlx::Error> {
    if limits.is_empty() {
        return Ok(Vec::new());
    }
    let tasks: Vec<_> = limits
        .iter()
        .map(|(rule, _)| rule.task.as_deref())
        .collect();
    let models: Vec<_> = limits
        .iter()
        .map(|(rule, _)| rule.model.as_deref())
        .collect();
    let starts: Vec<_> = limits.iter().map(|(_, window)| window.0).collect();
    let ends: Vec<_> = limits.iter().map(|(_, window)| window.1).collect();
    // The same as `LimitRule::counts_call`, and as `LimitRule::covers` while nobody knows which model answered.
    let sums: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT u.spent, u.requests
           FROM unnest($2::text[], $3::text[], $4::timestamptz[], $5::timestamptz[])
                WITH ORDINALITY AS r (task, model, start_at, end_at, n)
          CROSS JOIN LATERAL (
                SELECT COALESCE(sum(x.spent), 0)::bigint AS spent, COALESCE(sum(x.requests), 0)::bigint AS requests
                  FROM (SELECT s.spent_micro_usd AS spent, s.requests
                          FROM ai_usage.sums s
                         WHERE s.scope_id = $1 AND s.start_at >= r.start_at AND s.start_at < r.end_at
                           AND (r.task IS NULL OR s.task = r.task)
                           AND (r.model IS NULL OR s.model = r.model
                                OR (right(r.model, 1) = '/' AND starts_with(s.model, r.model)))
                         UNION ALL
                        SELECT l.spent_micro_usd, 1
                          FROM ai_usage.ledger l
                         WHERE l.scope_id = $1 AND l.created_at >= r.start_at AND l.created_at < r.end_at
                           AND l.served_model IS NULL AND l.status <> 'failed'
                           AND (r.task IS NULL OR l.task = r.task)
                           AND (r.model IS NULL OR EXISTS (
                                SELECT FROM unnest(l.routes) AS m (route)
                                 WHERE m.route = r.model
                                    OR (right(r.model, 1) = '/' AND starts_with(m.route, r.model))))) x) u
          ORDER BY r.n",
    )
    .bind(scope.as_uuid())
    .bind(tasks)
    .bind(models)
    .bind(starts)
    .bind(ends)
    .fetch_all(conn)
    .await?;
    Ok(sums.into_iter().map(usage).collect())
}

/// What the shared keys were used for since midnight in UTC.
pub(crate) async fn shared_today(
    conn: &mut PgConnection,
    scope: ScopeId,
) -> Result<u64, sqlx::Error> {
    let spent: i64 = sqlx::query_scalar(
        "SELECT ((SELECT COALESCE(sum(s.spent_micro_usd), 0) FROM ai_usage.sums s
                   WHERE s.scope_id = $1 AND s.key_source = 'shared' AND s.start_at >= d.midnight)
               + (SELECT COALESCE(sum(l.spent_micro_usd), 0) FROM ai_usage.ledger l
                   WHERE l.scope_id = $1 AND l.key_source = 'shared' AND l.created_at >= d.midnight
                     AND l.served_model IS NULL AND l.status <> 'failed'))::bigint
           FROM (SELECT date_trunc('day', statement_timestamp(), 'UTC') AS midnight) d",
    )
    .bind(scope.as_uuid())
    .fetch_one(conn)
    .await?;
    Ok(spent.unsigned_abs())
}

/// What the last calls of a model cost on average.
pub(crate) async fn average(
    conn: &mut PgConnection,
    scope: ScopeId,
    model: &str,
) -> Result<Option<u64>, sqlx::Error> {
    let average: Option<i64> = sqlx::query_scalar(
        "SELECT avg(cost_micro_usd)::bigint
           FROM (SELECT cost_micro_usd FROM ai_usage.ledger
                  WHERE scope_id = $1 AND model = $2 AND status = 'settled' AND cost_micro_usd IS NOT NULL
                  ORDER BY created_at DESC LIMIT $3) x",
    )
    .bind(scope.as_uuid())
    .bind(model)
    .bind(SAMPLE)
    .fetch_one(conn)
    .await?;
    Ok(average.map(i64::unsigned_abs))
}

/// A call that is about to leave.
pub(crate) struct Held<'a> {
    pub(crate) task: &'a str,
    /// The model, then what the gateway can put in its place.
    pub(crate) routes: &'a [String],
    pub(crate) source: KeySource,
    pub(crate) estimate: u64,
}

pub(crate) async fn hold(
    conn: &mut PgConnection,
    scope: ScopeId,
    call: &Held<'_>,
) -> Result<kit_db::Uuid, sqlx::Error> {
    let id = kit_db::new_id();
    sqlx::query(
        "INSERT INTO ai_usage.ledger (id, scope_id, task, model, routes, key_source, estimate_micro_usd)
         VALUES ($1, $2, $3, ($4::text[])[1], $4, $5, $6)",
    )
    .bind(id)
    .bind(scope.as_uuid())
    .bind(call.task)
    .bind(call.routes)
    .bind(call.source.as_str())
    .bind(signed(call.estimate))
    .execute(conn)
    .await?;
    Ok(id)
}

/// How a call ended.
#[derive(Debug)]
pub(crate) enum End {
    /// Nothing was used.
    Failed,
    /// It was charged, as far as anybody can tell.
    Settled {
        cost: Option<u64>,
        tokens: Option<Tokens>,
        served: Option<String>,
    },
}

/// Writes down how a call ended. One of which the model is known goes into the sums with the same statement, so that no
/// reader finds it twice or not at all. Returns when the call was made, unless it had ended before.
pub(crate) async fn settle(
    conn: &mut PgConnection,
    id: kit_db::Uuid,
    end: &End,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    let (status, cost, tokens, served) = match end {
        End::Failed => ("failed", None, None, None),
        End::Settled {
            cost,
            tokens,
            served,
        } => ("settled", *cost, *tokens, served.as_deref()),
    };
    sqlx::query_scalar(
        "WITH ended AS (
             UPDATE ai_usage.ledger
                SET status = $2, cost_micro_usd = $3, served_model = $4, input_tokens = $5, output_tokens = $6,
                    settled_at = clock_timestamp()
              WHERE id = $1 AND status = 'held'
             RETURNING *),
         added AS (
         INSERT INTO ai_usage.sums (scope_id, start_at, task, model, key_source, spent_micro_usd, requests)
         SELECT scope_id, date_bin('15 minutes', created_at, 'epoch'), task, served_model, key_source, spent_micro_usd, 1
           FROM ended WHERE served_model IS NOT NULL
         ON CONFLICT (scope_id, start_at, task, model, key_source) DO UPDATE
            SET spent_micro_usd = sums.spent_micro_usd + EXCLUDED.spent_micro_usd,
                requests = sums.requests + EXCLUDED.requests)
         SELECT created_at FROM ended",
    )
    .bind(id)
    .bind(status)
    .bind(cost.map(|cost| signed(cost.min(MAX_COST))))
    .bind(served)
    .bind(tokens.map(|tokens| signed(tokens.input_tokens)))
    .bind(tokens.map(|tokens| signed(tokens.output_tokens)))
    .fetch_optional(conn)
    .await
}

pub(crate) fn usage((spent, requests): (i64, i64)) -> Usage {
    Usage {
        micro_usd: spent.unsigned_abs(),
        requests: requests.unsigned_abs(),
    }
}

pub(crate) fn signed(number: u64) -> i64 {
    i64::try_from(number).unwrap_or(i64::MAX)
}

impl AiUsage {
    /// Deletes calls, sums and warnings older than [`KEEP_DAYS`], at most `limit` of each. Returns how many went.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn prune(&self, pool: &PgPool, limit: i64) -> Result<u64, sqlx::Error> {
        let mut gone = 0;
        for old in [
            "DELETE FROM ai_usage.ledger WHERE id = ANY (ARRAY(
                 SELECT id FROM ai_usage.ledger WHERE created_at <= now() - make_interval(days => $1)
                  ORDER BY created_at LIMIT $2 FOR UPDATE SKIP LOCKED))",
            "DELETE FROM ai_usage.sums WHERE ctid = ANY (ARRAY(
                 SELECT ctid FROM ai_usage.sums WHERE start_at <= now() - make_interval(days => $1)
                  ORDER BY start_at LIMIT $2 FOR UPDATE SKIP LOCKED))",
            "DELETE FROM ai_usage.warnings WHERE ctid = ANY (ARRAY(
                 SELECT ctid FROM ai_usage.warnings WHERE period_start <= now() - make_interval(days => $1)
                  ORDER BY period_start LIMIT $2 FOR UPDATE SKIP LOCKED))",
        ] {
            let done = sqlx::query(old).bind(KEEP_DAYS).bind(limit);
            gone += done.execute(pool).await?.rows_affected();
        }
        Ok(gone)
    }

    /// Deletes at most `limit` rows of each table of a workspace that goes, its keys and limits first. Returns how many
    /// there were: call it until that is 0, after the workspace can make no more calls.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn delete_scope(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        limit: i64,
    ) -> Result<u64, sqlx::Error> {
        let mut gone = 0;
        let mut tx = conn.begin().await?;
        lock(&mut tx, scope).await?;
        for rows in [
            "DELETE FROM ai_usage.provider_keys WHERE id = ANY (ARRAY(
                 SELECT id FROM ai_usage.provider_keys WHERE scope_id = $1 LIMIT $2))",
            "DELETE FROM ai_usage.limits WHERE id = ANY (ARRAY(
                 SELECT id FROM ai_usage.limits WHERE scope_id = $1 LIMIT $2))",
            "DELETE FROM ai_usage.model_rules WHERE id = ANY (ARRAY(
                 SELECT id FROM ai_usage.model_rules WHERE scope_id = $1 LIMIT $2))",
            "DELETE FROM ai_usage.ledger WHERE id = ANY (ARRAY(
                 SELECT id FROM ai_usage.ledger WHERE scope_id = $1 LIMIT $2))",
            "DELETE FROM ai_usage.sums WHERE ctid = ANY (ARRAY(
                 SELECT ctid FROM ai_usage.sums WHERE scope_id = $1 LIMIT $2))",
            "DELETE FROM ai_usage.warnings WHERE ctid = ANY (ARRAY(
                 SELECT ctid FROM ai_usage.warnings WHERE scope_id = $1 LIMIT $2))",
        ] {
            let done = sqlx::query(rows).bind(scope.as_uuid()).bind(limit);
            gone += done.execute(&mut *tx).await?.rows_affected();
        }
        tx.commit().await?;
        Ok(gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit_db::testing::TestDb;

    #[tokio::test]
    async fn a_day_with_two_midnights_begins_with_the_first() {
        let test = TestDb::new(&[]).await;
        let mut conn = test.db().pool().acquire().await.unwrap();
        // In Havana it was midnight twice on 2 November 2025, at 4:00 and at 5:00 in UTC. On 9 March there was none.
        for (moment, zone, start, end) in [
            (
                "2025-11-02T04:30:00Z",
                "America/Havana",
                "2025-11-02T04:00:00Z",
                "2025-11-03T05:00:00Z",
            ),
            (
                "2025-11-02T05:30:00Z",
                "America/Havana",
                "2025-11-02T04:00:00Z",
                "2025-11-03T05:00:00Z",
            ),
            (
                "2025-11-02T03:30:00Z",
                "America/Havana",
                "2025-11-01T04:00:00Z",
                "2025-11-02T04:00:00Z",
            ),
            (
                "2025-03-09T12:00:00Z",
                "America/Havana",
                "2025-03-09T05:00:00Z",
                "2025-03-10T04:00:00Z",
            ),
            (
                "2025-07-01T00:00:00Z",
                "Asia/Kathmandu",
                "2025-06-30T18:15:00Z",
                "2025-07-01T18:15:00Z",
            ),
        ] {
            let at = |text: &str| text.parse::<DateTime<Utc>>().unwrap();
            let windows = Windows::at(&mut conn, zone, Some(at(moment)))
                .await
                .unwrap();
            assert_eq!(
                windows.current(Period::Day),
                (at(start), at(end)),
                "{moment} {zone}"
            );
        }
        // The month begins elsewhere than in UTC.
        let moment = "2025-06-30T20:00:00Z".parse().ok();
        let windows = Windows::at(&mut conn, "Asia/Kathmandu", moment)
            .await
            .unwrap();
        let at = |text: &str| text.parse::<DateTime<Utc>>().unwrap();
        let july = (at("2025-06-30T18:15:00Z"), at("2025-07-31T18:15:00Z"));
        assert_eq!(windows.current(Period::Month), july);
        assert_eq!(
            windows.previous(Period::Month).0,
            at("2025-05-31T18:15:00Z")
        );
        drop(conn);
        test.cleanup().await;
    }
}
