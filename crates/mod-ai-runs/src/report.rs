//! What the runs of some days came to.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use kit_tenant::ScopeId;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::core::cut;
use crate::run::MAX_LABEL;
use crate::{AiRuns, RunError};

/// Most days of a report.
pub const MAX_DAYS: u32 = 90;
/// Most tasks, models and actions in a report, each. The ones that cost or happened least are left out.
pub const MAX_LINES: i64 = 50;
/// Most reasons of runs that handed over.
pub const MAX_REASONS: i64 = 10;
/// Most pairs of a day and an outcome: far more than there are outcomes.
const MAX_DAY_ROWS: i64 = 10_000;

/// Which days to count, and what.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReportQuery {
    /// How many days, today included: 1 to [`MAX_DAYS`].
    pub days: u32,
    /// The IANA name of the time zone in which a day begins.
    pub time_zone: String,
    /// Count what was done with this tool, by the field `name` of its input.
    pub named_tool: Option<String>,
}

impl ReportQuery {
    /// Of so many days, today included, in this time zone.
    #[must_use]
    pub fn new(days: u32, time_zone: impl Into<String>) -> Self {
        Self {
            days,
            time_zone: time_zone.into(),
            named_tool: None,
        }
    }

    /// The same, with what was done with this tool.
    #[must_use]
    pub fn named_tool(mut self, tool: impl Into<String>) -> Self {
        self.named_tool = Some(tool.into());
        self
    }
}

/// The time that a report is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Range {
    /// Midnight of the first day.
    pub since: DateTime<Utc>,
    /// Now.
    pub until: DateTime<Utc>,
    /// The first day.
    pub first_day: NaiveDate,
    /// Today.
    pub last_day: NaiveDate,
    /// The time zone of both.
    pub time_zone: String,
}

/// What an application adds to a report from its own tables.
#[async_trait]
pub trait ReportSection: Send + Sync {
    /// Its name in [`RunReport::extra`]. Of two with the same name the last one is there.
    fn key(&self) -> &'static str;

    /// Its figures.
    ///
    /// # Errors
    ///
    /// [`RunError::Section`], or a database error. The whole report fails with it.
    async fn compute(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        range: &Range,
    ) -> Result<Value, RunError>;
}

/// All runs together.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Totals {
    /// How many.
    pub runs: u64,
    /// How many came to each outcome. Every one of the catalog is there.
    pub by_outcome: BTreeMap<String, u64>,
    /// The cost in millionths of a US dollar, of those that have one.
    pub cost_micro_usd: u64,
    /// Tokens of the prompts.
    pub input_tokens: u64,
    /// Tokens generated.
    pub output_tokens: u64,
}

/// One day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Day {
    /// Which.
    pub date: NaiveDate,
    /// How many runs.
    pub runs: u64,
    /// How many came to each outcome, without those that did not happen.
    pub by_outcome: BTreeMap<String, u64>,
    /// The cost in millionths of a US dollar.
    pub cost_micro_usd: u64,
}

/// The runs of one task that asked a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct TaskRow {
    /// Which.
    pub task: String,
    /// How many.
    pub runs: u64,
    /// The cost in millionths of a US dollar.
    pub cost_micro_usd: u64,
    /// How long one took on average, in milliseconds.
    pub avg_duration_ms: Option<u64>,
}

/// The runs of one model: it answered, or was the one asked for when none did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ModelRow {
    /// Which.
    pub model: String,
    /// How many.
    pub runs: u64,
    /// The cost in millionths of a US dollar.
    pub cost_micro_usd: u64,
    /// How long one took on average, in milliseconds.
    pub avg_duration_ms: Option<u64>,
    /// How many failed.
    pub failed: u64,
    /// How many asked for another model.
    pub fallbacks: u64,
}

/// How often there was something with this name.
#[derive(Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
#[non_exhaustive]
pub struct NameCount {
    /// The name.
    pub name: String,
    /// How often.
    #[sqlx(try_from = "i64")]
    pub count: u64,
}

/// Redacted: a reason can quote a conversation.
impl std::fmt::Debug for NameCount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NameCount")
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

/// What the runs of some days came to.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct RunReport {
    /// The time it is about.
    #[serde(flatten)]
    pub range: Range,
    /// All runs.
    pub runs: Totals,
    /// Every day, the oldest first, also those without runs.
    pub daily: Vec<Day>,
    /// By task, the most expensive first. Runs that never asked a model are not here.
    pub by_task: Vec<TaskRow>,
    /// The same by the model that answered, or that was asked for when none did.
    pub by_model: Vec<ModelRow>,
    /// Why runs handed over to a person, the most frequent first.
    pub handover_reasons: Vec<NameCount>,
    /// In how many runs something was done with [`ReportQuery::named_tool`], by its name.
    pub action_counts: Vec<NameCount>,
    /// What the application adds.
    pub extra: BTreeMap<String, Value>,
}

/// The runs of a day that came to one outcome.
#[derive(sqlx::FromRow)]
struct DayRow {
    day: NaiveDate,
    outcome: String,
    runs: i64,
    cost: i64,
    input: i64,
    output: i64,
}

/// The runs of a task or of a model.
#[derive(sqlx::FromRow)]
struct Line {
    task: Option<String>,
    model: Option<String>,
    runs: i64,
    cost: i64,
    took: Option<i64>,
    failed: i64,
    fallbacks: i64,
}

impl AiRuns {
    /// Counts the runs of some days. In a transaction of `REPEATABLE READ` all figures are of the same moment.
    ///
    /// # Errors
    ///
    /// [`RunError::InvalidField`] with `days` or `time_zone`, what a section answers, or a database error.
    pub async fn report(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        query: &ReportQuery,
        sections: &[&dyn ReportSection],
    ) -> Result<RunReport, RunError> {
        let range = range(conn, query).await?;
        let (runs, daily) = self.days(conn, scope, &range).await?;
        let (by_task, by_model) = self.lines(conn, scope, &range).await?;
        let handover_reasons = self.reasons(conn, scope, &range).await?;
        let action_counts = match &query.named_tool {
            Some(tool) => actions(conn, scope, &range, tool).await?,
            None => Vec::new(),
        };
        let mut extra = BTreeMap::new();
        for section in sections {
            let figures = section.compute(conn, scope, &range).await?;
            extra.insert(section.key().to_owned(), figures);
        }
        Ok(RunReport {
            range,
            runs,
            daily,
            by_task,
            by_model,
            handover_reasons,
            action_counts,
            extra,
        })
    }

    async fn days(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        range: &Range,
    ) -> Result<(Totals, Vec<Day>), RunError> {
        let rows: Vec<DayRow> = sqlx::query_as(
            "SELECT (created_at AT TIME ZONE $4)::date AS day, outcome, count(*) AS runs,
                    COALESCE(sum(cost_micro_usd), 0)::bigint AS cost,
                    COALESCE(sum(input_tokens), 0)::bigint AS input,
                    COALESCE(sum(output_tokens), 0)::bigint AS output
               FROM ai_runs.runs
              WHERE scope_id = $1 AND created_at >= $2 AND created_at <= $3
              GROUP BY 1, 2 ORDER BY 1, 2 LIMIT $5",
        )
        .bind(scope.as_uuid())
        .bind(range.since)
        .bind(range.until)
        .bind(&range.time_zone)
        .bind(MAX_DAY_ROWS)
        .fetch_all(conn)
        .await?;
        let mut days: BTreeMap<NaiveDate, Day> = range
            .first_day
            .iter_days()
            .take_while(|day| *day <= range.last_day)
            .map(|date| (date, Day::empty(date)))
            .collect();
        let outcomes = self.catalog.outcomes().iter();
        let mut all = Totals {
            by_outcome: outcomes.map(|name| ((*name).to_owned(), 0)).collect(),
            ..Totals::default()
        };
        for row in rows {
            let runs = row.runs.unsigned_abs();
            let cost = row.cost.unsigned_abs();
            all.runs += runs;
            all.cost_micro_usd += cost;
            all.input_tokens += row.input.unsigned_abs();
            all.output_tokens += row.output.unsigned_abs();
            let day = days.entry(row.day).or_insert_with(|| Day::empty(row.day));
            day.runs += runs;
            day.cost_micro_usd += cost;
            *all.by_outcome.entry(row.outcome.clone()).or_default() += runs;
            day.by_outcome.insert(row.outcome, runs);
        }
        Ok((all, days.into_values().collect()))
    }

    async fn lines(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        range: &Range,
    ) -> Result<(Vec<TaskRow>, Vec<ModelRow>), RunError> {
        let lines: Vec<Line> = sqlx::query_as(
            "SELECT task, model, runs, COALESCE(cost, 0)::bigint AS cost, took, failed, fallbacks
               FROM (SELECT task, model, count(*) AS runs, sum(cost_micro_usd) AS cost,
                            avg(duration_ms)::bigint AS took,
                            count(*) FILTER (WHERE outcome = $4) AS failed,
                            count(*) FILTER (WHERE model <> requested_model) AS fallbacks,
                            row_number() OVER (PARTITION BY GROUPING(task)
                                ORDER BY sum(cost_micro_usd) DESC NULLS LAST, count(*) DESC, task, model) AS place
                       FROM ai_runs.runs
                      WHERE scope_id = $1 AND created_at >= $2 AND created_at <= $3
                        AND asked_model
                      GROUP BY GROUPING SETS ((task), (model))) x
              WHERE place <= $5 ORDER BY place",
        )
        .bind(scope.as_uuid())
        .bind(range.since)
        .bind(range.until)
        .bind(self.catalog.failed_outcome())
        .bind(MAX_LINES)
        .fetch_all(conn)
        .await?;
        let (mut tasks, mut models) = (Vec::new(), Vec::new());
        for line in lines {
            let runs = line.runs.unsigned_abs();
            let cost_micro_usd = line.cost.unsigned_abs();
            let avg_duration_ms = line.took.map(i64::unsigned_abs);
            if let Some(task) = line.task {
                tasks.push(TaskRow {
                    task,
                    runs,
                    cost_micro_usd,
                    avg_duration_ms,
                });
            } else if let Some(model) = line.model {
                models.push(ModelRow {
                    model,
                    runs,
                    cost_micro_usd,
                    avg_duration_ms,
                    failed: line.failed.unsigned_abs(),
                    fallbacks: line.fallbacks.unsigned_abs(),
                });
            }
        }
        Ok((tasks, models))
    }

    async fn reasons(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        range: &Range,
    ) -> Result<Vec<NameCount>, RunError> {
        let Some(outcome) = self.catalog.handed_over_outcome() else {
            return Ok(Vec::new());
        };
        let reasons = sqlx::query_as(
            "SELECT COALESCE(reason, '') AS name, count(*) AS count FROM ai_runs.runs
              WHERE scope_id = $1 AND created_at >= $2 AND created_at <= $3 AND outcome = $4
              GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT $5",
        )
        .bind(scope.as_uuid())
        .bind(range.since)
        .bind(range.until)
        .bind(outcome)
        .bind(MAX_REASONS)
        .fetch_all(conn)
        .await?;
        Ok(reasons)
    }
}

/// The days of a query.
async fn range(conn: &mut PgConnection, query: &ReportQuery) -> Result<Range, RunError> {
    let zone = &query.time_zone;
    if !(1..=MAX_DAYS).contains(&query.days) {
        return Err(RunError::InvalidField("days"));
    }
    if zone.is_empty() || zone.len() > 64 || zone.contains('\0') {
        return Err(RunError::InvalidField("time_zone"));
    }
    let days: Result<(DateTime<Utc>, DateTime<Utc>, NaiveDate, NaiveDate), _> = sqlx::query_as(
        // Where the clocks go back at midnight there are two of them on that day, and it begins with the first.
        "SELECT CASE WHEN (since - interval '1 hour') AT TIME ZONE $1 = first_day::timestamp
                     THEN since - interval '1 hour' ELSE since END,
                now_at, first_day, last_day
           FROM (SELECT now_at, last_day, last_day - ($2 - 1) AS first_day,
                        (last_day - ($2 - 1))::timestamp AT TIME ZONE $1 AS since
                   FROM (SELECT statement_timestamp() AS now_at,
                                (statement_timestamp() AT TIME ZONE $1)::date AS last_day) x) y",
    )
    .bind(zone)
    .bind(query.days.cast_signed())
    .fetch_one(conn)
    .await;
    let (since, until, first_day, last_day) = days.map_err(|error| {
        // What Postgres says to a time zone it does not know.
        let code = error.as_database_error().and_then(|error| error.code());
        if code.as_deref() == Some("22023") {
            RunError::InvalidField("time_zone")
        } else {
            RunError::Db(error)
        }
    })?;
    Ok(Range {
        since,
        until,
        first_day,
        last_day,
        time_zone: zone.clone(),
    })
}

/// In how many runs something was done with `tool`, by its name.
async fn actions(
    conn: &mut PgConnection,
    scope: ScopeId,
    range: &Range,
    tool: &str,
) -> Result<Vec<NameCount>, RunError> {
    let done = json!([{"tool": cut(tool, MAX_LABEL), "ok": true}]);
    let counts = sqlx::query_as(
        "SELECT a -> 'input' ->> 'name' AS name, count(DISTINCT r.id) AS count
           FROM ai_runs.runs r CROSS JOIN LATERAL jsonb_array_elements(r.actions) a
          WHERE r.scope_id = $1 AND r.created_at >= $2 AND r.created_at <= $3 AND r.actions @> $4
            AND a @> ($4::jsonb -> 0) AND a -> 'input' ->> 'name' IS NOT NULL
          GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT $5",
    )
    .bind(scope.as_uuid())
    .bind(range.since)
    .bind(range.until)
    .bind(done)
    .bind(MAX_LINES)
    .fetch_all(conn)
    .await?;
    Ok(counts)
}

impl Day {
    fn empty(date: NaiveDate) -> Self {
        Self {
            date,
            runs: 0,
            by_outcome: BTreeMap::new(),
            cost_micro_usd: 0,
        }
    }
}
