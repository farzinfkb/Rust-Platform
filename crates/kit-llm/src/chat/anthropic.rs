//! The Messages API of Anthropic.

use ports::llm_chat::{
    Capability, ChatError, ChatMessage, ChatRole, ChatStop, ChatUsage, ContentPart, MediaSource,
    ProviderState,
};
use serde_json::{Value, json};

use super::wire::{
    Answer, Ask, Choice, Shape, base64, count, input_of, object, take_list, take_text, tool_call,
};
use crate::text::short;

pub(super) const VERSION: &str = "2026-10-21";
pub(super) const PROVIDER: &str = "anthropic";

pub(super) fn body(ask: &Ask<'_>) -> Result<Value, ChatError> {
    let request = ask.request;
    let mut messages = Vec::with_capacity(request.messages.len());
    for message in &request.messages {
        let blocks = blocks(message)?;
        // One with nothing but the state of another provider has nothing left.
        if !blocks.is_empty() {
            let role = match message.role {
                ChatRole::Assistant => "assistant",
                ChatRole::User | ChatRole::Tool => "user",
            };
            messages.push(object([
                ("role", json!(role)),
                ("content", Value::Array(blocks)),
            ]));
        }
    }
    // A temperature is not sent: this version of the API has none.
    let mut body = json!({"model": ask.model, "max_tokens": request.max_tokens});
    body["messages"] = Value::Array(messages);
    if !request.system.is_empty() {
        body["system"] = json!(request.system);
    }
    let tools = ask.tools();
    if !tools.specs.is_empty() {
        let specs = tools.specs.iter().map(
            |t| json!({"name": t.name, "description": t.description, "input_schema": t.schema}),
        );
        body["tools"] = specs.collect();
        // A schema that stands for a forced call leaves no choice either.
        let forced = matches!(request.output, ports::llm_chat::OutputFormat::ForcedTool(_));
        match tools.choice {
            _ if forced => body["tool_choice"] = json!({"type": "none"}),
            Choice::Auto => {}
            Choice::None => body["tool_choice"] = json!({"type": "none"}),
            Choice::Required => body["tool_choice"] = json!({"type": "any"}),
            Choice::Named(name) => body["tool_choice"] = json!({"type": "tool", "name": name}),
        }
    }
    if let Shape::Schema { schema, .. } = ask.shape {
        body["output_config"] = json!({"format": {"type": "json_schema", "schema": schema}});
    }
    Ok(body)
}

fn blocks(message: &ChatMessage) -> Result<Vec<Value>, ChatError> {
    let mut blocks = Vec::with_capacity(message.parts.len());
    for part in &message.parts {
        blocks.push(match part {
            // A text without a character that shows is refused.
            ContentPart::Text(text) if text.trim().is_empty() => continue,
            ContentPart::Text(text) => json!({"type": "text", "text": text}),
            ContentPart::Image { mime, source } => {
                object([("type", json!("image")), ("source", file(mime, source))])
            }
            ContentPart::Pdf { name, source } => {
                let source = file("application/pdf", source);
                let mut block = object([("type", json!("document")), ("source", source)]);
                if let Some(name) = name {
                    block["title"] = json!(name);
                }
                block
            }
            ContentPart::Audio { .. } => return Err(ChatError::Unsupported(Capability::Audio)),
            ContentPart::ToolCall(call) => json!({
                "type": "tool_use", "id": call_id(&call.id), "name": call.name, "input": input_of(call),
            }),
            ContentPart::ToolResult(result) => json!({
                "type": "tool_result", "tool_use_id": call_id(&result.call_id), "content": result.text,
                "is_error": result.is_error,
            }),
            ContentPart::ProviderState(state) if state.provider == PROVIDER => state.data.clone(),
            _ => continue,
        });
    }
    Ok(blocks)
}

/// An id made elsewhere can have characters that are refused here.
fn call_id(id: &str) -> String {
    let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    id.replace(|c| !fits(c), "_")
}

fn file(mime: &str, source: &MediaSource) -> Value {
    match source {
        MediaSource::Bytes(bytes) => object([
            ("type", json!("base64")),
            ("media_type", json!(mime)),
            ("data", Value::String(base64(bytes))),
        ]),
        MediaSource::Url(url) => json!({"type": "url", "url": url}),
    }
}

pub(super) fn parse(mut answer: Value) -> Result<Answer, ChatError> {
    let stop = match answer.get("stop_reason").and_then(Value::as_str) {
        Some("end_turn" | "stop_sequence") => ChatStop::EndTurn,
        Some("tool_use") => ChatStop::ToolUse,
        Some("max_tokens" | "model_context_window_exceeded") => ChatStop::MaxTokens,
        Some("refusal") => ChatStop::Refusal,
        Some(other) => ChatStop::Other(short(other)),
        None => return Err(ChatError::BadResponse),
    };
    let blocks = take_list(&mut answer, "content");
    let parts = blocks.into_iter().filter_map(|mut block| {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => take_text(&mut block, "text").map(ContentPart::Text),
            Some("tool_use") => {
                let id = take_text(&mut block, "id")?;
                let name = take_text(&mut block, "name")?;
                let input = block.get_mut("input").map(Value::take).unwrap_or_default();
                Some(ContentPart::ToolCall(tool_call(id, name, input)))
            }
            // Reasoning and whatever comes later goes back as it is.
            _ => Some(ContentPart::ProviderState(ProviderState {
                provider: PROVIDER.to_owned(),
                data: block,
            })),
        }
    });
    let parts = parts.collect();
    let get = |pointer| count(&answer, pointer);
    let cached = get("/usage/cache_read_input_tokens");
    let input = get("/usage/input_tokens")
        .unwrap_or(0)
        .saturating_add(get("/usage/cache_creation_input_tokens").unwrap_or(0))
        .saturating_add(cached.unwrap_or(0));
    let mut usage = ChatUsage::new(input, get("/usage/output_tokens").unwrap_or(0));
    usage.cached_input_tokens = cached;
    usage.reasoning_tokens = get("/usage/output_tokens_details/thinking_tokens");
    Ok(Answer {
        parts,
        stop,
        usage,
        served_model: take_text(&mut answer, "model"),
    })
}
