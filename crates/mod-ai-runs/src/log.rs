//! Writing runs down, and finding them again.

use chrono::{DateTime, Utc};
use kit_ai_agent::AgentUsage;
use kit_db::{Uuid, new_id};
use kit_llm::core::served_model_of;
use kit_tenant::ScopeId;
use serde::Serialize;
use serde_json::json;
use sqlx::types::Json;
use sqlx::{PgConnection, PgPool, QueryBuilder};

use crate::core::cut;
use crate::run::{MAX_CONTEXT, MAX_LABEL, MAX_REASON};
use crate::{AiRuns, NewRun, Run, RunError};

/// How long runs are kept, in days.
pub const KEEP_DAYS: i32 = 400;

/// Most runs in one answer. A page that asks for more gets this many.
pub const MAX_PAGE: u32 = 200;

/// Longest kind of a subject and longest name of a model, in characters.
const MAX_NAME: usize = 200;

/// Highest cost of one run that is believed, in millionths of a US dollar: a million dollars. Sums stay in range.
const MAX_COST: u64 = 1_000_000_000_000;

/// Which runs. The default is all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RunFilter {
    /// About this only.
    pub subject: Option<Uuid>,
    /// After this one in the list: the time and the id of the last run of the page before.
    pub before: Option<(DateTime<Utc>, Uuid)>,
}

impl RunFilter {
    /// Those about this.
    #[must_use]
    pub fn about(subject: Uuid) -> Self {
        Self {
            subject: Some(subject),
            before: None,
        }
    }

    /// The same after this run, the last one of the page before.
    #[must_use]
    pub fn after(mut self, last: &Run) -> Self {
        self.before = Some((last.created_at, last.id));
        self
    }
}

/// The last runs, and what there was in 30 days.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct RunsOverview {
    /// The newest first.
    pub items: Vec<Run>,
    /// How many there were in the last 30 days.
    pub runs_30_days: u64,
    /// What they cost, in millionths of a US dollar, of those of which it is known.
    pub cost_30_days_micro_usd: u64,
}

impl AiRuns {
    /// Writes a run down and returns its id. Texts that are too long are cut, see [`NewRun`].
    ///
    /// # Errors
    ///
    /// [`RunError::InvalidField`] with `task` or `outcome` when the catalog has none like it, `subject` for a kind that is
    /// empty or too long, and `model` likewise; or a database error.
    pub async fn record(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        run: NewRun,
    ) -> Result<Uuid, RunError> {
        let named = |name: &str| {
            !name.is_empty() && name.chars().count() <= MAX_NAME && !name.contains('\0')
        };
        for (good, field) in [
            (self.catalog.has_task(&run.task), "task"),
            (self.catalog.has_outcome(&run.outcome), "outcome"),
            (named(&run.model), "model"),
            (
                run.subject.as_ref().is_none_or(|(kind, _)| named(kind)),
                "subject",
            ),
        ] {
            if !good {
                return Err(RunError::InvalidField(field));
            }
        }
        let actions = run.logged();
        let asked_model = run.asked_model
            || run.route.is_some()
            || run.served_model.is_some()
            || run.usage != AgentUsage::default();
        let served = run.served_model.as_deref();
        // The route is certain. The name that a provider says can fit several of the models asked for.
        let model = match run.route {
            Some(route) => served_model_of(served, &[route]).to_owned(),
            None => {
                let mut asked = vec![run.model.clone()];
                asked.extend(run.fallbacks);
                served_model_of(served, &asked).to_owned()
            }
        };
        let (kind, subject) = run.subject.unzip();
        let mut context = run.context_ids;
        context.truncate(MAX_CONTEXT);
        let millis =
            |time: std::time::Duration| i64::try_from(time.as_millis()).unwrap_or(i64::MAX);
        let cost = run.usage.cost_micro_usd.map(|cost| cost.min(MAX_COST));
        let id = new_id();
        sqlx::query(
            "INSERT INTO ai_runs.runs (id, scope_id, subject_kind, subject_id, trigger_id, contact_label, task, outcome,
                                       model, requested_model, rule_id, input_tokens, output_tokens, cost_micro_usd,
                                       duration_ms, reason, actions, context_ids, asked_model)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)",
        )
        .bind(id)
        .bind(scope.as_uuid())
        .bind(kind)
        .bind(subject)
        .bind(run.trigger)
        .bind(run.contact_label.map(|label| cut(&label, MAX_LABEL)))
        .bind(run.task)
        .bind(run.outcome)
        .bind(cut(&model, MAX_NAME))
        .bind(run.model)
        .bind(run.rule)
        .bind(run.usage.input_tokens.map(i64::from))
        .bind(run.usage.output_tokens.map(i64::from))
        .bind(cost.map(u64::cast_signed))
        .bind(run.duration.map(millis))
        .bind(run.reason.map(|reason| cut(&reason, MAX_REASON)))
        .bind(Json(actions))
        .bind(context)
        .bind(asked_model)
        .execute(conn)
        .await?;
        Ok(id)
    }

    /// Runs with the newest first, at most `limit` and [`MAX_PAGE`].
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn list(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        filter: RunFilter,
        limit: u32,
    ) -> Result<Vec<Run>, RunError> {
        const COLUMNS: &str = "id, subject_kind, subject_id, trigger_id, contact_label, task, outcome, model,
             requested_model, rule_id, input_tokens, output_tokens, cost_micro_usd, duration_ms, reason, actions,
             context_ids, created_at";
        let mut sql = QueryBuilder::new(format!(
            "SELECT {COLUMNS} FROM ai_runs.runs WHERE scope_id = "
        ));
        sql.push_bind(scope.as_uuid());
        if let Some(subject) = filter.subject {
            sql.push(" AND subject_id = ").push_bind(subject);
        }
        if let Some((at, id)) = filter.before {
            sql.push(" AND (created_at, id) < (").push_bind(at);
            sql.push(", ").push_bind(id).push(")");
        }
        sql.push(" ORDER BY created_at DESC, id DESC LIMIT ")
            .push_bind(i64::from(limit.min(MAX_PAGE)));
        let runs = sql.build_query_as().fetch_all(conn).await?;
        Ok(runs)
    }

    /// The last runs, at most `limit` and [`MAX_PAGE`], with how many there were in 30 days and what they cost.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn overview(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        limit: u32,
    ) -> Result<RunsOverview, RunError> {
        let items = self
            .list(&mut *conn, scope, RunFilter::default(), limit)
            .await?;
        let (runs, cost): (i64, i64) = sqlx::query_as(
            "SELECT count(*), COALESCE(sum(cost_micro_usd), 0)::bigint FROM ai_runs.runs
              WHERE scope_id = $1 AND created_at >= now() - interval '30 days'",
        )
        .bind(scope.as_uuid())
        .fetch_one(conn)
        .await?;
        Ok(RunsOverview {
            items,
            runs_30_days: runs.unsigned_abs(),
            cost_30_days_micro_usd: cost.unsigned_abs(),
        })
    }

    /// How many runs about `subject` came to one of `outcomes` since then.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn count_recent(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        subject: Uuid,
        outcomes: &[&str],
        since: DateTime<Utc>,
    ) -> Result<u64, RunError> {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM ai_runs.runs
              WHERE scope_id = $1 AND subject_id = $2 AND created_at >= $3 AND outcome = ANY ($4)",
        )
        .bind(scope.as_uuid())
        .bind(subject)
        .bind(since)
        .bind(known(outcomes))
        .fetch_one(conn)
        .await?;
        Ok(count.unsigned_abs())
    }

    /// Whether a run about `subject` that came to one of `outcomes` since then did this: called `tool` with `name` in the
    /// field `name` of its input, and it was done.
    ///
    /// # Errors
    ///
    /// A database error.
    #[expect(
        clippy::too_many_arguments,
        reason = "each is one part of the question"
    )]
    pub async fn has_action_since(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        subject: Uuid,
        outcomes: &[&str],
        tool: &str,
        name: &str,
        since: DateTime<Utc>,
    ) -> Result<bool, RunError> {
        // As they were written down.
        let (tool, name) = (cut(tool, MAX_LABEL), name.replace('\0', ""));
        let action = json!([{"tool": tool, "ok": true, "input": {"name": name}}]);
        let found = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM ai_runs.runs
                             WHERE scope_id = $1 AND subject_id = $2 AND created_at >= $3 AND outcome = ANY ($4)
                               AND actions @> $5)",
        )
        .bind(scope.as_uuid())
        .bind(subject)
        .bind(since)
        .bind(known(outcomes))
        .bind(action)
        .fetch_one(conn)
        .await?;
        Ok(found)
    }

    /// Removes the words from all runs about these subjects: the name of the contact, the reasons, and what was done. What
    /// the runs were and what they cost stays. For a contact that is erased. Returns how many runs there were.
    ///
    /// The same for runs about others with one of these in [`NewRun::context_ids`], for their words can be of it. The name
    /// in those is of somebody else and stays.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn forget(
        &self,
        conn: &mut PgConnection,
        scope: ScopeId,
        subjects: &[Uuid],
    ) -> Result<u64, RunError> {
        let done = sqlx::query(
            "UPDATE ai_runs.runs
                SET contact_label = CASE WHEN subject_id = ANY ($2) THEN NULL ELSE contact_label END,
                    reason = NULL, actions = '[]'
              WHERE scope_id = $1 AND (subject_id = ANY ($2) OR context_ids && $2)
                AND (reason IS NOT NULL OR actions <> '[]'
                     OR (contact_label IS NOT NULL AND subject_id = ANY ($2)))",
        )
        .bind(scope.as_uuid())
        .bind(subjects)
        .execute(conn)
        .await?;
        Ok(done.rows_affected())
    }

    /// Deletes runs older than [`KEEP_DAYS`], at most `limit`. Returns how many went: as many as the limit means that
    /// there may be more.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn prune(&self, pool: &PgPool, limit: i64) -> Result<u64, sqlx::Error> {
        let done = sqlx::query(
            "DELETE FROM ai_runs.runs WHERE id = ANY (ARRAY(
                 SELECT id FROM ai_runs.runs WHERE created_at <= now() - make_interval(days => $1)
                  ORDER BY created_at LIMIT $2 FOR UPDATE SKIP LOCKED))",
        )
        .bind(KEEP_DAYS)
        .bind(limit)
        .execute(pool)
        .await?;
        Ok(done.rows_affected())
    }
}

/// Without names that no run can have. Postgres does not even take them.
fn known<'a>(outcomes: &[&'a str]) -> Vec<&'a str> {
    let known = outcomes.iter().filter(|name| !name.contains('\0'));
    known.copied().collect()
}
