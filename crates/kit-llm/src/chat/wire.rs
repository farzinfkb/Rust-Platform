//! What the formats of the providers have in common.

use base64::{Engine, prelude::BASE64_STANDARD};
use ports::llm_chat::{
    Capability, ChatError, ChatRequest, ChatStop, ChatUsage, ContentPart, MediaSource,
    OutputFormat, ToolCall, ToolChoice, ToolSpec,
};
use serde_json::{Map, Value, json};

/// One request to one provider.
pub(super) struct Ask<'a> {
    pub(super) request: &'a ChatRequest,
    /// The provider's name of the model.
    pub(super) model: &'a str,
    /// What the gateway may use instead of it.
    pub(super) instead: &'a [String],
    pub(super) shape: Shape<'a>,
}

/// How the answer gets its structure.
#[derive(Clone, Copy)]
pub(super) enum Shape<'a> {
    Free,
    /// The provider holds the model to a schema.
    Schema {
        name: &'a str,
        schema: &'a Value,
    },
    /// The model has to call this tool, and its input is the answer.
    Tool(ForcedTool<'a>),
}

#[derive(Clone, Copy)]
pub(super) struct ForcedTool<'a> {
    pub(super) name: &'a str,
    pub(super) description: &'a str,
    pub(super) schema: &'a Value,
}

/// What a provider does by itself.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Structure {
    /// A schema, also next to tools.
    Schema,
    /// A schema, but not next to tools.
    SchemaWithoutTools,
    /// Only forced tool calls.
    ForcedTool,
    /// Only schemas: its models refuse forced calls.
    SchemaOnly,
}

impl<'a> Shape<'a> {
    pub(super) fn of(request: &'a ChatRequest, can: Structure) -> Result<Self, ChatError> {
        let tools = !request.tools.is_empty();
        match &request.output {
            OutputFormat::Text => Ok(Shape::Free),
            OutputFormat::JsonSchema { name, schema } => match can {
                Structure::ForcedTool | Structure::SchemaWithoutTools if tools => {
                    Err(ChatError::Unsupported(Capability::ToolsWithSchema))
                }
                Structure::ForcedTool => Ok(Shape::Tool(ForcedTool {
                    name,
                    description: "Gives the answer. Call it once with all of it.",
                    schema,
                })),
                _ => Ok(Shape::Schema { name, schema }),
            },
            OutputFormat::ForcedTool(tool) if can == Structure::SchemaOnly => Ok(Shape::Schema {
                name: &tool.name,
                schema: &tool.input_schema,
            }),
            OutputFormat::ForcedTool(tool) => Ok(Shape::Tool(ForcedTool {
                name: &tool.name,
                description: &tool.description,
                schema: &tool.input_schema,
            })),
        }
    }
}

/// Which tools a request names and what the model must do with them.
pub(super) struct Tools<'a> {
    pub(super) specs: Vec<ForcedTool<'a>>,
    pub(super) choice: Choice<'a>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Choice<'a> {
    Auto,
    None,
    Required,
    Named(&'a str),
}

impl<'a> Ask<'a> {
    /// A name for the call at `n` in the answer that no other one of the conversation has, for a provider that gave
    /// none.
    pub(super) fn place(&self, n: usize) -> String {
        format!("{}-{n}", self.request.messages.len())
    }

    pub(super) fn tools(&self) -> Tools<'a> {
        let spec = |t: &'a ToolSpec| ForcedTool {
            name: &t.name,
            description: &t.description,
            schema: &t.input_schema,
        };
        let mut specs: Vec<_> = self.request.tools.iter().map(spec).collect();
        let choice = match (self.shape, &self.request.tool_choice) {
            (Shape::Tool(tool), _) => {
                specs.push(tool);
                Choice::Named(tool.name)
            }
            (_, ToolChoice::Auto) => Choice::Auto,
            (_, ToolChoice::None) => Choice::None,
            (_, ToolChoice::Required) => Choice::Required,
            (_, ToolChoice::Named(name)) => Choice::Named(name),
        };
        Tools { specs, choice }
    }
}

/// What an adapter reads from an answer.
pub(super) struct Answer {
    pub(super) parts: Vec<ContentPart>,
    pub(super) stop: ChatStop,
    pub(super) usage: ChatUsage,
    pub(super) served_model: Option<String>,
}

impl Answer {
    /// The end that the parts tell of, where the provider's word for it says less.
    pub(super) fn settle(&mut self) {
        let mut calls = self.parts.iter().filter_map(|p| match p {
            ContentPart::ToolCall(call) => Some(call),
            _ => None,
        });
        if !matches!(self.stop, ChatStop::EndTurn | ChatStop::ToolUse) {
            return;
        }
        let first = calls.next();
        if first.into_iter().chain(calls).any(|c| c.input.is_null()) {
            self.stop = ChatStop::InvalidToolInput;
        } else if first.is_some() {
            self.stop = ChatStop::ToolUse;
        }
    }

    /// Takes the structured value out of the answer.
    pub(super) fn structured(&mut self, shape: Shape<'_>) -> Option<Value> {
        let name = match shape {
            Shape::Free => return None,
            Shape::Schema { .. } => {
                let text = self.parts.iter().filter_map(|p| match p {
                    ContentPart::Text(t) => Some(t.as_str()),
                    _ => None,
                });
                return json_in(&text.collect::<String>());
            }
            Shape::Tool(tool) => tool.name,
        };
        let mut value = None;
        self.parts.retain_mut(|part| match part {
            ContentPart::ToolCall(call) if call.name == name => {
                value.get_or_insert_with(|| call.input.take());
                false
            }
            _ => true,
        });
        let others = self
            .parts
            .iter()
            .any(|p| matches!(p, ContentPart::ToolCall(_)));
        if self.stop == ChatStop::ToolUse && !others {
            self.stop = ChatStop::EndTurn;
        }
        value.filter(|v| !v.is_null())
    }
}

/// The JSON of an answer, which some models put in a code block all the same.
fn json_in(text: &str) -> Option<Value> {
    let text = text.trim();
    let inner = text
        .strip_prefix("```")
        .and_then(|t| t.strip_suffix("```"))
        .map_or(text, |t| t.strip_prefix("json").unwrap_or(t));
    serde_json::from_str(inner).ok()
}

/// A tool call from the arguments a provider sent. Without them the input is empty, and what is no JSON is `Null`.
pub(super) fn tool_call(id: String, name: String, arguments: Value) -> ToolCall {
    let input = match arguments {
        Value::String(s) if s.trim().is_empty() => json!({}),
        Value::String(s) => match serde_json::from_str(&s) {
            Ok(Value::Null) => json!({}),
            Ok(input) => input,
            Err(_) => Value::Null,
        },
        Value::Null => json!({}),
        input => input,
    };
    ToolCall { id, name, input }
}

/// The input of a call in the history. Providers want an object.
pub(super) fn input_of(call: &ToolCall) -> Value {
    if call.input.is_object() {
        call.input.clone()
    } else {
        json!({})
    }
}

/// A tool as OpenAI's format has it.
pub(super) fn function(tool: &ForcedTool<'_>) -> Value {
    json!({"type": "function", "function": {
        "name": tool.name, "description": tool.description, "parameters": tool.schema,
    }})
}

/// A tool call as OpenAI's format has it.
pub(super) fn function_call(id: &str, call: &ToolCall) -> Value {
    let function = json!({"name": call.name, "arguments": input_of(call).to_string()});
    json!({"id": id, "type": "function", "function": function})
}

/// What a tool said, where a format has no place for "it failed".
pub(super) fn result_text(result: &ports::llm_chat::ToolResult) -> String {
    if result.is_error {
        format!("Error: {}", result.text)
    } else {
        result.text.clone()
    }
}

pub(super) fn base64(bytes: &[u8]) -> String {
    BASE64_STANDARD.encode(bytes)
}

/// A file as an address: its own, or one that holds the file.
pub(super) fn address(mime: &str, source: &MediaSource) -> String {
    match source {
        MediaSource::Bytes(bytes) => {
            let mut url = format!("data:{mime};base64,");
            BASE64_STANDARD.encode_string(bytes, &mut url);
            url
        }
        MediaSource::Url(url) => url.clone(),
    }
}

/// An object whose values are moved and not copied, as `json!` would do.
pub(super) fn object<const N: usize>(entries: [(&str, Value); N]) -> Value {
    let entries = entries.into_iter().map(|(k, v)| (k.to_owned(), v));
    Value::Object(entries.collect::<Map<_, _>>())
}

/// Takes a text out of an object.
pub(super) fn take_text(from: &mut Value, key: &str) -> Option<String> {
    match from.get_mut(key).map(Value::take) {
        Some(Value::String(s)) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// Takes a list out of an object; an empty one when it is not there.
pub(super) fn take_list(from: &mut Value, key: &str) -> Vec<Value> {
    match from.get_mut(key).map(Value::take) {
        Some(Value::Array(list)) => list,
        _ => Vec::new(),
    }
}

/// A count that may be missing.
pub(super) fn count(from: &Value, pointer: &str) -> Option<u32> {
    let n = from.pointer(pointer)?.as_u64()?;
    Some(u32::try_from(n).unwrap_or(u32::MAX))
}
