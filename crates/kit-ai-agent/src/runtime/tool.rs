//! What an application lets a model do.

use std::{collections::HashSet, fmt, sync::Arc, time::Duration};

use async_trait::async_trait;
use ports::llm_chat::{ToolCall, ToolSpec};
use serde_json::Value;

use super::{abort::AbortSignal, outcome::ActionRecord};

/// One tool. `C` is what the application knows about the turn: for whom it is and what they may do.
///
/// The model chooses the input, and people who write to it influence the choice. A tool therefore takes the rights and
/// the ids of the turn from `ctx`, never from the input.
#[async_trait]
pub trait AgentTool<C: ?Sized>: Send + Sync {
    /// Its name, the same in every turn: 1 to 64 letters, digits, `_` and `-`.
    fn name(&self) -> &'static str;

    /// What the model reads about it in this turn. `None`: it is not offered. The name in it is replaced by
    /// [`name`](Self::name).
    fn spec(&self, ctx: &C) -> Option<ToolSpec>;

    /// How it takes part in a run.
    fn traits(&self) -> ToolTraits {
        ToolTraits::default()
    }

    /// Whether this input can be used. It is asked for every call of an answer before any of them runs, and one `false`
    /// voids the answer. It checks the form only: what the model can correct is a [`ToolFailure::Failed`] of the call.
    fn accepts(&self, input: &Value) -> bool {
        input.is_object()
    }

    /// Does it. Calls of one answer run at the same time.
    ///
    /// # Errors
    ///
    /// [`ToolFailure::Failed`] says that **nothing was changed**. A tool that changed something and then failed answers
    /// [`ToolFailure::PartialWrite`]. Everything that keeps a change from being made twice rests on this.
    async fn call(
        &self,
        ctx: &C,
        call: &ToolCall,
        abort: &AbortSignal,
    ) -> Result<ToolOutcome, ToolFailure>;
}

/// How a tool takes part in a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ToolTraits {
    /// The turn ends after it, whatever its result: a hand-over to a person, for example.
    pub stops_turn: bool,
    /// The model has to see its result. Without such a tool a run is one step.
    pub steps: bool,
    /// How many steps a run may have when this tool is offered. The largest number of the offered ones counts.
    pub max_steps: Option<u32>,
    /// How long a run may take when this tool is offered. It can only make the run longer.
    pub timeout: Option<Duration>,
}

impl ToolTraits {
    /// A tool that ends the turn.
    #[must_use]
    pub fn stopping() -> Self {
        ToolTraits {
            stops_turn: true,
            ..ToolTraits::default()
        }
    }

    /// A tool whose result the model works with.
    #[must_use]
    pub fn stepping() -> Self {
        ToolTraits {
            steps: true,
            ..ToolTraits::default()
        }
    }

    /// The same with this many steps.
    #[must_use]
    pub fn max_steps(mut self, steps: u32) -> Self {
        self.max_steps = Some(steps);
        self
    }

    /// The same with this much time for the run.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// What a tool did.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct ToolOutcome {
    /// What the model reads. Keep it short: it is sent again with every further step.
    pub text: String,
    /// What the log of the run says. A tool that changed something always has one with `ok`.
    pub action: Option<ActionRecord>,
    /// The turn ends here, though the tool does not always do that.
    pub ends_turn: bool,
}

impl ToolOutcome {
    /// Something to read, which leaves no trace in the log.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        ToolOutcome {
            text: text.into(),
            action: None,
            ends_turn: false,
        }
    }

    /// Something that was done or, without `ok`, was not possible. The model reads the message too.
    #[must_use]
    pub fn action(call: &ToolCall, ok: bool, message: impl Into<String>) -> Self {
        let message = message.into();
        ToolOutcome {
            text: message.clone(),
            action: Some(ActionRecord::of(call, ok, message)),
            ends_turn: false,
        }
    }

    /// The same, and the turn ends.
    #[must_use]
    pub fn ending_the_turn(mut self) -> Self {
        self.ends_turn = true;
        self
    }
}

/// Redacted: sizes only.
impl fmt::Debug for ToolOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolOutcome")
            .field("bytes", &self.text.len())
            .field("action", &self.action)
            .field("ends_turn", &self.ends_turn)
            .finish()
    }
}

/// Why a tool did not do what it was asked for.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ToolFailure {
    /// Nothing was changed. The model reads the text and goes on.
    Failed(String),
    /// Something was changed before it failed. The run ends, for another call would repeat that part.
    PartialWrite {
        /// What was changed, for the log.
        done: String,
        /// Why it failed, for the log as well.
        message: String,
    },
}

/// Redacted: the kind only.
impl fmt::Debug for ToolFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ToolFailure::Failed(_) => "Failed",
            ToolFailure::PartialWrite { .. } => "PartialWrite",
        })
    }
}

/// All tools of an application.
pub struct ToolRegistry<C: ?Sized>(Vec<Arc<dyn AgentTool<C>>>);

impl<C: ?Sized> ToolRegistry<C> {
    /// These tools, offered in this order.
    ///
    /// # Errors
    ///
    /// [`RegistryError`] when a name is taken twice or no provider would accept it.
    pub fn new(tools: Vec<Arc<dyn AgentTool<C>>>) -> Result<Self, RegistryError> {
        let mut names = HashSet::new();
        for tool in &tools {
            let name = tool.name();
            let known = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
            if name.is_empty() || name.len() > 64 || !name.bytes().all(known) {
                return Err(RegistryError::InvalidName(name));
            }
            if !names.insert(name) {
                return Err(RegistryError::DuplicateName(name));
            }
        }
        Ok(ToolRegistry(tools))
    }

    /// What this turn offers.
    pub(crate) fn offered(&self, ctx: &C) -> Vec<Offered<'_, C>> {
        let offer = |tool: &'_ Arc<dyn AgentTool<C>>| {
            let mut spec = tool.spec(ctx)?;
            tool.name().clone_into(&mut spec.name);
            Some(spec)
        };
        self.0
            .iter()
            .filter_map(|tool| {
                Some(Offered {
                    spec: offer(tool)?,
                    traits: tool.traits(),
                    tool: tool.as_ref(),
                })
            })
            .collect()
    }
}

impl<C: ?Sized> fmt::Debug for ToolRegistry<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|t| t.name()))
            .finish()
    }
}

/// A tool in a turn that offers it.
pub(crate) struct Offered<'a, C: ?Sized> {
    pub(crate) spec: ToolSpec,
    pub(crate) traits: ToolTraits,
    pub(crate) tool: &'a dyn AgentTool<C>,
}

/// Why tools do not make a registry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RegistryError {
    /// Two tools have this name.
    #[error("two tools are called {0}")]
    DuplicateName(&'static str),
    /// A name has 1 to 64 letters, digits, `_` and `-`.
    #[error("{0:?} is no name for a tool")]
    InvalidName(&'static str),
}
