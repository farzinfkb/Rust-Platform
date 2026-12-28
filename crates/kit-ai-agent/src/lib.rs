//! Runs a language model that may call tools of the application, behind `ports::llm_chat::LlmChatPort`.
//!
//! - [`AgentTool`] is one tool, and [`ToolRegistry`] is all of them. A tool says for each turn whether it is offered.
//! - [`run`] asks the model, runs the tools it calls and asks again, until it answers, a tool ends the turn, the steps
//!   are used up or the time is over.
//! - [`run_on`] does the same and gives the turn to the next model once, when the first one could not use it.
//! - [`core`] puts the words of other people into instructions. It also builds for wasm32.
//!
//! # What holds
//!
//! - **No change is made twice.** A turn goes to another model only when no tool has an action that was done, none failed
//!   after a part of its work and none was left without an end. One that only read, and answers without an action, does
//!   not count. See [`AgentError::may_try_another`].
//! - An answer with a call that cannot be used runs none of its calls: a tool that is not offered, an input that the
//!   tool does not take, or an answer that was cut off.
//! - After the deadline no tool starts. Those under way hear of it through [`AbortSignal`] and get [`SETTLE`] to end.
//! - A failed run says what its tools did, what it used and which model answered.
//! - Errors and `Debug` have no text of the conversation.
//!
//! A run that is dropped drops its tools where they are, as every future. A tool whose work must not stop half-way does
//! it in one transaction or in a task of its own.
#![cfg_attr(
    test,
    allow(clippy::unwrap_used, reason = "a failed test should panic")
)]

pub mod core;
#[cfg(feature = "runtime")]
mod runtime;

#[cfg(feature = "runtime")]
pub use runtime::*;
