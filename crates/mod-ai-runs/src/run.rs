//! One run: as it is handed in, and as it is read.

use std::fmt;
use std::time::Duration;

use chrono::{DateTime, Utc};
use kit_ai_agent::{ActionRecord, AgentError, AgentRun, AgentUsage, Cause};
use kit_db::Uuid;
use ports::llm_chat::ChatError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::core::cut;

/// Longest name of a contact, in characters. More is cut off.
pub const MAX_LABEL: usize = 200;
/// Longest reason, in characters. More is cut off.
pub const MAX_REASON: usize = 300;
/// Most actions of a run, the rules that were passed over included. Of more, those that were done stay before those that
/// failed, and these before the rules.
pub const MAX_ACTIONS: usize = 64;
/// Longest input of an action, in bytes of JSON. Of a longer one the log has the field `name`
/// alone, or `null` when there is none.
pub const MAX_INPUT_BYTES: usize = 4_096;
/// Most ids in [`NewRun::context_ids`]. More are left out.
pub const MAX_CONTEXT: usize = 50;
/// The tool in the log of a rule that was passed over.
pub const ROUTE_TOOL: &str = "route";

/// A rule that matched, but whose model could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PassedOver {
    /// Its name.
    pub rule: String,
    /// Why, for people.
    pub why: String,
}

impl PassedOver {
    /// The rule with this name, and why it was passed over.
    #[must_use]
    pub fn new(rule: impl Into<String>, why: impl Into<String>) -> Self {
        Self {
            rule: rule.into(),
            why: why.into(),
        }
    }
}

/// A run to write down.
#[derive(Clone)]
#[non_exhaustive]
pub struct NewRun {
    /// What it was about: the kind and the id.
    pub subject: Option<(String, Uuid)>,
    /// What in it caused the run: a message, for example.
    pub trigger: Option<Uuid>,
    /// The name of the contact at this time.
    pub contact_label: Option<String>,
    /// What it was for.
    pub task: String,
    /// What came of it.
    pub outcome: String,
    /// The model asked for.
    pub model: String,
    /// The models that may have answered in its place.
    pub fallbacks: Vec<String>,
    /// The one of these that answered, when it is known.
    pub route: Option<String>,
    /// What the provider says answered.
    pub served_model: Option<String>,
    /// Whether a model was asked. A run that has an answering model or used something counts as one that did.
    pub asked_model: bool,
    /// The rule that chose the model.
    pub rule: Option<Uuid>,
    /// The rules that matched before it.
    pub passed_over: Vec<PassedOver>,
    /// What it used.
    pub usage: AgentUsage,
    /// How long it took.
    pub duration: Option<Duration>,
    /// Why it came to this, for people.
    pub reason: Option<String>,
    /// What it did.
    pub actions: Vec<ActionRecord>,
    /// Other subjects that the prompt had something from.
    pub context_ids: Vec<Uuid>,
}

impl NewRun {
    /// With the task, the outcome and the model asked for.
    #[must_use]
    pub fn new(
        task: impl Into<String>,
        outcome: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            subject: None,
            trigger: None,
            contact_label: None,
            task: task.into(),
            outcome: outcome.into(),
            model: model.into(),
            fallbacks: Vec::new(),
            route: None,
            served_model: None,
            asked_model: false,
            rule: None,
            passed_over: Vec::new(),
            usage: AgentUsage::default(),
            duration: None,
            reason: None,
            actions: Vec::new(),
            context_ids: Vec::new(),
        }
    }

    /// The same about this.
    #[must_use]
    pub fn about(mut self, kind: impl Into<String>, id: Uuid) -> Self {
        self.subject = Some((kind.into(), id));
        self
    }

    /// The same with what an agent did and used until it answered.
    #[must_use]
    pub fn answered(mut self, run: &AgentRun) -> Self {
        self.asked_model = true;
        self.route.clone_from(&run.route);
        self.served_model.clone_from(&run.served_model);
        self.usage = run.usage;
        self.duration = Some(run.duration);
        self.actions.clone_from(&run.actions);
        self
    }

    /// The same with what an agent did and used until it failed, and why it did when there is no other reason.
    #[must_use]
    pub fn broken_off(mut self, error: &AgentError) -> Self {
        self.asked_model = error.route.is_some() || was_asked(&error.cause);
        self.route.clone_from(&error.route);
        self.served_model.clone_from(&error.served_model);
        self.usage = error.usage;
        self.duration = Some(error.duration);
        self.actions.clone_from(&error.actions);
        self.reason.get_or_insert_with(|| error.to_string());
        self
    }

    /// What the log says was done, the rules that were passed over first.
    pub(crate) fn logged(&self) -> Vec<LoggedAction> {
        let rules = self.passed_over.iter().map(|rule| LoggedAction {
            tool: ROUTE_TOOL.to_owned(),
            input: json!({"rule": cut(&rule.rule, MAX_LABEL)}),
            ok: false,
            message: cut(&rule.why, MAX_REASON),
        });
        let failed = self.actions.iter().filter(|action| !action.ok).count();
        let done = self.actions.len() - failed;
        let mut places = MAX_ACTIONS.saturating_sub(done).min(failed);
        let kept = self.actions.iter().filter(|action| {
            let stays = action.ok || places > 0;
            places -= usize::from(stays && !action.ok);
            stays
        });
        let kept: Vec<_> = kept.take(MAX_ACTIONS).map(LoggedAction::from).collect();
        rules.take(MAX_ACTIONS - kept.len()).chain(kept).collect()
    }
}

/// Whether a run that failed before any answer has asked a model all the same.
fn was_asked(cause: &Cause) -> bool {
    !matches!(
        cause,
        Cause::Chat(
            ChatError::NotConfigured
                | ChatError::InvalidRequest(_)
                | ChatError::Unsupported(_)
                | ChatError::KeyMissing(_)
                | ChatError::KeysUnavailable
                | ChatError::Refused(_)
        )
    )
}

/// Redacted: no words of a conversation.
impl fmt::Debug for NewRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewRun")
            .field("subject", &self.subject)
            .field("task", &self.task)
            .field("outcome", &self.outcome)
            .field("model", &self.model)
            .field("usage", &self.usage)
            .field("actions", &self.actions)
            .finish_non_exhaustive()
    }
}

/// One thing that a run did or could not do.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LoggedAction {
    /// The tool.
    pub tool: String,
    /// What the model asked for, or a part of it when it was longer than [`MAX_INPUT_BYTES`].
    pub input: Value,
    /// Whether it was done.
    pub ok: bool,
    /// What happened, for people.
    pub message: String,
}

impl From<&ActionRecord> for LoggedAction {
    fn from(action: &ActionRecord) -> Self {
        let fits = |input: &Value| input.to_string().len() <= MAX_INPUT_BYTES;
        let mut input = without_nul(&action.input);
        if !fits(&input) {
            // By its name an action is found again and counted.
            let name = input.get_mut("name").map(Value::take);
            let name = name.map(|name| json!({"name": name})).filter(fits);
            input = name.unwrap_or_default();
        }
        Self {
            tool: cut(&action.tool, MAX_LABEL),
            input,
            ok: action.ok,
            message: cut(&action.message, MAX_REASON),
        }
    }
}

/// Redacted: neither the input nor the message.
impl fmt::Debug for LoggedAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoggedAction")
            .field("tool", &self.tool)
            .field("ok", &self.ok)
            .finish_non_exhaustive()
    }
}

/// The same without the character that Postgres cannot store.
fn without_nul(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace('\0', "")),
        Value::Array(all) => all.iter().map(without_nul).collect(),
        Value::Object(all) => {
            let all = all.iter();
            all.map(|(key, value)| (key.replace('\0', ""), without_nul(value)))
                .collect()
        }
        other => other.clone(),
    }
}

/// A run as it was written down.
#[derive(Clone, PartialEq, Serialize, sqlx::FromRow)]
#[non_exhaustive]
pub struct Run {
    /// Its id.
    pub id: Uuid,
    /// What kind of thing it was about.
    pub subject_kind: Option<String>,
    /// Which one.
    pub subject_id: Option<Uuid>,
    /// What in it caused the run.
    pub trigger_id: Option<Uuid>,
    /// The name of the contact at that time.
    pub contact_label: Option<String>,
    /// What it was for.
    pub task: String,
    /// What came of it.
    pub outcome: String,
    /// The model that answered, or the one asked for when none did.
    pub model: String,
    /// The model asked for.
    pub requested_model: String,
    /// The rule that chose it.
    pub rule_id: Option<Uuid>,
    /// Tokens of the prompts.
    pub input_tokens: Option<i64>,
    /// Tokens generated.
    pub output_tokens: Option<i64>,
    /// The cost in millionths of a US dollar.
    pub cost_micro_usd: Option<i64>,
    /// How long it took, in milliseconds.
    pub duration_ms: Option<i64>,
    /// Why it came to this.
    pub reason: Option<String>,
    /// What it did.
    #[sqlx(json)]
    pub actions: Vec<LoggedAction>,
    /// Other subjects that the prompt had something from.
    pub context_ids: Vec<Uuid>,
    /// When.
    pub created_at: DateTime<Utc>,
}

/// Redacted: no words of a conversation.
impl fmt::Debug for Run {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Run")
            .field("id", &self.id)
            .field("subject_id", &self.subject_id)
            .field("task", &self.task)
            .field("outcome", &self.outcome)
            .field("model", &self.model)
            .field("cost_micro_usd", &self.cost_micro_usd)
            .field("actions", &self.actions)
            .field("created_at", &self.created_at)
            .finish_non_exhaustive()
    }
}
