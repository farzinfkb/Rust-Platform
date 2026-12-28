//! Everything that runs. It needs `ports`, which does not build for wasm32.

mod abort;
mod outcome;
mod run;
mod tool;

pub use abort::{AbortSignal, Aborter};
pub use outcome::{ActionRecord, AgentError, AgentRun, AgentUsage, Cause};
pub use run::{
    AgentSpec, DEFAULT_STEPS, DEFAULT_TIMEOUT, MAX_CALLS, MAX_TIMEOUT, RETRY_AFTER, SETTLE,
    TOOL_TIMED_OUT, TOOL_UNFINISHED, run, run_on,
};
pub use tool::{AgentTool, RegistryError, ToolFailure, ToolOutcome, ToolRegistry, ToolTraits};
