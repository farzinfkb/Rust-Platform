//! What a run leaves behind, whether it answered or failed.

use std::{fmt, time::Duration};

use ports::llm_chat::{ChatError, ChatStop, ChatUsage, Refusal, ToolCall};
use serde_json::Value;

/// One thing a tool did or could not do.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct ActionRecord {
    /// The tool.
    pub tool: String,
    /// What the model asked for. It can contain words of the conversation.
    pub input: Value,
    /// Whether it was done.
    pub ok: bool,
    /// What happened, for people.
    pub message: String,
}

impl ActionRecord {
    /// With all of it.
    #[must_use]
    pub fn new(
        tool: impl Into<String>,
        input: Value,
        ok: bool,
        message: impl Into<String>,
    ) -> Self {
        ActionRecord {
            tool: tool.into(),
            input,
            ok,
            message: message.into(),
        }
    }

    pub(crate) fn of(call: &ToolCall, ok: bool, message: impl Into<String>) -> Self {
        ActionRecord::new(&call.name, call.input.clone(), ok, message)
    }
}

/// Redacted: neither the input nor the message.
impl fmt::Debug for ActionRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActionRecord")
            .field("tool", &self.tool)
            .field("ok", &self.ok)
            .finish_non_exhaustive()
    }
}

/// What the calls of a run used together. `None`: no provider said it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct AgentUsage {
    /// Tokens of the prompts.
    pub input_tokens: Option<u32>,
    /// Tokens generated.
    pub output_tokens: Option<u32>,
    /// The cost in millionths of a US dollar, of the calls that have one.
    pub cost_micro_usd: Option<u64>,
}

impl AgentUsage {
    /// The sum of two. What only one of them knows is taken from it.
    #[must_use]
    pub fn add(&self, other: &AgentUsage) -> AgentUsage {
        fn sum<T>(a: Option<T>, b: Option<T>, add: fn(T, T) -> T) -> Option<T> {
            match (a, b) {
                (Some(a), Some(b)) => Some(add(a, b)),
                (a, b) => a.or(b),
            }
        }
        AgentUsage {
            input_tokens: sum(self.input_tokens, other.input_tokens, u32::saturating_add),
            output_tokens: sum(self.output_tokens, other.output_tokens, u32::saturating_add),
            cost_micro_usd: sum(
                self.cost_micro_usd,
                other.cost_micro_usd,
                u64::saturating_add,
            ),
        }
    }
}

/// A call without any tokens is one whose provider did not count.
impl From<ChatUsage> for AgentUsage {
    fn from(usage: ChatUsage) -> Self {
        let counted = usage.input_tokens > 0 || usage.output_tokens > 0;
        AgentUsage {
            input_tokens: counted.then_some(usage.input_tokens),
            output_tokens: counted.then_some(usage.output_tokens),
            cost_micro_usd: usage.cost_micro_usd,
        }
    }
}

/// A run that came to its end.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct AgentRun {
    /// The text of the last answer. It is empty when the model only called tools.
    pub text: String,
    /// Why the last answer ended. After [`ChatStop::MaxTokens`] the text is cut off, and after [`ChatStop::Refusal`] it
    /// is not an answer.
    pub stop: ChatStop,
    /// What the tools did: step by step, and within a step in the order of the calls.
    pub actions: Vec<ActionRecord>,
    /// What all answers used.
    pub usage: AgentUsage,
    /// The route that gave the last answer.
    pub route: Option<String>,
    /// What the provider says gave the last answer.
    pub served_model: Option<String>,
    /// How long it took.
    pub duration: Duration,
    /// The tools that ended the turn, in the order of the calls.
    pub stops: Vec<String>,
}

/// Redacted: the text is not printed.
impl fmt::Debug for AgentRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentRun")
            .field("bytes", &self.text.len())
            .field("stop", &self.stop)
            .field("actions", &self.actions)
            .field("usage", &self.usage)
            .field("route", &self.route)
            .field("served_model", &self.served_model)
            .field("duration", &self.duration)
            .field("stops", &self.stops)
            .finish()
    }
}

/// A run without an answer, and what it did and used all the same.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{cause}")]
#[non_exhaustive]
pub struct AgentError {
    /// Why.
    pub cause: Cause,
    /// What the tools did before that.
    pub actions: Vec<ActionRecord>,
    /// What the answers used before that.
    pub usage: AgentUsage,
    /// The route that gave the last answer. `None`: there was none.
    pub route: Option<String>,
    /// What the provider says gave the last answer.
    pub served_model: Option<String>,
    /// How long it took.
    pub duration: Duration,
    /// The tools that ended the turn before that, such as one that handed over to a person.
    pub stops: Vec<String>,
    /// A tool changed something and failed, or was left without an end and may have changed something.
    pub wrote: bool,
}

impl AgentError {
    /// Whether another model may take the turn: this one could not use it, and nothing was changed.
    #[must_use]
    pub fn may_try_another(&self) -> bool {
        self.cause.is_of_the_model() && self.changed_nothing()
    }

    /// Whether the turn can be run once more without doing anything twice.
    #[must_use]
    pub fn changed_nothing(&self) -> bool {
        !self.wrote && !self.actions.iter().any(|a| a.ok)
    }

    /// What the next try of the same turn came to, with the time, the usage, the actions and the stops of this one added.
    ///
    /// # Errors
    ///
    /// The error of the next try.
    pub fn then(
        self,
        next: Result<AgentRun, Box<AgentError>>,
    ) -> Result<AgentRun, Box<AgentError>> {
        let (mut actions, mut stops) = (self.actions, self.stops);
        match next {
            Ok(mut run) => {
                actions.append(&mut run.actions);
                run.actions = actions;
                stops.append(&mut run.stops);
                run.stops = stops;
                run.usage = self.usage.add(&run.usage);
                run.duration = run.duration.saturating_add(self.duration);
                Ok(run)
            }
            Err(mut error) => {
                actions.append(&mut error.actions);
                error.actions = actions;
                stops.append(&mut error.stops);
                error.stops = stops;
                if error.route.is_none() {
                    error.route = self.route;
                    error.served_model = self.served_model;
                }
                error.wrote |= self.wrote;
                error.usage = self.usage.add(&error.usage);
                error.duration = error.duration.saturating_add(self.duration);
                Err(error)
            }
        }
    }

    /// The status of the provider. After 404, 413 or 422 on a turn with files, one without them can work.
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self.cause {
            Cause::Chat(ChatError::Provider(status)) => Some(status),
            _ => None,
        }
    }

    /// The budget or the rule of the application that refused a call.
    #[must_use]
    pub fn refused(&self) -> Option<&Refusal> {
        match &self.cause {
            Cause::Chat(ChatError::Refused(refusal)) => Some(refusal),
            _ => None,
        }
    }
}

/// Why a run has no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Cause {
    /// A call of the model failed.
    #[error(transparent)]
    Chat(ChatError),
    /// The model called a tool that is not there, with an input that cannot be used or twice with one id. Nothing of that
    /// answer was run.
    #[error("the model called a tool incorrectly")]
    BadToolCall,
    /// A tool failed after a part of its work.
    #[error("a tool failed after a part of its work")]
    PartialWrite,
    /// The time was over.
    #[error("the run ran out of time")]
    OutOfTime,
}

impl Cause {
    /// Whether the same turn can work with another model.
    fn is_of_the_model(&self) -> bool {
        matches!(
            self,
            Cause::BadToolCall | Cause::Chat(ChatError::Provider(400) | ChatError::Unsupported(_))
        )
    }
}
