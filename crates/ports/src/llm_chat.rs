//! A conversation with a large language model: tools, files, structured answers, and the model named
//! per call. One call, no streaming.
//!
//! The richer sibling of [`crate::llm`], for callers that need more than text. `kit-llm` implements
//! it. The caller names a model by a *route* and says for whom it asks; the implementation finds the
//! provider and the key.
//!
//! Privacy: whatever is in a request leaves the server for a third party. Contact details in the text
//! are taken out unless the request and the deployment both allow them ([`ContactData`]). That is a
//! safety net with holes, so send the minimum all the same. No type here prints text, files, tool
//! inputs or addresses in `Debug`.

use std::{fmt, sync::Arc, time::Duration};

use async_trait::async_trait;
use kit_tenant::ScopeId;
use serde_json::Value;

use crate::llm::{LlmError, LlmUsage};

/// Everything one call needs from the caller.
#[derive(Clone)]
#[non_exhaustive]
pub struct ChatRequest {
    /// Where it goes.
    pub model: ModelSelector,
    /// For whom and for what. Stays on this server.
    pub meta: CallMeta,
    /// Instructions for the model (may be empty).
    pub system: String,
    /// The conversation. The first message is from the user, the last one from the user or a tool.
    pub messages: Vec<ChatMessage>,
    /// Upper bound of generated tokens, thinking included.
    pub max_tokens: u32,
    /// A hint: adapters drop it where the provider refuses it. `None` is the provider's default.
    pub temperature: Option<f32>,
    /// What the model may call.
    pub tools: Vec<ToolSpec>,
    /// Whether it has to.
    pub tool_choice: ToolChoice,
    /// The shape of the answer.
    pub output: OutputFormat,
    /// The rest.
    pub options: ChatOptions,
}

impl ChatRequest {
    /// A request for a text answer without tools. Set the other fields afterwards.
    #[must_use]
    pub fn new(
        route: impl Into<String>,
        meta: CallMeta,
        messages: Vec<ChatMessage>,
        max_tokens: u32,
    ) -> Self {
        ChatRequest {
            model: ModelSelector {
                route: route.into(),
                fallbacks: Vec::new(),
            },
            meta,
            system: String::new(),
            messages,
            max_tokens,
            temperature: None,
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            output: OutputFormat::Text,
            options: ChatOptions::default(),
        }
    }
}

/// Redacted: sizes and names chosen by the application only.
impl fmt::Debug for ChatRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatRequest")
            .field("model", &self.model)
            .field("meta", &self.meta)
            .field("system_bytes", &self.system.len())
            .field("messages", &self.messages)
            .field("max_tokens", &self.max_tokens)
            .field("tools", &self.tools.len())
            .field("tool_choice", &self.tool_choice)
            .field("output", &self.output)
            .finish_non_exhaustive()
    }
}

/// A model and what to use instead of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSelector {
    /// `direct/<provider>/<model>`, or the id of a model at the gateway (`vendor/model`).
    pub route: String,
    /// Routes to try when the first one does not answer, in this order.
    pub fallbacks: Vec<String>,
}

/// For whom and for what a call is made. It picks the key and is written to logs and ledgers; the
/// provider never sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallMeta {
    /// The tenant whose key and budget are used. `None`: the application itself.
    pub scope: Option<ScopeId>,
    /// A short name of the kind of work, like `reply` or `digest`. Never text of a person.
    pub task: String,
    /// Ties the call to a trace.
    pub trace_id: Option<String>,
}

impl CallMeta {
    /// A call of the application itself.
    #[must_use]
    pub fn app(task: impl Into<String>) -> Self {
        CallMeta {
            scope: None,
            task: task.into(),
            trace_id: None,
        }
    }

    /// A call for a tenant.
    #[must_use]
    pub fn of(scope: ScopeId, task: impl Into<String>) -> Self {
        CallMeta {
            scope: Some(scope),
            ..CallMeta::app(task)
        }
    }
}

/// One message of the conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatMessage {
    /// Who said it.
    pub role: ChatRole,
    /// What it consists of, in order.
    pub parts: Vec<ContentPart>,
}

impl ChatMessage {
    /// Text of the user.
    #[must_use]
    pub fn user(text: impl Into<String>) -> Self {
        Self::user_parts(vec![ContentPart::Text(text.into())])
    }

    /// Text and files of the user.
    #[must_use]
    pub fn user_parts(parts: Vec<ContentPart>) -> Self {
        ChatMessage {
            role: ChatRole::User,
            parts,
        }
    }

    /// An earlier answer. In a tool loop give it [`ChatResponse::parts`] as they came.
    #[must_use]
    pub fn assistant(parts: Vec<ContentPart>) -> Self {
        ChatMessage {
            role: ChatRole::Assistant,
            parts,
        }
    }

    /// The results of all tools that the message before asked for.
    #[must_use]
    pub fn tool_results(results: Vec<ToolResult>) -> Self {
        ChatMessage {
            role: ChatRole::Tool,
            parts: results.into_iter().map(ContentPart::ToolResult).collect(),
        }
    }
}

/// Who said a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    /// The person or the program that asks.
    User,
    /// The model.
    Assistant,
    /// The tools, answering what the model asked for.
    Tool,
}

/// A piece of a message.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub enum ContentPart {
    /// Plain text.
    Text(String),
    /// A picture.
    Image {
        /// Its media type, like `image/png`.
        mime: String,
        /// The picture.
        source: MediaSource,
    },
    /// A sound recording.
    Audio {
        /// Its media type, like `audio/mpeg`.
        mime: String,
        /// The recording.
        source: MediaSource,
    },
    /// A PDF document.
    Pdf {
        /// A file name to show to the model. It leaves the server.
        name: Option<String>,
        /// The document.
        source: MediaSource,
    },
    /// In an assistant message: what the model asked for.
    ToolCall(ToolCall),
    /// In a tool message: the answer to a [`ToolCall`] with the same id.
    ToolResult(ToolResult),
    /// In an assistant message: what a provider wants to get back unchanged and in its place, such as
    /// the signed reasoning before a tool call. An adapter drops what is not its own.
    ProviderState(ProviderState),
}

/// Redacted: kinds and sizes only.
impl fmt::Debug for ContentPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ContentPart::Text(t) => write!(f, "Text({} bytes)", t.len()),
            ContentPart::Image { source, .. } => write!(f, "Image({source:?})"),
            ContentPart::Audio { source, .. } => write!(f, "Audio({source:?})"),
            ContentPart::Pdf { source, .. } => write!(f, "Pdf({source:?})"),
            ContentPart::ToolCall(c) => c.fmt(f),
            ContentPart::ToolResult(r) => r.fmt(f),
            ContentPart::ProviderState(s) => s.fmt(f),
        }
    }
}

/// Where a file comes from.
#[derive(Clone, PartialEq, Eq)]
pub enum MediaSource {
    /// Its bytes, sent within the request.
    Bytes(Arc<[u8]>),
    /// An address the provider fetches it from. Not every provider does.
    Url(String),
}

/// Redacted: an address can carry a signature.
impl fmt::Debug for MediaSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MediaSource::Bytes(b) => write!(f, "{} bytes", b.len()),
            MediaSource::Url(_) => f.write_str("url"),
        }
    }
}

/// A tool the model may call.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct ToolSpec {
    /// 1 to 64 letters, digits, `_` and `-`: what every provider takes.
    pub name: String,
    /// What it does and when to use it.
    pub description: String,
    /// A JSON Schema of its input, an object.
    pub input_schema: Value,
}

impl ToolSpec {
    /// All of it.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        ToolSpec {
            name: name.into(),
            description: description.into(),
            input_schema,
        }
    }
}

/// Redacted: the name only, for the rest can come from a tenant.
impl fmt::Debug for ToolSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolSpec")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Whether the model has to call a tool.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolChoice {
    /// The model decides.
    #[default]
    Auto,
    /// It must not.
    None,
    /// It has to call one. Some models refuse this ([`ChatError::Provider`] with 400).
    Required,
    /// It has to call this one. Some models refuse this ([`ChatError::Provider`] with 400).
    Named(String),
}

/// What the model asks for.
#[derive(Clone, PartialEq)]
pub struct ToolCall {
    /// Ties the result to the call.
    pub id: String,
    /// The tool. The model wrote it, so it may name none of yours.
    pub name: String,
    /// The input. The model wrote it: check it against the schema before use. `Null` when it was not JSON;
    /// [`ChatResponse::stop`] is then [`ChatStop::InvalidToolInput`], or [`ChatStop::MaxTokens`] when it was cut off.
    pub input: Value,
}

/// Redacted: the input is not printed.
impl fmt::Debug for ToolCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCall").finish_non_exhaustive()
    }
}

/// The answer of a tool.
#[derive(Clone, PartialEq, Eq)]
pub struct ToolResult {
    /// The id of the [`ToolCall`].
    pub call_id: String,
    /// The name of the tool called.
    pub name: String,
    /// What the model gets to read.
    pub text: String,
    /// The tool failed and `text` says why.
    pub is_error: bool,
}

/// Redacted: the size only.
impl fmt::Debug for ToolResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolResult")
            .field("bytes", &self.text.len())
            .field("is_error", &self.is_error)
            .finish_non_exhaustive()
    }
}

/// Data of a provider that goes back to it as it is.
#[derive(Clone, PartialEq)]
pub struct ProviderState {
    /// Whose it is.
    pub provider: String,
    /// Its content, which only the adapter of that provider reads.
    pub data: Value,
}

/// Redacted: it can hold reasoning about the conversation.
impl fmt::Debug for ProviderState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderState")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

/// The shape of the answer.
#[derive(Clone, PartialEq, Default)]
pub enum OutputFormat {
    /// Free text, and tool calls when there are tools.
    #[default]
    Text,
    /// A value that follows a schema, in [`ChatResponse::structured`]. The adapter uses the provider's own way
    /// and a forced tool call where there is none.
    JsonSchema {
        /// A name for the schema: 1 to 64 letters, digits, `_` and `-`.
        name: String,
        /// Every object in it has `additionalProperties: false` and lists all of its properties in `required`.
        schema: Value,
    },
    /// The same by a forced tool call, for models that do this better. A provider whose models refuse forced
    /// calls gets the schema in its own way.
    ForcedTool(ToolSpec),
}

/// Redacted: names only.
impl fmt::Debug for OutputFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OutputFormat::Text => f.write_str("Text"),
            OutputFormat::JsonSchema { name, .. } => write!(f, "JsonSchema({name:?})"),
            OutputFormat::ForcedTool(tool) => write!(f, "ForcedTool({:?})", tool.name),
        }
    }
}

/// Settings most calls leave alone.
#[derive(Debug, Clone, Default, PartialEq)]
#[non_exhaustive]
pub struct ChatOptions {
    /// The limit of one request to a provider, answer included. `None` is that of the implementation.
    pub timeout: Option<Duration>,
    /// Whether contact details may leave the server.
    pub contact_data: ContactData,
    /// For the gateway only. A direct route ignores them: there the contract of the key's owner decides.
    pub gateway: GatewayOptions,
}

/// Whether e-mail addresses, phone numbers and links in the text may leave the server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ContactData {
    /// They are taken out before anything is sent: of the instructions, the text, the inputs, results and
    /// descriptions of tools and the names of documents. Files, their addresses and schemas stay as they are.
    #[default]
    Withheld,
    /// They are sent. Refused unless the deployment permits it.
    Allowed,
}

/// What a gateway in front of many providers can be told.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GatewayOptions {
    /// Use only providers that do not keep or train on what is sent.
    pub deny_data_collection: bool,
    /// Turn a PDF into plain text at the gateway, which costs nothing, instead of showing it to the model.
    pub pdf_as_text: bool,
}

/// A completed call. Check `stop` before trusting the rest.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct ChatResponse {
    /// Text, tool calls and provider state, in the model's order.
    pub parts: Vec<ContentPart>,
    /// The value asked for with [`OutputFormat`]. `None` when there was none or it was not JSON.
    pub structured: Option<Value>,
    /// Token counts and the cost.
    pub usage: ChatUsage,
    /// Why generation ended.
    pub stop: ChatStop,
    /// The route that answered: the one asked for or one of its fallbacks.
    pub route: String,
    /// What the provider says answered, in its own words.
    pub served_model: Option<String>,
}

impl ChatResponse {
    /// An answer without usage.
    #[must_use]
    pub fn new(route: impl Into<String>, parts: Vec<ContentPart>, stop: ChatStop) -> Self {
        ChatResponse {
            parts,
            structured: None,
            usage: ChatUsage::default(),
            stop,
            route: route.into(),
            served_model: None,
        }
    }

    /// The text parts joined.
    #[must_use]
    pub fn text(&self) -> String {
        self.parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    /// What the model asked for. Answer every one of them in one [`ChatMessage::tool_results`].
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.parts.iter().filter_map(|p| match p {
            ContentPart::ToolCall(c) => Some(c),
            _ => None,
        })
    }
}

/// Redacted: the answer is not printed.
impl fmt::Debug for ChatResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatResponse")
            .field("parts", &self.parts)
            .field("structured", &self.structured.is_some())
            .field("usage", &self.usage)
            .field("stop", &self.stop)
            .field("route", &self.route)
            .field("served_model", &self.served_model)
            .finish()
    }
}

/// What a call used. Zero where the provider reports nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChatUsage {
    /// All tokens of the prompt, those from a cache included.
    pub input_tokens: u32,
    /// All tokens generated, reasoning included.
    pub output_tokens: u32,
    /// The part of `input_tokens` that came from the provider's cache.
    pub cached_input_tokens: Option<u32>,
    /// The part of `output_tokens` that was reasoning.
    pub reasoning_tokens: Option<u32>,
    /// What the call cost in millionths of a US dollar, rounded up, where the provider says so.
    pub cost_micro_usd: Option<u64>,
}

impl ChatUsage {
    /// Token counts without details.
    #[must_use]
    pub fn new(input_tokens: u32, output_tokens: u32) -> Self {
        ChatUsage {
            input_tokens,
            output_tokens,
            ..ChatUsage::default()
        }
    }
}

impl From<LlmUsage> for ChatUsage {
    fn from(u: LlmUsage) -> Self {
        ChatUsage::new(u.input_tokens, u.output_tokens)
    }
}

/// Why the model stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChatStop {
    /// It finished.
    EndTurn,
    /// It waits for the results of its tool calls.
    ToolUse,
    /// It called a tool with an input that is not JSON. The input is `Null`.
    InvalidToolInput,
    /// Cut off at `max_tokens`: text, tool inputs and structured values may be incomplete.
    MaxTokens,
    /// The provider declined or filtered the answer.
    Refusal,
    /// Anything else the provider reported (its token, never text).
    Other(String),
}

/// Why a call produced no answer. Carries no text of the request or the answer and no key.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChatError {
    /// Nothing is set up. Callers degrade.
    NotConfigured,
    /// Too many calls are in flight; try again shortly.
    Busy,
    /// The provider did not answer in time.
    Timeout,
    /// The provider could not be reached.
    Transport,
    /// The provider answered with this error status.
    Provider(u16),
    /// The provider answered with something unreadable.
    BadResponse,
    /// The request is unusable as it is.
    InvalidRequest(&'static str),
    /// The provider or the model cannot take a part of the request. Nothing was sent.
    Unsupported(Capability),
    /// There is no key for this provider and tenant.
    KeyMissing(String),
    /// The keys could not be read. Trying again may help.
    KeysUnavailable,
    /// A budget or a rule of the application refused the call before it was sent.
    Refused(Refusal),
}

impl fmt::Display for ChatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChatError::NotConfigured => f.write_str("llm is not configured"),
            ChatError::Busy => f.write_str("llm concurrency cap reached"),
            ChatError::Timeout => f.write_str("llm request timed out"),
            ChatError::Transport => f.write_str("llm provider unreachable"),
            ChatError::Provider(s) => write!(f, "llm provider answered {s}"),
            ChatError::BadResponse => f.write_str("llm provider answer unreadable"),
            ChatError::InvalidRequest(why) => write!(f, "invalid llm request: {why}"),
            ChatError::Unsupported(c) => write!(f, "the model does not take {c}"),
            ChatError::KeyMissing(p) => write!(f, "no key for llm provider {p}"),
            ChatError::KeysUnavailable => f.write_str("llm keys unavailable"),
            ChatError::Refused(r) => write!(f, "llm call refused: {}", r.code),
        }
    }
}

impl std::error::Error for ChatError {}

impl ChatError {
    /// Whether another provider may still answer: this one failed, and nothing says that the request is at fault.
    #[must_use]
    pub fn another_may_answer(&self) -> bool {
        match self {
            ChatError::Timeout | ChatError::Transport | ChatError::BadResponse => true,
            ChatError::Provider(status) => *status == 429 || *status >= 500,
            _ => false,
        }
    }
}

impl From<LlmError> for ChatError {
    fn from(e: LlmError) -> Self {
        match e {
            LlmError::NotConfigured => ChatError::NotConfigured,
            LlmError::Busy => ChatError::Busy,
            LlmError::Timeout => ChatError::Timeout,
            LlmError::Transport => ChatError::Transport,
            LlmError::Provider(s) => ChatError::Provider(s),
            LlmError::BadResponse => ChatError::BadResponse,
            LlmError::InvalidRequest(why) => ChatError::InvalidRequest(why),
        }
    }
}

/// Why the application itself refused a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// A stable code for programs.
    pub code: String,
    /// What to tell a person.
    pub message: String,
    /// Details for the caller, like the rule that was hit.
    pub meta: Value,
}

/// What not every provider or model can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Capability {
    /// Calling tools.
    Tools,
    /// Reading pictures.
    Image,
    /// Hearing recordings.
    Audio,
    /// Reading PDF documents.
    Pdf,
    /// Fetching a file from an address instead of getting its bytes.
    MediaUrl,
    /// Tools and a structured answer in one request.
    ToolsWithSchema,
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Capability::Tools => "tools",
            Capability::Image => "pictures",
            Capability::Audio => "audio",
            Capability::Pdf => "PDF documents",
            Capability::MediaUrl => "files by address",
            Capability::ToolsWithSchema => "tools together with a schema",
        })
    }
}

/// Holds a conversation with a model.
#[async_trait]
pub trait LlmChatPort: Send + Sync {
    /// Whether any provider can be used. `false` means every [`chat`](Self::chat) fails with
    /// [`ChatError::NotConfigured`].
    fn is_configured(&self) -> bool;

    /// Makes one call.
    ///
    /// # Errors
    ///
    /// See [`ChatError`]. A refusal of the model or a cut-off answer is not an error; it is reported in
    /// [`ChatResponse::stop`].
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, ChatError>;
}

/// The port when nothing is configured.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoChat;

#[async_trait]
impl LlmChatPort for NoChat {
    fn is_configured(&self) -> bool {
        false
    }

    async fn chat(&self, _request: ChatRequest) -> Result<ChatResponse, ChatError> {
        Err(ChatError::NotConfigured)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn debug_prints_no_content() {
        let secret = "s3cret";
        let call = ToolCall {
            id: secret.into(),
            name: secret.into(),
            input: json!({ "a": secret }),
        };
        let state = ProviderState {
            provider: "one".into(),
            data: json!(secret),
        };
        let parts = vec![
            ContentPart::Text(secret.into()),
            ContentPart::Image {
                mime: "image/png".into(),
                source: MediaSource::Url(format!("https://files.test/{secret}")),
            },
            ContentPart::Pdf {
                name: Some(secret.into()),
                source: MediaSource::Bytes(secret.as_bytes().into()),
            },
            ContentPart::ToolCall(call),
            ContentPart::ProviderState(state),
        ];
        let result = ToolResult {
            call_id: secret.into(),
            name: secret.into(),
            text: secret.into(),
            is_error: false,
        };
        let messages = vec![
            ChatMessage::user_parts(parts.clone()),
            ChatMessage::tool_results(vec![result]),
        ];
        let mut request = ChatRequest::new("a/b", CallMeta::app("reply"), messages, 10);
        request.system = secret.into();
        let tool = ToolSpec::new("find", secret, json!({ "title": secret }));
        let schema = OutputFormat::JsonSchema {
            name: "reply".into(),
            schema: json!({ "title": secret }),
        };
        let forced = OutputFormat::ForcedTool(tool.clone());
        request.output = schema;
        let mut response = ChatResponse::new("a/b", parts, ChatStop::EndTurn);
        response.structured = Some(json!(secret));
        let text = format!("{request:?} {response:?} {tool:?} {forced:?}");
        assert!(!text.contains(secret), "{text}");
        assert!(text.contains("a/b") && text.contains("reply"), "{text}");
    }

    #[test]
    fn text_and_calls_are_picked_from_the_parts() {
        let call = ToolCall {
            id: "1".into(),
            name: "find".into(),
            input: json!({}),
        };
        let parts = vec![
            ContentPart::Text("a".into()),
            ContentPart::ToolCall(call.clone()),
            ContentPart::Text("b".into()),
        ];
        let r = ChatResponse::new("a/b", parts, ChatStop::ToolUse);
        assert_eq!(r.text(), "ab");
        assert_eq!(r.tool_calls().collect::<Vec<_>>(), [&call]);
    }
}
