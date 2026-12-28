//! What a workspace used in this period and the last one.

use chrono::{DateTime, Utc};
use kit_tenant::ScopeId;
use serde::Serialize;
use sqlx::PgConnection;

use crate::core::{KeySource, Period, Tokens, Usage};
use crate::ledger::{self, Span, Windows, usage};
use crate::{AiUsage, Limit, UsageError};

/// Most lines of a report in both periods together. What was used most comes first, so only the smallest are missing;
/// totals always have everything.
pub const MAX_LINES: i64 = 1_000;

/// From when to when.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Window {
    /// The first moment.
    pub start: DateTime<Utc>,
    /// The first moment after it.
    pub end: DateTime<Utc>,
}

impl From<Span> for Window {
    fn from((start, end): Span) -> Self {
        Self { start, end }
    }
}

/// What one task, model or side used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageLine<T> {
    /// Which.
    pub name: T,
    /// How much.
    #[serde(flatten)]
    pub used: Usage,
    /// How long its prompts and answers were.
    #[serde(flatten)]
    pub tokens: Tokens,
}

/// What was used in a period. Lines are in the order of money, then calls. One whose calls all failed is there with zeros.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PeriodReport {
    /// The period.
    pub window: Window,
    /// Everything.
    pub total: Usage,
    /// How long all prompts and answers were.
    pub tokens: Tokens,
    /// By task.
    pub by_task: Vec<UsageLine<String>>,
    /// By the model that answered, or the one asked for when none did.
    pub by_model: Vec<UsageLine<String>>,
    /// By whose key it was.
    pub by_key: Vec<UsageLine<KeySource>>,
}

/// How far a limit is used up, in its own period whatever the report is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LimitState {
    /// The limit.
    #[serde(flatten)]
    pub limit: Limit,
    /// Its period now.
    pub window: Window,
    /// What counts against it.
    pub used: Usage,
    /// How much of it that is, in percent and rounded down. Can be more than 100.
    pub percent: u64,
    /// Whether nothing is left. A call can be refused before, when it may cost more than what is.
    pub reached: bool,
    /// The period before, against the limit as it is now.
    pub previous: PreviousUse,
}

/// What counted against a limit in the period before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PreviousUse {
    /// That period.
    pub window: Window,
    /// How much.
    pub used: Usage,
    /// The same in percent.
    pub percent: u64,
}

/// What a workspace used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageReport {
    /// The length of a period.
    pub period: Period,
    /// The time zone in which it begins.
    pub time_zone: String,
    /// The period of now.
    pub current: PeriodReport,
    /// The one before.
    pub previous: PeriodReport,
    /// Every limit.
    pub limits: Vec<LimitState>,
}

/// A sum over a period: of everything, or of one task, model or side.
#[derive(sqlx::FromRow)]
struct Line {
    current: bool,
    task: Option<String>,
    model: Option<String>,
    key_source: Option<String>,
    spent: i64,
    requests: i64,
    input_tokens: i64,
    output_tokens: i64,
}

impl AiUsage {
    /// What a workspace used in this period and the last one, and how far its limits are used up. `time_zone` as in
    /// [`Workspaces::time_zone`](crate::Workspaces::time_zone).
    ///
    /// # Errors
    ///
    /// A database error, also for a time zone that Postgres does not know.
    pub async fn report(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        time_zone: &str,
        period: Period,
    ) -> Result<UsageReport, UsageError> {
        let windows = Windows::now(conn, time_zone).await?;
        let (now, before) = (windows.current(period), windows.previous(period));
        // The sums over everything come first, then what was used most.
        let lines: Vec<Line> = sqlx::query_as(
            "SELECT created_at >= $3 AS current, task, counted_model AS model, key_source,
                    COALESCE(sum(spent_micro_usd), 0)::bigint AS spent,
                    count(*) FILTER (WHERE status <> 'failed') AS requests,
                    COALESCE(sum(input_tokens), 0)::bigint AS input_tokens,
                    COALESCE(sum(output_tokens), 0)::bigint AS output_tokens
               FROM ai_usage.ledger
              WHERE scope_id = $1 AND created_at >= $2 AND created_at < $4
              GROUP BY created_at >= $3, GROUPING SETS ((), (key_source), (task), (counted_model))
              ORDER BY GROUPING(task, counted_model, key_source) = 7 DESC, spent DESC, requests DESC, model, task
              LIMIT $5",
        )
        .bind(scope.as_uuid())
        .bind(before.0)
        .bind(now.0)
        .bind(now.1)
        .bind(MAX_LINES)
        .fetch_all(&mut *conn)
        .await?;
        let (mut current, mut previous) = (empty(now.into()), empty(before.into()));
        for line in lines {
            let report = if line.current {
                &mut current
            } else {
                &mut previous
            };
            report.add(line);
        }
        Ok(UsageReport {
            period,
            time_zone: time_zone.to_owned(),
            current,
            previous,
            limits: self.states(conn, scope, &windows).await?,
        })
    }

    async fn states(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        windows: &Windows,
    ) -> Result<Vec<LimitState>, UsageError> {
        let limits = self.limits(conn, scope).await?;
        let mut asked = Vec::with_capacity(limits.len() * 2);
        for Limit { rule, .. } in &limits {
            asked.push((rule, windows.current(rule.period)));
            asked.push((rule, windows.previous(rule.period)));
        }
        let used = ledger::used(conn, scope, &asked).await?;
        let states = limits
            .iter()
            .zip(used.as_chunks::<2>().0)
            .map(|(limit, used)| {
                let (rule, [now, before]) = (&limit.rule, *used);
                let percent = rule.percent(now);
                LimitState {
                    limit: limit.clone(),
                    window: windows.current(rule.period).into(),
                    used: now,
                    percent,
                    reached: percent >= 100,
                    previous: PreviousUse {
                        window: windows.previous(rule.period).into(),
                        used: before,
                        percent: rule.percent(before),
                    },
                }
            });
        Ok(states.collect())
    }
}

fn empty(window: Window) -> PeriodReport {
    PeriodReport {
        window,
        total: Usage::default(),
        tokens: Tokens::default(),
        by_task: Vec::new(),
        by_model: Vec::new(),
        by_key: Vec::new(),
    }
}

impl PeriodReport {
    fn add(&mut self, line: Line) {
        let used = usage((line.spent, line.requests));
        let tokens = Tokens::new(
            line.input_tokens.unsigned_abs(),
            line.output_tokens.unsigned_abs(),
        );
        if let Some(name) = line.task {
            self.by_task.push(UsageLine { name, used, tokens });
        } else if let Some(name) = line.model {
            self.by_model.push(UsageLine { name, used, tokens });
        } else if let Some(name) = line.key_source.as_deref().and_then(KeySource::parse) {
            self.by_key.push(UsageLine { name, used, tokens });
        } else {
            self.total = used;
            self.tokens = tokens;
        }
    }
}
