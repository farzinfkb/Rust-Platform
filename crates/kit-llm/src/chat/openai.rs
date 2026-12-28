//! The chat completions format of OpenAI, which most providers speak, each with differences of its own.

use std::borrow::Cow;

use ports::llm_chat::{
    Capability, ChatError, ChatMessage, ChatRole, ChatStop, ChatUsage, ContentPart, MediaSource,
    ProviderState, ToolCall,
};
use serde_json::{Value, json};

use super::{
    decimal::{scaled_up, scaled_up_json},
    wire::{
        Answer, Ask, Choice, Shape, Structure, address, base64, count, function, function_call,
        object, result_text, take_list, take_text, tool_call,
    },
};
use crate::{
    core::ProviderId,
    text::{joined, short},
};

/// How one provider differs.
pub(super) struct Preset {
    provider: ProviderId,
    token_field: &'static str,
    /// OpenAI's current models refuse one.
    temperature: bool,
    pub(super) structure: Structure,
    pdf: Pdf,
    audio: Audio,
    /// The field of a message with reasoning that has to come back.
    state: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pdf {
    No,
    /// A `file` part with its content.
    File,
    /// The same, or with an address.
    FileOrUrl,
    /// A `document_url` part.
    DocumentUrl,
}

#[derive(Clone, Copy)]
enum Audio {
    No,
    /// `input_audio` with these formats.
    Formats(&'static [&'static str]),
    /// The recording itself as `input_audio`.
    Bare,
}

const fn plain(provider: ProviderId) -> Preset {
    Preset {
        provider,
        token_field: "max_tokens",
        temperature: true,
        structure: Structure::Schema,
        pdf: Pdf::No,
        audio: Audio::No,
        state: None,
    }
}

static OPENAI: Preset = Preset {
    token_field: "max_completion_tokens",
    temperature: false,
    pdf: Pdf::File,
    audio: Audio::Formats(&["wav", "mp3"]),
    ..plain(ProviderId::OpenAi)
};
static OPENROUTER: Preset = Preset {
    pdf: Pdf::FileOrUrl,
    audio: Audio::Formats(&["wav", "mp3", "aac", "ogg", "flac", "m4a"]),
    state: Some("reasoning_details"),
    ..plain(ProviderId::OpenRouter)
};
static DEEPSEEK: Preset = Preset {
    structure: Structure::ForcedTool,
    pdf: Pdf::File,
    state: Some("reasoning_content"),
    ..plain(ProviderId::DeepSeek)
};
static GROQ: Preset = Preset {
    token_field: "max_completion_tokens",
    structure: Structure::ForcedTool,
    ..plain(ProviderId::Groq)
};
static TOGETHER: Preset = Preset {
    audio: Audio::Formats(&["wav"]),
    ..plain(ProviderId::TogetherAi)
};
static FIREWORKS: Preset = plain(ProviderId::Fireworks);
static XAI: Preset = Preset {
    token_field: "max_completion_tokens",
    ..plain(ProviderId::Xai)
};
static MISTRAL: Preset = Preset {
    pdf: Pdf::DocumentUrl,
    audio: Audio::Bare,
    ..plain(ProviderId::Mistral)
};

/// The preset of a provider. Those with a format of their own have none and never get here.
pub(super) fn preset(provider: ProviderId) -> &'static Preset {
    match provider {
        ProviderId::OpenRouter => &OPENROUTER,
        ProviderId::DeepSeek => &DEEPSEEK,
        ProviderId::Groq => &GROQ,
        ProviderId::TogetherAi => &TOGETHER,
        ProviderId::Fireworks => &FIREWORKS,
        ProviderId::Xai => &XAI,
        ProviderId::Mistral => &MISTRAL,
        ProviderId::OpenAi | ProviderId::Anthropic | ProviderId::Google | ProviderId::Cohere => {
            &OPENAI
        }
    }
}

pub(super) fn body(preset: &Preset, ask: &Ask<'_>) -> Result<Value, ChatError> {
    let request = ask.request;
    let mut messages = Vec::with_capacity(request.messages.len() + 1);
    if !request.system.is_empty() {
        messages.push(json!({"role": "system", "content": request.system}));
    }
    for message in &request.messages {
        preset.message(message, &mut messages)?;
    }
    let mut body = json!({"model": ask.model});
    body["messages"] = Value::Array(messages);
    body[preset.token_field] = json!(request.max_tokens);
    if let Some(t) = request.temperature.filter(|_| preset.temperature) {
        body["temperature"] = json!(t);
    }
    let tools = ask.tools();
    if !tools.specs.is_empty() {
        body["tools"] = tools.specs.iter().map(function).collect();
        match tools.choice {
            Choice::Auto => {}
            Choice::None => body["tool_choice"] = json!("none"),
            Choice::Required => body["tool_choice"] = json!("required"),
            Choice::Named(name) => {
                body["tool_choice"] = json!({"type": "function", "function": {"name": name}});
            }
        }
        if preset.provider == ProviderId::DeepSeek
            && matches!(tools.choice, Choice::Required | Choice::Named(_))
        {
            // It refuses to be forced while it reasons.
            body["thinking"] = json!({"type": "disabled"});
        }
    }
    if let Shape::Schema { name, schema } = ask.shape {
        body["response_format"] = json!({
            "type": "json_schema",
            "json_schema": {"name": name, "schema": schema, "strict": true},
        });
    }
    if preset.provider == ProviderId::OpenRouter {
        gateway(ask, &mut body);
    }
    Ok(body)
}

/// What only the gateway understands.
fn gateway(ask: &Ask<'_>, body: &mut Value) {
    let options = ask.request.options.gateway;
    if !ask.instead.is_empty() {
        let models = std::iter::once(ask.model).chain(ask.instead.iter().map(String::as_str));
        body["models"] = models.collect();
    }
    if options.deny_data_collection {
        body["provider"]["data_collection"] = json!("deny");
    }
    if matches!(ask.shape, Shape::Schema { .. }) {
        // Otherwise it may pick a provider that ignores the schema.
        body["provider"]["require_parameters"] = json!(true);
    }
    if options.pdf_as_text {
        body["plugins"] = json!([{"id": "file-parser", "pdf": {"engine": "cloudflare-ai"}}]);
    }
}

impl Preset {
    fn message(&self, message: &ChatMessage, out: &mut Vec<Value>) -> Result<(), ChatError> {
        match message.role {
            ChatRole::User => {
                let content = match message.parts.as_slice() {
                    [ContentPart::Text(text)] => json!(text),
                    parts => parts
                        .iter()
                        .map(|p| self.part(p))
                        .collect::<Result<_, _>>()?,
                };
                out.push(object([("role", json!("user")), ("content", content)]));
            }
            ChatRole::Assistant => out.push(self.assistant(message)),
            ChatRole::Tool => {
                for part in &message.parts {
                    let ContentPart::ToolResult(result) = part else {
                        continue;
                    };
                    let mut entry = json!({
                        "role": "tool",
                        "tool_call_id": self.call_id(&result.call_id),
                        "content": result_text(result),
                    });
                    if self.provider == ProviderId::Mistral {
                        entry["name"] = json!(result.name);
                    }
                    out.push(entry);
                }
            }
        }
        Ok(())
    }

    fn assistant(&self, message: &ChatMessage) -> Value {
        let mut text = String::new();
        let mut calls = Vec::new();
        let mut entry = json!({"role": "assistant"});
        for part in &message.parts {
            match part {
                ContentPart::Text(t) => text.push_str(t),
                ContentPart::ToolCall(call) => {
                    calls.push(function_call(&self.call_id(&call.id), call));
                }
                ContentPart::ProviderState(state) if state.provider == self.provider.as_str() => {
                    if let Some(field) = self.state {
                        entry[field] = state.data.clone();
                    }
                }
                _ => {}
            }
        }
        entry["content"] = if text.is_empty() && !calls.is_empty() {
            Value::Null
        } else {
            Value::String(text)
        };
        if !calls.is_empty() {
            entry["tool_calls"] = Value::Array(calls);
        }
        entry
    }

    fn part(&self, part: &ContentPart) -> Result<Value, ChatError> {
        match part {
            ContentPart::Text(text) => Ok(json!({"type": "text", "text": text})),
            ContentPart::Image { mime, source } => {
                let url = Value::String(address(mime, source));
                let url = match self.provider {
                    ProviderId::Mistral => url,
                    _ => object([("url", url)]),
                };
                Ok(object([("type", json!("image_url")), ("image_url", url)]))
            }
            ContentPart::Pdf { name, source } => self.pdf(name.as_deref(), source),
            ContentPart::Audio { mime, source } => self.audio(mime, source),
            _ => Err(ChatError::InvalidRequest(
                "a part that does not belong to the role",
            )),
        }
    }

    fn pdf(&self, name: Option<&str>, source: &MediaSource) -> Result<Value, ChatError> {
        let is_url = matches!(source, MediaSource::Url(_));
        let name = json!(name.unwrap_or("document.pdf"));
        match self.pdf {
            Pdf::No => Err(ChatError::Unsupported(Capability::Pdf)),
            Pdf::File if is_url => Err(ChatError::Unsupported(Capability::MediaUrl)),
            Pdf::File | Pdf::FileOrUrl => {
                let data = Value::String(address("application/pdf", source));
                let file = object([("filename", name), ("file_data", data)]);
                Ok(object([("type", json!("file")), ("file", file)]))
            }
            Pdf::DocumentUrl => Ok(object([
                ("type", json!("document_url")),
                (
                    "document_url",
                    Value::String(address("application/pdf", source)),
                ),
                ("document_name", name),
            ])),
        }
    }

    fn audio(&self, mime: &str, source: &MediaSource) -> Result<Value, ChatError> {
        let format = match mime.trim_start_matches("audio/") {
            "wav" | "x-wav" | "wave" | "vnd.wave" => "wav",
            "mpeg" | "mp3" => "mp3",
            "aac" => "aac",
            "ogg" => "ogg",
            "flac" | "x-flac" => "flac",
            "mp4" | "m4a" | "x-m4a" => "m4a",
            _ => return Err(ChatError::Unsupported(Capability::Audio)),
        };
        let sound = match (self.audio, source) {
            (Audio::No, _) => return Err(ChatError::Unsupported(Capability::Audio)),
            (Audio::Formats(known), _) if !known.contains(&format) => {
                return Err(ChatError::Unsupported(Capability::Audio));
            }
            (Audio::Formats(_), MediaSource::Url(_)) => {
                return Err(ChatError::Unsupported(Capability::MediaUrl));
            }
            (Audio::Formats(_), MediaSource::Bytes(bytes)) => object([
                ("data", Value::String(base64(bytes))),
                ("format", json!(format)),
            ]),
            (Audio::Bare, MediaSource::Bytes(bytes)) => Value::String(base64(bytes)),
            (Audio::Bare, MediaSource::Url(url)) => json!(url),
        };
        Ok(object([
            ("type", json!("input_audio")),
            ("input_audio", sound),
        ]))
    }

    /// Mistral takes nine letters and digits only. A call and its result get the same id, whoever made it.
    fn call_id<'a>(&self, id: &'a str) -> Cow<'a, str> {
        let fits = id.len() == 9 && id.bytes().all(|b| b.is_ascii_alphanumeric());
        if self.provider != ProviderId::Mistral || fits {
            return Cow::Borrowed(id);
        }
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for b in id.bytes() {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        let mut short = String::with_capacity(9);
        for _ in 0..9 {
            let digit = u32::try_from(hash % 36).unwrap_or(0);
            short.extend(char::from_digit(digit, 36));
            hash /= 36;
        }
        Cow::Owned(short)
    }
}

/// The status of an error that came with a good one.
fn error_in(value: &Value) -> Option<ChatError> {
    let error = value.get("error").filter(|e| !e.is_null())?;
    let code = error.get("code").and_then(Value::as_u64);
    let code = code.and_then(|c| u16::try_from(c).ok());
    let code = code.filter(|c| (400..600).contains(c));
    Some(ChatError::Provider(code.unwrap_or(502)))
}

pub(super) fn parse(
    preset: &Preset,
    ask: &Ask<'_>,
    mut answer: Value,
) -> Result<Answer, ChatError> {
    if let Some(error) = error_in(&answer) {
        return Err(error);
    }
    let choice = answer
        .pointer_mut("/choices/0")
        .ok_or(ChatError::BadResponse)?;
    let mut choice = choice.take();
    if let Some(error) = error_in(&choice) {
        return Err(error);
    }
    let mut message = choice
        .get_mut("message")
        .filter(|m| m.is_object())
        .ok_or(ChatError::BadResponse)?
        .take();
    let refused = take_text(&mut message, "refusal").is_some();
    let stop = match choice.get("finish_reason").and_then(Value::as_str) {
        _ if refused => ChatStop::Refusal,
        // Some leave the reason out of a complete answer.
        Some("stop") | None => ChatStop::EndTurn,
        Some("tool_calls" | "function_call") => ChatStop::ToolUse,
        Some("length" | "model_length") => ChatStop::MaxTokens,
        Some("content_filter") => ChatStop::Refusal,
        Some("error") => return Err(ChatError::Provider(502)),
        Some(other) => ChatStop::Other(short(other)),
    };
    Ok(Answer {
        parts: parts(preset, ask, &mut message),
        stop,
        usage: usage(&answer),
        served_model: take_text(&mut answer, "model"),
    })
}

fn parts(preset: &Preset, ask: &Ask<'_>, message: &mut Value) -> Vec<ContentPart> {
    let mut parts = Vec::new();
    let state = preset.state.and_then(|field| message.get_mut(field));
    if let Some(data) = state.map(Value::take)
        && !matches!(&data, Value::Null)
        && data != json!("")
        && data != json!([])
    {
        parts.push(ContentPart::ProviderState(ProviderState {
            provider: preset.provider.as_str().to_owned(),
            data,
        }));
    }
    let text = match message.get_mut("content").map(Value::take) {
        Some(Value::String(s)) => s,
        Some(Value::Array(list)) => joined(list),
        _ => String::new(),
    };
    if !text.is_empty() {
        parts.push(ContentPart::Text(text));
    }
    let calls = take_list(message, "tool_calls").into_iter().enumerate();
    parts.extend(
        calls.filter_map(|(n, call)| Some(ContentPart::ToolCall(read_call(ask, n, call)?))),
    );
    parts
}

fn read_call(ask: &Ask<'_>, n: usize, mut call: Value) -> Option<ToolCall> {
    let id = take_text(&mut call, "id").unwrap_or_else(|| format!("call_{}", ask.place(n)));
    let function = call.get_mut("function")?;
    let name = take_text(function, "name")?;
    let arguments = function.get_mut("arguments").map(Value::take);
    Some(tool_call(id, name, arguments.unwrap_or_default()))
}

fn usage(answer: &Value) -> ChatUsage {
    let get = |pointer| count(answer, pointer);
    let input = get("/usage/prompt_tokens").unwrap_or(0);
    let mut output = get("/usage/completion_tokens").unwrap_or(0);
    let reasoning = get("/usage/completion_tokens_details/reasoning_tokens");
    // Some count the reasoning beside the answer and not in it; the sum tells.
    let apart = reasoning.map(|r| output.saturating_add(r));
    if let (Some(all), Some(total)) = (apart, get("/usage/total_tokens"))
        && total == input.saturating_add(all)
    {
        output = all;
    }
    let mut usage = ChatUsage::new(input, output);
    usage.reasoning_tokens = reasoning;
    usage.cached_input_tokens = get("/usage/prompt_tokens_details/cached_tokens")
        .or_else(|| get("/usage/prompt_cache_hit_tokens"))
        .or_else(|| get("/usage/cached_tokens"));
    usage.cost_micro_usd = cost(answer);
    usage
}

fn cost(answer: &Value) -> Option<u64> {
    let dollars = |pointer| scaled_up_json(answer.pointer(pointer)?, 6);
    if let Some(ticks) = answer.pointer("/usage/cost_in_usd_ticks") {
        // xAI counts in ten billionths of a dollar.
        return scaled_up(&ticks.as_u64()?.to_string(), -4);
    }
    let cost = dollars("/usage/cost")?;
    if answer.pointer("/usage/is_byok") != Some(&Value::Bool(true)) {
        return Some(cost);
    }
    // With the tenant's own key at the gateway that is the fee only, and the provider sends a bill of its own.
    let upstream = dollars("/usage/cost_details/upstream_inference_cost")?;
    Some(cost.saturating_add(upstream))
}
