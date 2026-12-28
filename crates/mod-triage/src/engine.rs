//! Reads a conversation: rules and keywords first, then the model, then one transaction for all of it.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_jobs::{Job, JobCtx, JobError, Worker};
use kit_kv::{KeyValue, LockExt as _};
use kit_rules::Facts;
use kit_tenant::ScopeId;
use ports::llm_chat::{
    CallMeta, ChatError, ChatRequest, ChatResponse, ChatStop, LlmChatPort, OutputFormat,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use tokio::time::Instant;

use crate::classify::{self, Answer, Asked};
use crate::core::{
    Mood, PrioritySource, PriorityState, TopicSource, decide_priority, topic_by_keyword,
};
use crate::field::BUILT_IN;
use crate::readings::{self, Reading};
use crate::{
    CallOutcome, FACT_CATEGORY, FACT_MOOD, FACT_TEXTS, FACT_TOPIC, FieldContext, FieldNameTaken,
    HISTORY, PriorityRules, TriageApp, TriageCall, TriageError, TriageField, TriageModel,
    TriageRead, TriageSettings, TriageView, ViewMessage,
};

/// The kind of the job that reads a conversation.
pub const TRIAGE_JOB: &str = "triage.run";
/// The task of the calls, for budgets and logs.
pub const TRIAGE_TASK: &str = "triage";

/// How long after a message its conversation is read, so that a customer who writes on is read once.
const DELAY: Duration = Duration::from_secs(20);
/// Enough to get over a failure of the database.
const ATTEMPTS: i32 = 6;
/// How many of them may ask a model that gives no answer.
const MODEL_ATTEMPTS: i32 = 2;
/// Waits before what a model said is tried to be stored again. It was paid for, so it is not asked for again.
const STORE_AGAIN: [Duration; 4] = [
    Duration::from_millis(100),
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
];
/// How long a conversation is locked. The lock renews itself.
const LOCK: Duration = Duration::from_secs(60);
/// When a job looks again at a conversation that is being read.
const PAUSE: Duration = Duration::from_secs(5);
/// How long [`Triage::now`] waits for a conversation that is being read.
const WAIT: Duration = Duration::from_secs(15);
/// How often it looks.
const LOOK: Duration = Duration::from_millis(250);
/// How many of the last messages of the customer a rule looks at.
const RULE_TEXTS: usize = 10;
const MAX_TOKENS: u32 = 4_096;

/// A message that came in, and with it the conversation to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TriageJob {
    /// The workspace.
    pub scope: ScopeId,
    /// The conversation.
    pub subject: Uuid,
    /// The message. The job does nothing once there is a later one, which has its own.
    pub message: Uuid,
}

/// What came of reading a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Triaged {
    /// Nothing was to be done: there is a later message, another process has read it meanwhile, or the conversation is
    /// gone or on hold.
    Ignored,
    /// Rules and keywords only.
    Rules,
    /// The model read it.
    Read,
    /// Rules and keywords only: the model gave no answer that can be used. Another try may help.
    Failed,
}

/// Reads the conversations of all workspaces. Cheap to clone.
#[derive(Clone)]
pub struct Triage {
    app: Arc<dyn TriageApp>,
    llm: Arc<dyn LlmChatPort>,
    locks: Arc<dyn KeyValue>,
    rules: PriorityRules,
    fields: Vec<Arc<dyn TriageField>>,
}

impl fmt::Debug for Triage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fields: Vec<_> = self.fields.iter().map(|field| field.name()).collect();
        f.debug_struct("Triage")
            .field("fields", &fields)
            .finish_non_exhaustive()
    }
}

/// What was known before the model was asked.
struct Before {
    view: TriageView,
    settings: TriageSettings,
    reading: Reading,
    /// What the model is asked besides, when it is asked.
    asked: Option<Vec<Asked>>,
}

/// What the model said.
struct Said {
    answer: Answer,
    /// The whole value, for the fields.
    value: Value,
}

impl Triage {
    /// `locks` has one conversation read by one process at a time.
    #[must_use]
    pub fn new(
        app: Arc<dyn TriageApp>,
        llm: Arc<dyn LlmChatPort>,
        locks: Arc<dyn KeyValue>,
        rules: PriorityRules,
    ) -> Self {
        Self {
            app,
            llm,
            locks,
            rules,
            fields: Vec::new(),
        }
    }

    /// Has more read out of each conversation.
    ///
    /// # Errors
    ///
    /// When two have the same name, or one a name that the module uses itself or that is not made of letters, digits and
    /// `_`.
    pub fn fields(mut self, fields: Vec<Arc<dyn TriageField>>) -> Result<Self, FieldNameTaken> {
        let mut names = HashSet::from(BUILT_IN);
        for field in &fields {
            let name = field.name();
            let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
            if name.is_empty() || !name.chars().all(plain) || !names.insert(name) {
                return Err(FieldNameTaken(name));
            }
        }
        self.fields = fields;
        Ok(self)
    }

    /// The job for a message that came in. Enqueue it in the transaction that stores the message, and again in the one
    /// that ends a [hold](TriageView::hold): a job that is just running then runs once more.
    ///
    /// # Panics
    ///
    /// Never: ids are always JSON.
    #[must_use]
    pub fn job(job: TriageJob) -> Job {
        #[expect(clippy::expect_used, reason = "ids are always JSON")]
        let payload = serde_json::to_value(job).expect("ids are JSON");
        Job::new(TRIAGE_JOB, payload)
            .delay(DELAY)
            .max_attempts(ATTEMPTS)
            .coalesce(format!("triage-{}", job.message))
    }

    /// Handles [`TRIAGE_JOB`].
    #[must_use]
    pub fn register(&self, worker: Worker) -> Worker {
        let this = self.clone();
        worker.register(TRIAGE_JOB, move |ctx: JobCtx, payload| {
            let this = this.clone();
            async move {
                let job = serde_json::from_value(payload)
                    .map_err(|_| JobError::fatal("the payload names no message"))?;
                let asks_again = ctx.max_attempts - ctx.attempt > ATTEMPTS - MODEL_ATTEMPTS;
                match this.run(&ctx.pool, job).await {
                    Err(TriageError::Busy) => {
                        ctx.put_off(PAUSE).await?;
                        Ok(())
                    }
                    // After that it waits for the next message: a dead job would tell no more than the log of the calls.
                    Ok(Triaged::Failed) if asks_again => {
                        Err(JobError::retry("the model could not read the conversation"))
                    }
                    Err(error @ TriageError::NotStored(_)) if !asks_again => {
                        tracing::error!(subject = %job.subject, %error, "a reading that was paid for is lost");
                        Ok(())
                    }
                    Ok(_) => Ok(()),
                    Err(error) => Err(error.into()),
                }
            }
        })
    }

    /// Reads a conversation. When the model has read this message already, only rules and keywords are looked at again.
    ///
    /// # Errors
    ///
    /// [`TriageError::Busy`] while it is being read elsewhere, or when the application, the lock or the database fails.
    pub async fn run(&self, pool: &PgPool, job: TriageJob) -> Result<Triaged, TriageError> {
        let key = format!("triage:{}", job.subject);
        let lock = self.locks.lock(&key, LOCK).await;
        let lock = lock.map_err(TriageError::Lock)?.ok_or(TriageError::Busy)?;
        let done = self.locked(pool, job).await;
        if let Err(error) = lock.release().await {
            tracing::warn!(%error, "the lock of a triage was not released and has to run out");
        }
        done
    }

    /// The reading of a conversation up to this message, for an answer that needs it first. Reads it now, unless it has
    /// been read, and waits up to 15 seconds for another process that does. `None` when nothing is known.
    ///
    /// When the model does not answer, or the other process takes longer, it is the reading from before.
    ///
    /// # Errors
    ///
    /// When the application, the lock or the database fails.
    pub async fn now(&self, pool: &PgPool, job: TriageJob) -> Result<Option<Reading>, TriageError> {
        let until = Instant::now() + WAIT;
        loop {
            let reading = {
                let mut conn = pool.acquire().await?;
                readings::get(&mut conn, job.scope, job.subject).await?
            };
            let read = reading.as_ref().and_then(|reading| reading.read_message);
            if read == Some(job.message) {
                return Ok(reading);
            }
            match self.run(pool, job).await {
                Err(TriageError::Busy) if Instant::now() < until => {
                    tokio::time::sleep(LOOK).await;
                }
                Err(TriageError::Busy) => return Ok(reading),
                Err(error) => return Err(error),
                Ok(_) => {
                    let mut conn = pool.acquire().await?;
                    return readings::get(&mut conn, job.scope, job.subject).await;
                }
            }
        }
    }

    async fn locked(&self, pool: &PgPool, job: TriageJob) -> Result<Triaged, TriageError> {
        let Some(before) = self.before(pool, job).await? else {
            return Ok(Triaged::Ignored);
        };
        let mut result = Triaged::Rules;
        let mut said = None;
        if let Some(asked) = &before.asked {
            let facts = facts_for_model(&before.view, &before.reading);
            let model = self.app.model(job.scope, &facts).await;
            if let Some(model) = model.map_err(TriageError::App)? {
                (result, said) = self.ask(job, &before, asked, model).await;
            }
        }
        let mut stored = self.store(pool, job, &before, said.as_ref()).await;
        if said.is_some() {
            for wait in STORE_AGAIN {
                if stored.is_ok() {
                    break;
                }
                tokio::time::sleep(wait).await;
                stored = self.store(pool, job, &before, said.as_ref()).await;
            }
            stored = stored.map_err(|error| TriageError::NotStored(Box::new(error)));
        }
        let Some(at) = stored? else {
            return Ok(Triaged::Ignored);
        };
        if let Some(said) = said {
            let asked = before.asked.unwrap_or_default();
            self.store_fields(pool, job, asked, said.value, at).await;
        }
        Ok(result)
    }

    /// Reads all that is needed, so that no connection is held during the call.
    async fn before(&self, pool: &PgPool, job: TriageJob) -> Result<Option<Before>, TriageError> {
        let mut conn = pool.acquire().await?;
        let view = self.app.view(&mut conn, job.scope, job.subject).await;
        let Some(view) = view.map_err(TriageError::App)? else {
            return Ok(None);
        };
        if view.hold || view.latest != Some(job.message) {
            return Ok(None);
        }
        let settings = self.app.settings(&mut conn, job.scope).await;
        let settings = settings.map_err(TriageError::App)?;
        let reading = readings::get(&mut conn, job.scope, job.subject).await?;
        let reading = reading.unwrap_or_else(|| Reading::none(job.subject));
        let asks =
            settings.reads && reading.read_message != Some(job.message) && self.llm.is_configured();
        let asked = if asks {
            Some(self.asked(&mut conn, job, &view).await)
        } else {
            None
        };
        Ok(Some(Before {
            view,
            settings,
            reading,
            asked,
        }))
    }

    /// The fields that have a schema this time.
    async fn asked(
        &self,
        conn: &mut PgConnection,
        job: TriageJob,
        view: &TriageView,
    ) -> Vec<Asked> {
        let mut asked = Vec::with_capacity(self.fields.len());
        for field in &self.fields {
            match field.schema(conn, job.scope, job.subject, view).await {
                Ok(Some(schema)) => asked.push((Arc::clone(field), schema)),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(field = field.name(), %error, "a field of triage is left out");
                }
            }
        }
        asked
    }

    /// Asks the model and has the call written down.
    async fn ask(
        &self,
        job: TriageJob,
        before: &Before,
        asked: &[Asked],
        model: TriageModel,
    ) -> (Triaged, Option<Said>) {
        let Before {
            view,
            settings,
            reading,
            ..
        } = before;
        let messages = classify::messages(view, reading.overview.as_deref());
        if messages.is_empty() {
            return (Triaged::Rules, None);
        }
        let open = reading.topic_open() && !view.closed && !settings.topics.is_empty();
        let topics = open.then_some((&*settings.topics, reading.topic_since.is_some()));
        let meta = CallMeta::of(job.scope, TRIAGE_TASK);
        let mut request = ChatRequest::new(&model.route, meta, messages, MAX_TOKENS);
        request.model.fallbacks.clone_from(&model.fallbacks);
        request.system = classify::system(settings, view, reading.overview.is_some());
        request.output = OutputFormat::ForcedTool(classify::tool(settings, topics, asked));
        request.options.contact_data = model.contact_data;

        let started = Instant::now();
        let answered = self.llm.chat(request).await;
        let duration = started.elapsed();
        let (outcome, reason, said) = understood(&answered, settings);
        let again = !matches!(
            answered,
            Err(ChatError::NotConfigured
                | ChatError::InvalidRequest(_)
                | ChatError::Unsupported(_)
                | ChatError::KeyMissing(_))
        );
        let (route, served_model, usage) = match answered {
            Ok(answer) => (Some(answer.route), answer.served_model, Some(answer.usage)),
            Err(_) => (None, None, None),
        };
        let call = TriageCall {
            subject: job.subject,
            message: job.message,
            contact_label: view.contact_label.clone(),
            outcome,
            model,
            route,
            served_model,
            usage,
            duration,
            reason,
        };
        if let Err(error) = self.app.called(job.scope, call).await {
            tracing::error!(subject = %job.subject, %error, "a call of triage was not written down");
        }
        let result = match outcome {
            CallOutcome::Read => Triaged::Read,
            CallOutcome::Failed if again => Triaged::Failed,
            CallOutcome::Refused | CallOutcome::Failed => Triaged::Rules,
        };
        (result, said)
    }

    /// Writes all of it, and returns the time of the reading. `None`: it is not needed any more.
    ///
    /// People may have changed something during the call. What they did stays.
    async fn store(
        &self,
        pool: &PgPool,
        job: TriageJob,
        before: &Before,
        said: Option<&Said>,
    ) -> Result<Option<DateTime<Utc>>, TriageError> {
        let Before {
            view,
            settings,
            reading: known,
            ..
        } = before;
        let mut tx = pool.begin().await?;
        let old = readings::lock(&mut tx, job.scope, job.subject).await?;
        // By now the conversation may be deleted. Nothing may be left of it then.
        let there = self.app.view(&mut tx, job.scope, job.subject).await;
        let Some(there) = there.map_err(TriageError::App)? else {
            return Ok(None);
        };
        // Another process has read it when this one had lost its lock. It may have seen more.
        if old.read_at != known.read_at {
            return Ok(None);
        }
        let answer = said.map(|said| &said.answer);
        let mut new = old.clone();
        // A model that did not answer this time has still given a score before, which a rule may have covered.
        let earlier = (old.priority_source == PrioritySource::Rule).then_some(old.score);
        let earlier = earlier.flatten().map(|score| (score, None));
        if let Some(answer) = answer {
            new.summary = Some(answer.summary.clone());
            new.overview = answer.overview.clone().or(new.overview);
            new.mood = answer.mood.or(new.mood);
            new.intent = answer.intent.clone().or(new.intent);
            new.category.clone_from(&answer.category);
            new.score = Some(answer.score);
            new.read_message = Some(job.message);
        }
        if old.topic_open() && !view.closed && !there.closed {
            let texts = customer_texts(&there, old.topic_since, HISTORY);
            let by_word = topic_by_keyword(&settings.topics, &texts).map(|topic| &topic.name);
            // One that the model chose from messages before a restart does not count.
            let same = old.topic_since == known.topic_since;
            let by_model = answer
                .and_then(|answer| answer.topic.as_ref())
                .filter(|_| same);
            let found = by_word.map(|name| (name, TopicSource::Keyword));
            let found = found.or(by_model.map(|name| (name, TopicSource::Ai)));
            if let Some((name, source)) = found {
                (new.topic, new.topic_source) = (Some(name.clone()), Some(source));
            }
        }
        let facts = facts_for_rules(&there, new.category.as_deref());
        let rule = self.rules.find(&mut tx, job.scope, &facts).await?;
        let rule = rule
            .as_ref()
            .map(|rule| (rule.draft.priority, &*rule.draft.name));
        let score = answer.map(|answer| (answer.score, answer.reason.as_deref()));
        let decided = decide_priority(old.priority_source, rule, score.or(earlier));
        if let Some(PriorityState { source, reason, .. }) = &decided {
            (new.priority_source, new.priority_reason) = (*source, reason.clone());
        }
        let at = Utc::now();
        new.read_at = Some(at);
        readings::store(&mut tx, job.scope, &new).await?;
        let priority = decided.map(|state| state.priority);
        if let Some(priority) = priority {
            let set = self
                .app
                .set_priority(&mut tx, job.scope, job.subject, priority);
            set.await.map_err(TriageError::App)?;
        }
        let read = TriageRead {
            subject: job.subject,
            priority,
            mood: new.mood,
            category: new.category,
            topic: new.topic,
        };
        let told = self.app.read(&mut tx, job.scope, &read).await;
        told.map_err(TriageError::App)?;
        tx.commit().await?;
        Ok(Some(at))
    }

    /// Stores what was read besides. What fails is left out.
    async fn store_fields(
        &self,
        pool: &PgPool,
        job: TriageJob,
        asked: Vec<Asked>,
        mut value: Value,
        at: DateTime<Utc>,
    ) {
        let context = FieldContext {
            scope: job.scope,
            subject: job.subject,
            message: job.message,
            at,
        };
        for (field, _) in asked {
            let given = value.get_mut(field.name()).map(Value::take);
            let given = given.filter(|given| !given.is_null());
            let Some(good) = given.and_then(|given| field.check(given)) else {
                continue;
            };
            if let Err(error) = store_field(pool, &*field, context, good).await {
                tracing::warn!(field = field.name(), %error, "a field of triage was not stored");
            }
        }
    }
}

async fn store_field(
    pool: &PgPool,
    field: &dyn TriageField,
    context: FieldContext,
    value: Value,
) -> Result<(), TriageError> {
    let mut tx = pool.begin().await?;
    let stored = field.store(&mut tx, context, value).await;
    stored.map_err(TriageError::App)?;
    Ok(tx.commit().await?)
}

/// What an answer is worth, and what to say about it in the log. An answer that was cut off is none: its last values can
/// be anything.
fn understood(
    answered: &Result<ChatResponse, ChatError>,
    settings: &TriageSettings,
) -> (CallOutcome, String, Option<Said>) {
    let failed = |why: &str| (CallOutcome::Failed, why.to_owned(), None);
    let answer = match answered {
        Err(ChatError::Refused(refusal)) => {
            return (
                CallOutcome::Refused,
                classify::reason(&refusal.message),
                None,
            );
        }
        Err(error) => return failed(&error.to_string()),
        Ok(answer) => answer,
    };
    match answer.stop {
        ChatStop::Refusal => return failed("the model declined"),
        ChatStop::MaxTokens => return failed("the answer was cut off"),
        _ => {}
    }
    let value = answer.structured.as_ref();
    let read = value.and_then(|value| Some((value, classify::answer(value, settings)?)));
    let Some((value, answer)) = read else {
        return failed("the answer cannot be read");
    };
    let priority = crate::core::priority_from_score(answer.score).as_str();
    let reason = match &answer.category {
        Some(category) => format!("{priority} · {category}"),
        None => priority.to_owned(),
    };
    let value = value.clone();
    (CallOutcome::Read, reason, Some(Said { answer, value }))
}

/// The last texts of the customer after a time, the oldest first, and of each as much as the model sees: they are searched
/// for every keyword.
fn customer_texts(view: &TriageView, since: Option<DateTime<Utc>>, most: usize) -> Vec<String> {
    let counts = |message: &&ViewMessage| {
        message.from_customer
            && !message.text.trim().is_empty()
            && since.is_none_or(|since| message.at > since)
    };
    let mut texts: Vec<_> = view
        .messages
        .iter()
        .rev()
        .filter(counts)
        .take(most)
        .collect();
    texts.reverse();
    let start = |text: &str| text.chars().take(classify::MAX_MESSAGE).collect();
    texts.iter().map(|message| start(&message.text)).collect()
}

fn facts_for_rules(view: &TriageView, category: Option<&str>) -> Facts {
    let facts = view.facts.clone();
    facts
        .with(FACT_TEXTS, customer_texts(view, None, RULE_TEXTS))
        .with(FACT_CATEGORY, category.map(str::to_owned))
}

/// With what is known from before: a dear model for the angry, for example.
fn facts_for_model(view: &TriageView, known: &Reading) -> Facts {
    let mood = known.mood.map(|mood: Mood| mood.as_str().to_owned());
    facts_for_rules(view, known.category.as_deref())
        .with(FACT_TOPIC, known.topic.clone())
        .with(FACT_MOOD, mood)
}
