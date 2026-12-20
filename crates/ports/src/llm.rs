//! Large-language-model completion (decisions §110, INT-21). One call, no tools, no streaming.
//!
//! Callers describe *what* to ask; the implementation (`kit-llm`) decides *where* it goes (the
//! provider kind, the egress route, the key). When no provider is configured the port answers
//! [`LlmError::NotConfigured`] and callers degrade (an endpoint answers 503, a job skips).
//!
//! Privacy contract for callers: whatever is put in a request leaves the server for a third
//! party. Send the minimum; never contact details, identifiers or secrets. The request type
//! prints only sizes in `Debug`, never text, so a stray `{:?}` cannot leak a prompt into a log.

use std::fmt;

use async_trait::async_trait;
use serde_json::Value;

/// Who said a message in the conversation. The system prompt is separate ([`LlmRequest::system`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmRole {
    User,
    Assistant,
}

impl LlmRole {
    pub fn as_str(self) -> &'static str {
        match self {
            LlmRole::User => "user",
            LlmRole::Assistant => "assistant",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct LlmMessage {
    pub role: LlmRole,
    pub content: String,
}

impl LlmMessage {
    pub fn user(content: impl Into<String>) -> Self {
        LlmMessage {
            role: LlmRole::User,
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        LlmMessage {
            role: LlmRole::Assistant,
            content: content.into(),
        }
    }
}

#[derive(Clone)]
pub struct LlmRequest {
    /// Instructions for the model (may be empty).
    pub system: String,
    /// Alternating turns, the first one from the user.
    pub messages: Vec<LlmMessage>,
    /// Upper bound of generated tokens (required by every provider).
    pub max_tokens: u32,
    /// `None` leaves the provider default.
    pub temperature: Option<f32>,
    /// A JSON Schema the answer must follow (the text is then a JSON document); `None` = free text.
    pub response_format: Option<Value>,
}

impl LlmRequest {
    pub fn new(system: impl Into<String>, messages: Vec<LlmMessage>, max_tokens: u32) -> Self {
        LlmRequest {
            system: system.into(),
            messages,
            max_tokens,
            temperature: None,
            response_format: None,
        }
    }

    /// Total characters the prompt carries (system plus turns), for limits and logs.
    pub fn prompt_chars(&self) -> usize {
        self.system.chars().count()
            + self
                .messages
                .iter()
                .map(|m| m.content.chars().count())
                .sum::<usize>()
    }
}

/// Redacted: sizes only.
impl fmt::Debug for LlmRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmRequest")
            .field("messages", &self.messages.len())
            .field("prompt_chars", &self.prompt_chars())
            .field("max_tokens", &self.max_tokens)
            .field("structured", &self.response_format.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LlmUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmStopReason {
    /// The model finished.
    EndTurn,
    /// Cut off at `max_tokens`: the text may be incomplete (and invalid JSON when structured).
    MaxTokens,
    /// The provider declined or filtered the answer.
    Refusal,
    /// Anything else the provider reported (the raw token, never text).
    Other(String),
}

#[derive(Clone, PartialEq, Eq)]
pub struct LlmResponse {
    pub text: String,
    pub usage: LlmUsage,
    pub stop_reason: LlmStopReason,
}

/// Redacted: the answer text is not printed.
impl fmt::Debug for LlmResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmResponse")
            .field("text_chars", &self.text.chars().count())
            .field("usage", &self.usage)
            .field("stop_reason", &self.stop_reason)
            .finish()
    }
}

/// Why a call produced no answer. Carries no request or response text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmError {
    /// No provider is set up (`LLM_PROVIDER` unset). Callers degrade.
    NotConfigured,
    /// The per-process concurrency cap is full; try again shortly.
    Busy,
    /// The provider did not answer in time.
    Timeout,
    /// Could not reach the provider (connect, TLS, relay).
    Transport,
    /// The provider answered with an error status (the status only).
    Provider(u16),
    /// The provider answered with something this code cannot read.
    BadResponse,
    /// The request itself is unusable (no messages, `max_tokens` 0).
    InvalidRequest(&'static str),
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LlmError::NotConfigured => f.write_str("llm is not configured"),
            LlmError::Busy => f.write_str("llm concurrency cap reached"),
            LlmError::Timeout => f.write_str("llm request timed out"),
            LlmError::Transport => f.write_str("llm provider unreachable"),
            LlmError::Provider(s) => write!(f, "llm provider answered {s}"),
            LlmError::BadResponse => f.write_str("llm provider answer unreadable"),
            LlmError::InvalidRequest(why) => write!(f, "invalid llm request: {why}"),
        }
    }
}

impl std::error::Error for LlmError {}

#[async_trait]
pub trait LlmPort: Send + Sync {
    /// Whether a provider is set up. `false` means every [`complete`](Self::complete) fails with
    /// [`LlmError::NotConfigured`]; check it to hide a feature without making a call.
    fn is_configured(&self) -> bool;

    async fn complete(&self, request: LlmRequest) -> Result<LlmResponse, LlmError>;
}

/// The port when nothing is configured.
#[derive(Debug, Clone, Copy, Default)]
pub struct NotConfigured;

#[async_trait]
impl LlmPort for NotConfigured {
    fn is_configured(&self) -> bool {
        false
    }

    async fn complete(&self, _request: LlmRequest) -> Result<LlmResponse, LlmError> {
        Err(LlmError::NotConfigured)
    }
}
