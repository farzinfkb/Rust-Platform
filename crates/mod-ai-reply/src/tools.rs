//! The two tools that every turn has: a person takes over, and a playbook is applied.

use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use kit_ai_agent::core::prompt_label;
use kit_ai_agent::{AbortSignal, AgentTool, ToolFailure, ToolOutcome, ToolTraits};
use ports::llm_chat::{ToolCall, ToolSpec};
use serde_json::{Value, json};

use crate::ReplyJob;
use crate::core::ReplyPlaybook;

/// The tool with which the model gives a conversation to a person.
pub const HANDOFF_TOOL: &str = "handoff_to_human";
/// The tool with which it applies a playbook. It is offered when there is one.
pub const PLAYBOOK_TOOL: &str = "apply_playbook";

/// The longest reason of a hand-over, in characters.
const MAX_REASON: usize = 300;
const MAX_NAME: usize = 80;
const MAX_APPLIES: usize = 500;

/// What the model has decided.
#[derive(Default, Clone)]
pub(crate) struct Choice {
    pub(crate) handoff: Option<String>,
    /// Its name.
    pub(crate) playbook: Option<String>,
}

/// One turn, as tools see it.
pub struct Turn<C> {
    /// The message that is being answered. For whom a tool acts comes from here, never from what the model asks for.
    pub job: ReplyJob,
    /// What the application knows about the turn.
    pub context: C,
    playbooks: Vec<ReplyPlaybook>,
    choice: Mutex<Choice>,
}

impl<C> Turn<C> {
    /// A turn. The engine makes its own; this is for tests of tools.
    #[must_use]
    pub fn new(job: ReplyJob, playbooks: Vec<ReplyPlaybook>, context: C) -> Self {
        Self {
            job,
            context,
            playbooks,
            choice: Mutex::default(),
        }
    }

    pub(crate) fn choice(&self) -> MutexGuard<'_, Choice> {
        self.choice.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Without the context.
impl<C> fmt::Debug for Turn<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Turn")
            .field("job", &self.job)
            .finish_non_exhaustive()
    }
}

pub(crate) struct HandOff;

#[async_trait]
impl<C: Send + Sync> AgentTool<Turn<C>> for HandOff {
    fn name(&self) -> &'static str {
        HANDOFF_TOOL
    }

    fn spec(&self, _: &Turn<C>) -> Option<ToolSpec> {
        Some(ToolSpec::new(
            HANDOFF_TOOL,
            "Gives the conversation to a person of the team. Use it when the customer asks for a person, is upset, or needs \
             something that you cannot do or do not know. The customer is told that somebody will answer.",
            json!({
                "type": "object",
                "properties": {"reason": {"type": "string", "description": "Why, in one short line for the team."}},
                "required": ["reason"],
                "additionalProperties": false,
            }),
        ))
    }

    fn traits(&self) -> ToolTraits {
        ToolTraits::stopping()
    }

    async fn call(
        &self,
        turn: &Turn<C>,
        call: &ToolCall,
        _: &AbortSignal,
    ) -> Result<ToolOutcome, ToolFailure> {
        let reason = call.input.get("reason").and_then(Value::as_str);
        let mut reason = prompt_label(reason, MAX_REASON);
        if reason.is_empty() {
            "the model asked for a person".clone_into(&mut reason);
        }
        turn.choice().handoff = Some(reason);
        Ok(ToolOutcome::action(call, true, "Handed to the team"))
    }
}

pub(crate) struct ApplyPlaybook;

#[async_trait]
impl<C: Send + Sync> AgentTool<Turn<C>> for ApplyPlaybook {
    fn name(&self) -> &'static str {
        PLAYBOOK_TOOL
    }

    fn spec(&self, turn: &Turn<C>) -> Option<ToolSpec> {
        if turn.playbooks.is_empty() {
            return None;
        }
        let names: Vec<_> = turn.playbooks.iter().map(|one| one.name.as_str()).collect();
        let cases = turn.playbooks.iter().map(|one| {
            let name = prompt_label(Some(&one.name), MAX_NAME);
            let applies = prompt_label(Some(&one.applies), MAX_APPLIES);
            format!("\n- {name}: {applies}")
        });
        let description = "Does what the team has prepared for a case, instead of an answer of your own. Use it when one of \
                           these fits, and only once in a conversation:"
            .to_owned();
        Some(ToolSpec::new(
            PLAYBOOK_TOOL,
            cases.fold(description, |all, one| all + &one),
            json!({
                "type": "object",
                "properties": {"name": {"type": "string", "enum": names}},
                "required": ["name"],
                "additionalProperties": false,
            }),
        ))
    }

    /// One more step when it named none of them.
    fn traits(&self) -> ToolTraits {
        ToolTraits::stepping().max_steps(2)
    }

    async fn call(
        &self,
        turn: &Turn<C>,
        call: &ToolCall,
        _: &AbortSignal,
    ) -> Result<ToolOutcome, ToolFailure> {
        let name = call.input.get("name").and_then(Value::as_str);
        let found = turn
            .playbooks
            .iter()
            .find(|one| Some(&*one.name) == name)
            .ok_or_else(|| ToolFailure::Failed("There is no such case.".to_owned()))?;
        turn.choice().playbook = Some(found.name.clone());
        Ok(ToolOutcome::text("Done.").ending_the_turn())
    }
}
