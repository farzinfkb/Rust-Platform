//! `generateContent` of Google's Gemini API.

use ports::llm_chat::{
    Capability, ChatError, ChatMessage, ChatRole, ChatStop, ChatUsage, ContentPart, MediaSource,
    ProviderState,
};
use serde_json::{Value, json};

use super::wire::{
    Answer, Ask, Choice, Shape, base64, count, input_of, object, take_list, take_text, tool_call,
};
use crate::text::short;

const PROVIDER: &str = "google";
const SIGNATURE: &str = "thoughtSignature";
/// What Google takes in place of a signature for a call that another model made.
const NO_SIGNATURE: &str = "skip_thought_signature_validator";
/// Starts the ids of calls that came without one. They are not sent back.
const MADE_UP: &str = "gen-";

pub(super) fn body(ask: &Ask<'_>) -> Result<Value, ChatError> {
    let request = ask.request;
    let mut contents: Vec<Value> = Vec::with_capacity(request.messages.len());
    let mut last = None;
    let signs = signs_calls(ask.model);
    for message in &request.messages {
        let role = match message.role {
            ChatRole::Assistant => "model",
            ChatRole::User | ChatRole::Tool => "user",
        };
        let mut parts = parts(message, signs)?;
        if parts.is_empty() {
            continue;
        }
        // The turns have to alternate, and results of tools are a turn of the user.
        let open = contents
            .last_mut()
            .filter(|_| last == Some(role))
            .and_then(|turn| turn.get_mut("parts"))
            .and_then(Value::as_array_mut);
        if let Some(open) = open {
            open.append(&mut parts);
        } else {
            contents.push(object([
                ("role", json!(role)),
                ("parts", Value::Array(parts)),
            ]));
        }
        last = Some(role);
    }
    let mut body = object([("contents", Value::Array(contents))]);
    if !request.system.is_empty() {
        body["systemInstruction"] = json!({"parts": [{"text": request.system}]});
    }
    let mut config = json!({"maxOutputTokens": request.max_tokens});
    if let Some(t) = request.temperature {
        config["temperature"] = json!(t);
    }
    if let Shape::Schema { schema, .. } = ask.shape {
        config["responseMimeType"] = json!("application/json");
        config["responseJsonSchema"] = schema.clone();
    }
    body["generationConfig"] = config;
    let tools = ask.tools();
    if !tools.specs.is_empty() {
        let specs: Value = tools
            .specs
            .iter()
            .map(|t| {
                json!({
                    "name": t.name, "description": t.description, "parametersJsonSchema": t.schema,
                })
            })
            .collect();
        body["tools"] = json!([{"functionDeclarations": specs}]);
        let mode = match tools.choice {
            Choice::Auto => None,
            Choice::None => Some(json!({"mode": "NONE"})),
            Choice::Required => Some(json!({"mode": "ANY"})),
            Choice::Named(name) => Some(json!({"mode": "ANY", "allowedFunctionNames": [name]})),
        };
        if let Some(mode) = mode {
            body["toolConfig"] = json!({"functionCallingConfig": mode});
        }
    }
    Ok(body)
}

/// Whether the model refuses a history in which the first call of an answer has no signature. Those before Gemini 3
/// do not.
fn signs_calls(model: &str) -> bool {
    !["gemini-1", "gemini-2"]
        .iter()
        .any(|old| model.starts_with(old))
}

fn parts(message: &ChatMessage, signs: bool) -> Result<Vec<Value>, ChatError> {
    let mut parts = Vec::with_capacity(message.parts.len());
    // A signature belongs to the part after it.
    let mut signature = None;
    let mut first_call = true;
    for part in &message.parts {
        let mut entry = match part {
            ContentPart::Text(text) if text.is_empty() => continue,
            ContentPart::Text(text) => json!({"text": text}),
            ContentPart::Image { mime, source } | ContentPart::Audio { mime, source } => {
                file(mime, source)?
            }
            ContentPart::Pdf { source, .. } => file("application/pdf", source)?,
            ContentPart::ToolCall(call) => {
                let call_part = json!({"name": call.name, "args": input_of(call)});
                object([("functionCall", with_id(call_part, &call.id))])
            }
            ContentPart::ToolResult(result) => {
                let key = if result.is_error { "error" } else { "result" };
                let response = object([(key, json!(result.text))]);
                let response = object([("name", json!(result.name)), ("response", response)]);
                object([("functionResponse", with_id(response, &result.call_id))])
            }
            ContentPart::ProviderState(state) if state.provider == PROVIDER => {
                parts.extend(signature.replace(&state.data).map(alone));
                continue;
            }
            _ => continue,
        };
        if let Some(signature) = signature.take() {
            entry[SIGNATURE] = signature.clone();
        } else if signs && first_call && matches!(part, ContentPart::ToolCall(_)) {
            entry[SIGNATURE] = json!(NO_SIGNATURE);
        }
        first_call &= !matches!(part, ContentPart::ToolCall(_));
        parts.push(entry);
    }
    parts.extend(signature.map(alone));
    Ok(parts)
}

/// A signature that came with an empty text.
fn alone(signature: &Value) -> Value {
    object([("text", json!("")), (SIGNATURE, signature.clone())])
}

fn with_id(mut part: Value, id: &str) -> Value {
    if !id.starts_with(MADE_UP) {
        part["id"] = json!(id);
    }
    part
}

fn file(mime: &str, source: &MediaSource) -> Result<Value, ChatError> {
    let MediaSource::Bytes(bytes) = source else {
        return Err(ChatError::Unsupported(Capability::MediaUrl));
    };
    let data = Value::String(base64(bytes));
    let data = object([("mimeType", json!(mime)), ("data", data)]);
    Ok(object([("inlineData", data)]))
}

pub(super) fn parse(ask: &Ask<'_>, mut answer: Value) -> Result<Answer, ChatError> {
    let usage = usage(&answer);
    let served_model = take_text(&mut answer, "modelVersion");
    let done = |parts, stop| Answer {
        parts,
        stop,
        usage,
        served_model,
    };
    let Some(candidate) = answer.pointer_mut("/candidates/0") else {
        // A prompt that was blocked has no candidates.
        return match answer.pointer("/promptFeedback/blockReason") {
            Some(Value::String(_)) => Ok(done(Vec::new(), ChatStop::Refusal)),
            _ => Err(ChatError::BadResponse),
        };
    };
    let stop = match candidate.get("finishReason").and_then(Value::as_str) {
        Some("STOP") => ChatStop::EndTurn,
        Some("MAX_TOKENS") => ChatStop::MaxTokens,
        Some("MALFORMED_FUNCTION_CALL") => ChatStop::InvalidToolInput,
        Some(
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY",
        ) => ChatStop::Refusal,
        Some(other) => ChatStop::Other(short(other)),
        None => return Err(ChatError::BadResponse),
    };
    let list = candidate
        .get_mut("content")
        .map(|content| take_list(content, "parts"))
        .unwrap_or_default();
    let mut parts = Vec::with_capacity(list.len());
    for (n, mut part) in list.into_iter().enumerate() {
        if part.get("thought") == Some(&Value::Bool(true)) {
            continue;
        }
        if let Some(signature) = take_text(&mut part, SIGNATURE) {
            parts.push(ContentPart::ProviderState(ProviderState {
                provider: PROVIDER.to_owned(),
                data: Value::String(signature),
            }));
        }
        if let Some(text) = take_text(&mut part, "text") {
            parts.push(ContentPart::Text(text));
        } else if let Some(call) = part.get_mut("functionCall")
            && let Some(name) = take_text(call, "name")
        {
            let made_up = || format!("{MADE_UP}{}", ask.place(n));
            let id = take_text(call, "id").unwrap_or_else(made_up);
            let args = call.get_mut("args").map(Value::take).unwrap_or_default();
            parts.push(ContentPart::ToolCall(tool_call(id, name, args)));
        }
    }
    Ok(done(parts, stop))
}

fn usage(answer: &Value) -> ChatUsage {
    let get = |name: &str| count(answer, &format!("/usageMetadata/{name}"));
    let input = get("promptTokenCount").unwrap_or(0);
    let input = input.saturating_add(get("toolUsePromptTokenCount").unwrap_or(0));
    let thoughts = get("thoughtsTokenCount");
    let output = get("candidatesTokenCount").unwrap_or(0);
    let mut usage = ChatUsage::new(input, output.saturating_add(thoughts.unwrap_or(0)));
    usage.reasoning_tokens = thoughts;
    usage.cached_input_tokens = get("cachedContentTokenCount");
    usage
}
