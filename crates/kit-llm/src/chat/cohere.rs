//! Version 2 of Cohere's chat API.

use ports::llm_chat::{
    Capability, ChatError, ChatMessage, ChatRole, ChatStop, ChatUsage, ContentPart, ProviderState,
};
use serde_json::{Value, json};

use super::wire::{
    Answer, Ask, Choice, Shape, address, count, function, function_call, object, result_text,
    take_list, take_text, tool_call,
};
use crate::text::{joined, short};

const PROVIDER: &str = "cohere";

pub(super) fn body(ask: &Ask<'_>) -> Result<Value, ChatError> {
    let request = ask.request;
    let mut messages = Vec::with_capacity(request.messages.len() + 1);
    if !request.system.is_empty() {
        messages.push(json!({"role": "system", "content": request.system}));
    }
    for m in &request.messages {
        message(m, &mut messages)?;
    }
    let mut body = json!({"model": ask.model, "max_tokens": request.max_tokens});
    body["messages"] = Value::Array(messages);
    if let Some(t) = request.temperature {
        body["temperature"] = json!(t);
    }
    let mut tools = ask.tools();
    if let Choice::Named(name) = tools.choice {
        // No tool can be named, so the others are left out.
        tools.specs.retain(|t| t.name == name);
    }
    if !tools.specs.is_empty() {
        body["tools"] = tools.specs.iter().map(function).collect();
        match tools.choice {
            Choice::Auto => {}
            Choice::None => body["tool_choice"] = json!("NONE"),
            Choice::Required | Choice::Named(_) => body["tool_choice"] = json!("REQUIRED"),
        }
    }
    if let Shape::Schema { schema, .. } = ask.shape {
        body["response_format"] = json!({"type": "json_object", "json_schema": schema});
    }
    Ok(body)
}

fn message(message: &ChatMessage, out: &mut Vec<Value>) -> Result<(), ChatError> {
    match message.role {
        ChatRole::User => {
            let content = message.parts.iter().map(part).collect::<Result<_, _>>()?;
            out.push(object([("role", json!("user")), ("content", content)]));
        }
        ChatRole::Assistant => {
            let mut entry = json!({"role": "assistant"});
            let mut text = String::new();
            let mut calls = Vec::new();
            for part in &message.parts {
                match part {
                    ContentPart::Text(t) => text.push_str(t),
                    ContentPart::ToolCall(call) => calls.push(function_call(&call.id, call)),
                    ContentPart::ProviderState(state) if state.provider == PROVIDER => {
                        entry["tool_plan"] = state.data.clone();
                    }
                    _ => {}
                }
            }
            if calls.is_empty() || !text.is_empty() {
                entry["content"] = Value::String(text);
            }
            if !calls.is_empty() {
                entry["tool_calls"] = Value::Array(calls);
            }
            out.push(entry);
        }
        ChatRole::Tool => {
            for part in &message.parts {
                if let ContentPart::ToolResult(result) = part {
                    out.push(json!({
                        "role": "tool", "tool_call_id": result.call_id, "content": result_text(result),
                    }));
                }
            }
        }
    }
    Ok(())
}

fn part(part: &ContentPart) -> Result<Value, ChatError> {
    match part {
        ContentPart::Text(text) => Ok(json!({"type": "text", "text": text})),
        ContentPart::Image { mime, source } => {
            let url = object([("url", Value::String(address(mime, source)))]);
            Ok(object([("type", json!("image_url")), ("image_url", url)]))
        }
        ContentPart::Pdf { .. } => Err(ChatError::Unsupported(Capability::Pdf)),
        _ => Err(ChatError::Unsupported(Capability::Audio)),
    }
}

pub(super) fn parse(ask: &Ask<'_>, mut answer: Value) -> Result<Answer, ChatError> {
    let stop = match answer.get("finish_reason").and_then(Value::as_str) {
        Some("COMPLETE" | "STOP_SEQUENCE") => ChatStop::EndTurn,
        Some("TOOL_CALL") => ChatStop::ToolUse,
        Some("MAX_TOKENS") => ChatStop::MaxTokens,
        Some("ERROR") => return Err(ChatError::Provider(502)),
        Some("TIMEOUT") => return Err(ChatError::Provider(504)),
        Some(other) => ChatStop::Other(short(other)),
        None => return Err(ChatError::BadResponse),
    };
    let message = answer
        .get_mut("message")
        .filter(|m| m.is_object())
        .ok_or(ChatError::BadResponse)?;
    let mut parts = Vec::new();
    if let Some(plan) = take_text(message, "tool_plan") {
        parts.push(ContentPart::ProviderState(ProviderState {
            provider: PROVIDER.to_owned(),
            data: Value::String(plan),
        }));
    }
    let text = joined(take_list(message, "content"));
    if !text.is_empty() {
        parts.push(ContentPart::Text(text));
    }
    for (n, mut call) in take_list(message, "tool_calls").into_iter().enumerate() {
        let id = take_text(&mut call, "id").unwrap_or_else(|| format!("call_{}", ask.place(n)));
        if let Some(function) = call.get_mut("function")
            && let Some(name) = take_text(function, "name")
        {
            let arguments = function.get_mut("arguments").map(Value::take);
            let call = tool_call(id, name, arguments.unwrap_or_default());
            parts.push(ContentPart::ToolCall(call));
        }
    }
    let get = |pointer| count(&answer, pointer);
    let mut usage = ChatUsage::new(
        get("/usage/tokens/input_tokens").unwrap_or(0),
        get("/usage/tokens/output_tokens").unwrap_or(0),
    );
    usage.cached_input_tokens = get("/usage/cached_tokens");
    Ok(Answer {
        parts,
        stop,
        usage,
        // It does not say.
        served_model: None,
    })
}
