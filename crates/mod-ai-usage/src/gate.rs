//! The way of every call: held against the limits, sent, settled at its cost.

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use kit_db::{Redacted, Uuid};
use kit_llm::KeyError;
use kit_llm::core::{ModelRoute, ProviderId, requests_for, served_model_of};
use kit_tenant::ScopeId;
use ports::PortError;
use ports::llm_catalog::ModelCatalogPort;
use ports::llm_chat::{
    ChatError, ChatRequest, ChatResponse, ChatUsage, LlmChatPort, ModelSelector, Refusal,
};
use serde::Serialize;
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use tracing::Instrument as _;

use crate::core::{KeySource, LimitRule, Period, Tokens, Usage, estimate, is_too_much};
use crate::keys::{KeySources, PAYER};
use crate::ledger::{self, End, Held, Windows};
use crate::limits::{Limit, lock};
use crate::{AiUsage, TaskSpec, UsageError};

/// The code of a [`Refusal`] when a limit is reached. Its `meta` has `limit_id`, `period`, `task`, `model`,
/// `cap_micro_usd` and `cap_requests`.
pub const REFUSED_CODE: &str = "ai_limit_reached";

/// The code of a [`Refusal`] when nobody could tell whether a limit is reached.
pub const UNAVAILABLE_CODE: &str = "ai_usage_unavailable";

/// The `limit_id` when the daily budget for the shared keys is used up.
pub const PLATFORM_BUDGET_RULE: &str = "platform-daily-budget";

/// The message of a [`Refusal`] when a limit is reached.
pub const REASON_USAGE_LIMIT: &str = "AI usage limit reached";

/// Most models of which the missing price is remembered, and so logged once.
const MAX_UNPRICED: usize = 1_000;

/// What the application knows of a workspace. Every method has a default.
#[async_trait]
pub trait Workspaces: Send + Sync {
    /// The time zone in which its days begin, as Postgres knows it (`Asia/Tehran`). UTC by default. One that Postgres
    /// does not know stops every call that has a limit.
    ///
    /// # Errors
    ///
    /// When it cannot be read. The call is then refused.
    async fn time_zone(&self, scope: ScopeId) -> Result<String, PortError> {
        let _ = scope;
        Ok("UTC".to_owned())
    }

    /// What it may spend with the shared keys on one day in UTC, in millionths of a US dollar. No limit by default.
    ///
    /// # Errors
    ///
    /// When it cannot be read. The call is then refused.
    async fn shared_daily_budget(&self, scope: ScopeId) -> Result<Option<u64>, PortError> {
        let _ = scope;
        Ok(None)
    }

    /// Much of a limit is used, or so much that a call was refused. Told once in each period, while the call that did it
    /// still waits: put it in a queue. By default nobody hears it, and when the process ends at that moment, nobody does
    /// either.
    ///
    /// # Errors
    ///
    /// When it did not arrive. It is then told again after the next call.
    async fn warn(&self, scope: ScopeId, warning: &UsageWarning) -> Result<(), PortError> {
        let _ = (scope, warning);
        Ok(())
    }
}

/// Much of a limit is used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageWarning {
    /// The limit.
    #[serde(flatten)]
    pub rule: LimitRule,
    /// How much of it, in percent. Can be more than 100, and less than the limit warns at when a call was refused that
    /// could have passed it.
    pub percent: u64,
}

/// Checks every call of a workspace against its limits and writes it down. For everything that asks a model, in place of
/// the router that it wraps.
///
/// A call that has left is waited for and written down even when nobody waits for its answer any more: the provider is paid
/// for it all the same. So the router behind this needs a timeout.
#[derive(Clone)]
pub struct UsageGate {
    pool: PgPool,
    usage: AiUsage,
    keys: Arc<dyn KeySources>,
    inner: Arc<dyn LlmChatPort>,
    catalog: Arc<dyn ModelCatalogPort>,
    workspaces: Arc<dyn Workspaces>,
    client_fallbacks: bool,
    unpriced: Arc<Mutex<HashSet<String>>>,
}

impl fmt::Debug for UsageGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsageGate")
            .field("usage", &self.usage)
            .finish_non_exhaustive()
    }
}

/// A call that was let through.
struct Passed {
    id: Uuid,
    /// The limits that it falls under and that warn.
    warns: Vec<LimitRule>,
    zone: String,
}

/// One request to one provider, and whose key pays for it.
struct Attempt {
    /// The model that is asked, then what the gateway can put in its place.
    routes: Vec<String>,
    source: KeySource,
}

enum Stop {
    Refused(Box<Refusal>),
    Failed(String),
}

impl From<sqlx::Error> for Stop {
    fn from(error: sqlx::Error) -> Self {
        Self::Failed(Redacted(&error).to_string())
    }
}

impl From<UsageError> for Stop {
    fn from(error: UsageError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<PortError> for Stop {
    fn from(error: PortError) -> Self {
        Self::Failed(error.0)
    }
}

impl UsageGate {
    /// `keys` must be what `inner` gets its keys from, or calls are written down as paid by the wrong side. The catalog
    /// is asked for the price where a provider does not say what a call cost.
    #[must_use]
    pub fn new(
        pool: PgPool,
        usage: AiUsage,
        keys: Arc<dyn KeySources>,
        inner: Arc<dyn LlmChatPort>,
        catalog: Arc<dyn ModelCatalogPort>,
        workspaces: Arc<dyn Workspaces>,
    ) -> Self {
        Self {
            pool,
            usage,
            keys,
            inner,
            catalog,
            workspaces,
            client_fallbacks: false,
            unpriced: Arc::default(),
        }
    }

    /// Whether the next model at another provider is asked when one does not answer, gives no readable answer, answers 429
    /// or fails with 5xx. Off by default: it can double the time and the cost of a call. Every request is then checked and
    /// written down by itself, so leave the option of the same name off in the router behind this.
    #[must_use]
    pub fn client_fallbacks(mut self, allowed: bool) -> Self {
        self.client_fallbacks = allowed;
        self
    }

    /// The requests that can be made, in their order. Models after the first request for which there is no key are left out.
    async fn attempts(
        &self,
        scope: ScopeId,
        request: &ChatRequest,
    ) -> Result<Vec<Attempt>, ChatError> {
        let ModelSelector { route, fallbacks } = &request.model;
        let models: Vec<String> = std::iter::once(route).chain(fallbacks).cloned().collect();
        let asked = requests_for(&models, self.client_fallbacks);
        let asked = asked.ok_or(ChatError::InvalidRequest("model route"))?;
        let providers: Vec<ProviderId> = asked.iter().map(|one| one.provider).collect();
        let sources = self
            .keys
            .sources(scope, &providers, &request.meta.task)
            .await
            .map_err(|error| match error {
                KeyError::Missing => ChatError::NotConfigured,
                _ => ChatError::KeysUnavailable,
            })?;
        let mut attempts = Vec::with_capacity(asked.len());
        for one in asked {
            let source = sources.iter().find(|(of, _)| *of == one.provider);
            match source {
                Some(&(_, source)) => attempts.push(Attempt {
                    routes: one.routes,
                    source,
                }),
                None if attempts.is_empty() => {
                    return Err(ChatError::KeyMissing(one.provider.as_str().to_owned()));
                }
                None => {}
            }
        }
        Ok(attempts)
    }

    /// Holds a call, or refuses it. What others tell is asked before the transaction, which holds the workspace's lock.
    async fn hold(
        &self,
        scope: ScopeId,
        task: TaskSpec,
        attempt: &Attempt,
    ) -> Result<Passed, Stop> {
        let zone = self.workspaces.time_zone(scope).await?;
        let budget = match attempt.source {
            KeySource::Shared => self.workspaces.shared_daily_budget(scope).await?,
            KeySource::Own => None,
        };
        let model = attempt.routes.first().map_or("", String::as_str);
        let mut tx = self.pool.begin().await?;
        lock(&mut tx, scope).await?;
        let estimate = estimate(ledger::average(&mut tx, scope, model).await?);
        if let Some(cap) = budget {
            let spent = ledger::shared_today(&mut tx, scope).await?;
            if is_too_much(spent, estimate, cap) {
                return Err(Stop::Refused(Box::new(over_budget(cap))));
            }
        }
        let mut limits = self.usage.limits(&mut tx, scope).await?;
        limits.retain(|limit| limit.rule.covers(task.name, &attempt.routes));
        if let Some((hit, start, used)) =
            first_hit(&mut tx, scope, &zone, &limits, estimate).await?
        {
            let refused = Stop::Refused(Box::new(over_limit(hit)));
            if hit.rule.warn_percent.is_some() {
                let due = vec![(start, warning(&hit.rule, used))];
                let due = not_yet_given(&mut tx, scope, due).await?;
                tx.commit().await?;
                self.warn_all(scope, due).await;
            }
            return Err(refused);
        }
        let call = Held {
            task: task.name,
            routes: &attempt.routes,
            source: attempt.source,
            estimate,
        };
        let id = ledger::hold(&mut tx, scope, &call).await?;
        tx.commit().await?;
        let warns = limits.into_iter().map(|limit| limit.rule);
        let warns = warns.filter(|rule| rule.warn_percent.is_some()).collect();
        Ok(Passed { id, warns, zone })
    }

    /// What an answer cost: as the provider says, or by the price of the model that answered.
    async fn cost(&self, answer: &ChatResponse) -> Option<u64> {
        let usage = answer.usage;
        if usage.cost_micro_usd.is_some() {
            return usage.cost_micro_usd;
        }
        if usage.input_tokens == 0 && usage.output_tokens == 0 {
            return None;
        }
        let info = self.catalog.info(&answer.route).await;
        if let Some(price) = info.and_then(|info| info.price) {
            return Some(price.cost_micro_usd(usage.input_tokens, usage.output_tokens));
        }
        let mut unpriced = self.unpriced.lock().unwrap_or_else(PoisonError::into_inner);
        if unpriced.len() < MAX_UNPRICED && unpriced.insert(answer.route.clone()) {
            tracing::warn!(
                model = answer.route,
                "no price is known, calls count as estimated"
            );
        }
        None
    }

    async fn end_of(&self, attempt: &Attempt, answer: &Result<ChatResponse, ChatError>) -> End {
        match answer {
            Ok(answer) => End::Settled {
                cost: self.cost(answer).await,
                tokens: tokens(answer.usage),
                served: Some(counted_as(answer, &attempt.routes)),
            },
            // The provider may have charged for it. Which model the gateway took nobody says.
            Err(
                ChatError::Timeout | ChatError::BadResponse | ChatError::Provider(408 | 504 | 524),
            ) => End::Settled {
                cost: None,
                tokens: None,
                served: match attempt.routes.as_slice() {
                    [only] => Some(only.clone()),
                    _ => None,
                },
            },
            Err(_) => End::Failed,
        }
    }

    /// What goes wrong here is logged only: the call was made, and stays held at its estimate.
    async fn settle(&self, scope: ScopeId, passed: &Passed, end: &End) {
        let settled = async {
            let mut conn = self.pool.acquire().await?;
            let made = ledger::settle(&mut conn, passed.id, end).await?;
            match made {
                Some(made) if !matches!(end, End::Failed) && !passed.warns.is_empty() => {
                    due_warnings(&mut conn, scope, passed, made).await
                }
                _ => Ok(Vec::new()),
            }
        };
        match settled.await {
            Ok(due) => self.warn_all(scope, due).await,
            Err(error) => {
                tracing::error!(%scope, error = %Redacted(&error), "a call to a model was not settled");
            }
        }
    }

    async fn warn_all(&self, scope: ScopeId, due: Vec<(Start, UsageWarning)>) {
        for (start, warning) in due {
            self.warn(scope, start, &warning).await;
        }
    }

    async fn warn(&self, scope: ScopeId, start: Start, warning: &UsageWarning) {
        let Err(error) = self.workspaces.warn(scope, warning).await else {
            return;
        };
        tracing::error!(%scope, %error, "a warning about AI usage did not arrive");
        let again = sqlx::query(
            "DELETE FROM ai_usage.warnings WHERE scope_id = $1 AND limit_key = $2 AND period_start = $3",
        )
        .bind(scope.as_uuid())
        .bind(warning.rule.warning_key())
        .bind(start)
        .execute(&self.pool)
        .await;
        if let Err(error) = again {
            tracing::error!(%scope, error = %Redacted(&error), "the warning is lost");
        }
    }

    /// One request: checked, sent, written down.
    async fn attempt(
        &self,
        scope: ScopeId,
        task: TaskSpec,
        attempt: Attempt,
        request: ChatRequest,
    ) -> Result<ChatResponse, ChatError> {
        let passed = match self.hold(scope, task, &attempt).await {
            Ok(passed) => passed,
            Err(Stop::Refused(refusal)) => {
                tracing::info!(%scope, task = task.name, limit = %refusal.meta["limit_id"], "llm call refused");
                return Err(ChatError::Refused(*refusal));
            }
            Err(Stop::Failed(error)) => {
                tracing::error!(%scope, task = task.name, error, "the limits of AI usage cannot be checked");
                return Err(ChatError::Refused(Refusal {
                    code: UNAVAILABLE_CODE.to_owned(),
                    message: "AI usage cannot be checked".to_owned(),
                    meta: json!({}),
                }));
            }
        };
        let gate = self.clone();
        let call = async move {
            let answer = PAYER.scope(attempt.source, gate.inner.chat(request)).await;
            let end = gate.end_of(&attempt, &answer).await;
            gate.settle(scope, &passed, &end).await;
            answer
        };
        match tokio::spawn(call.in_current_span()).await {
            Ok(answer) => answer,
            Err(error) => match error.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                // The process ends.
                Err(_) => Err(ChatError::Transport),
            },
        }
    }
}

#[async_trait]
impl LlmChatPort for UsageGate {
    fn is_configured(&self) -> bool {
        self.inner.is_configured()
    }

    /// Fails with [`ChatError::Refused`] when a limit is reached, and also when that could not be found out. A task that
    /// the application did not name is an invalid request.
    async fn chat(&self, mut request: ChatRequest) -> Result<ChatResponse, ChatError> {
        let task = self.usage.task(&request.meta.task);
        let task = task.ok_or(ChatError::InvalidRequest("task"))?;
        request.max_tokens = request.max_tokens.min(task.max_tokens);
        let Some(scope) = request.meta.scope else {
            return self.inner.chat(request).await;
        };
        if !self.is_configured() {
            return Err(ChatError::NotConfigured);
        }
        let mut failed = None;
        for attempt in self.attempts(scope, &request).await? {
            let mut request = request.clone();
            let mut routes = attempt.routes.iter().cloned();
            request.model.route = routes.next().unwrap_or_default();
            request.model.fallbacks = routes.collect();
            match self.attempt(scope, task, attempt, request).await {
                // The next one could not be made. What went wrong before says more.
                Err(
                    ChatError::Refused(_)
                    | ChatError::KeyMissing(_)
                    | ChatError::KeysUnavailable
                    | ChatError::Unsupported(_),
                ) if failed.is_some() => {}
                Err(error) if error.another_may_answer() => failed = Some(error),
                done => return done,
            }
        }
        Err(failed.unwrap_or(ChatError::NotConfigured))
    }
}

type Start = chrono::DateTime<chrono::Utc>;

/// The first limit that one more call would pass, with the start of its period and what is used of it.
async fn first_hit<'a>(
    conn: &mut PgConnection,
    scope: ScopeId,
    zone: &str,
    limits: &'a [Limit],
    estimate: u64,
) -> Result<Option<(&'a Limit, Start, Usage)>, sqlx::Error> {
    if limits.is_empty() {
        return Ok(None);
    }
    let windows = Windows::now(conn, zone).await?;
    let asked = limits
        .iter()
        .map(|limit| (&limit.rule, windows.current(limit.rule.period)));
    let asked: Vec<_> = asked.collect();
    let used = ledger::used(conn, scope, &asked).await?;
    let mut all = limits.iter().zip(asked).zip(used);
    Ok(all
        .find(|((limit, _), used)| limit.rule.refuses(*used, estimate))
        .map(|((limit, (_, (start, _))), used)| (limit, start, used)))
}

fn warning(rule: &LimitRule, used: Usage) -> UsageWarning {
    UsageWarning {
        rule: rule.clone(),
        percent: rule.percent(used),
    }
}

/// The warnings that a call made at this moment has to give. They count as given from here on. The call counts for the
/// period in which it was made, which can be over by now.
async fn due_warnings(
    conn: &mut PgConnection,
    scope: ScopeId,
    passed: &Passed,
    made: Start,
) -> Result<Vec<(Start, UsageWarning)>, sqlx::Error> {
    let windows = Windows::at(conn, &passed.zone, Some(made)).await?;
    let asked = passed
        .warns
        .iter()
        .map(|rule| (rule, windows.current(rule.period)));
    let asked: Vec<_> = asked.collect();
    let used = ledger::used(conn, scope, &asked).await?;
    let due = asked.into_iter().zip(used);
    let due = due.filter(|((rule, _), used)| rule.warns(*used));
    let due = due.map(|((rule, (start, _)), used)| (start, warning(rule, used)));
    let due = due.collect();
    not_yet_given(conn, scope, due).await
}

/// Those that were not given before.
async fn not_yet_given(
    conn: &mut PgConnection,
    scope: ScopeId,
    mut due: Vec<(Start, UsageWarning)>,
) -> Result<Vec<(Start, UsageWarning)>, sqlx::Error> {
    if due.is_empty() {
        return Ok(due);
    }
    let keys: Vec<_> = due.iter().map(|(_, one)| one.rule.warning_key()).collect();
    let starts: Vec<_> = due.iter().map(|(start, _)| *start).collect();
    let fresh: Vec<String> = sqlx::query_scalar(
        "INSERT INTO ai_usage.warnings (scope_id, limit_key, period_start)
         SELECT $1, r.key, r.start_at FROM unnest($2::text[], $3::timestamptz[]) AS r (key, start_at)
         ON CONFLICT DO NOTHING RETURNING limit_key",
    )
    .bind(scope.as_uuid())
    .bind(keys)
    .bind(starts)
    .fetch_all(conn)
    .await?;
    due.retain(|(_, warning)| fresh.contains(&warning.rule.warning_key()));
    Ok(due)
}

/// How long the prompt and the answer were; `None` when the provider said neither. One that it left out alone is 0, which is
/// all that a [`ChatUsage`] tells of it.
fn tokens(usage: ChatUsage) -> Option<Tokens> {
    let tokens = Tokens::new(usage.input_tokens.into(), usage.output_tokens.into());
    (tokens != Tokens::default()).then_some(tokens)
}

/// The name under which an answer counts: the route asked for, or what a gateway that chose by itself says.
fn counted_as(answer: &ChatResponse, routes: &[String]) -> String {
    let named = answer
        .served_model
        .as_deref()
        .filter(|name| !name.is_empty());
    let served = served_model_of(named.or(Some(&answer.route)), routes);
    let at_gateway =
        |route: &str| matches!(ModelRoute::parse(route), Some(ModelRoute::Gateway { .. }));
    let known = routes.iter().any(|route| route == served);
    if known || (at_gateway(&answer.route) && at_gateway(served)) {
        served.to_owned()
    } else {
        answer.route.clone()
    }
}

fn over_limit(Limit { id, rule }: &Limit) -> Refusal {
    refusal(json!({
        "limit_id": id,
        "period": rule.period,
        "task": rule.task,
        "model": rule.model,
        "cap_micro_usd": rule.cap_micro_usd,
        "cap_requests": rule.cap_requests,
    }))
}

fn over_budget(cap: u64) -> Refusal {
    refusal(json!({
        "limit_id": PLATFORM_BUDGET_RULE,
        "period": Period::Day,
        "task": null,
        "model": null,
        "cap_micro_usd": cap,
        "cap_requests": null,
    }))
}

fn refusal(meta: serde_json::Value) -> Refusal {
    Refusal {
        code: REFUSED_CODE.to_owned(),
        message: REASON_USAGE_LIMIT.to_owned(),
        meta,
    }
}
