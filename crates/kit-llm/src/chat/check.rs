//! What is refused before anything is sent, and taking contact details out.

use std::{borrow::Cow, collections::HashSet, io};

use ports::llm_chat::{
    ChatError, ChatMessage, ChatRequest, ChatRole, ContentPart, MediaSource, OutputFormat,
    ToolChoice, ToolSpec,
};
use serde_json::{Map, Number, Value};

use super::anthropic;
use crate::core::{NUMBER_MARK, redact_contact_details};

/// Largest file in a request.
pub const MAX_PART_BYTES: usize = 20 << 20;
/// Largest sum of all files in a request.
pub const MAX_MEDIA_BYTES: usize = 40 << 20;
/// Largest sum of all text in a request, with the tools, their inputs and the state of providers as JSON.
pub const MAX_TEXT_BYTES: usize = 4 << 20;
/// Most fallbacks of one call.
const MAX_FALLBACKS: usize = 8;
/// Least of what counts as a long number, as in text: nine digits.
const LONG_NUMBER: u64 = 100_000_000;
/// The pictures that every provider reads.
const IMAGES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

const fn bad<T>(why: &'static str) -> Result<T, ChatError> {
    Err(ChatError::InvalidRequest(why))
}

/// Checks a request and says how many bytes of text and files it has.
pub(super) fn check(request: &ChatRequest) -> Result<Size, ChatError> {
    if request.max_tokens == 0 {
        return bad("max_tokens is zero");
    }
    if request.model.fallbacks.len() > MAX_FALLBACKS {
        return bad("too many fallbacks");
    }
    if request
        .temperature
        .is_some_and(|t| !(0.0..=2.0).contains(&t))
    {
        return bad("temperature");
    }
    check_tools(request)?;
    check_order(&request.messages)?;
    let mut size = Size {
        text: request.system.len(),
        media: 0,
    };
    size.text += request.tools.iter().map(tool_bytes).sum::<usize>();
    size.text += match &request.output {
        OutputFormat::Text => 0,
        OutputFormat::JsonSchema { schema, .. } => json_bytes(schema),
        OutputFormat::ForcedTool(tool) => tool_bytes(tool),
    };
    for message in &request.messages {
        if message.parts.is_empty() {
            return bad("a message without parts");
        }
        for part in &message.parts {
            check_part(message.role, part, &mut size)?;
        }
    }
    if size.text > MAX_TEXT_BYTES {
        return bad("text too large");
    }
    if size.media > MAX_MEDIA_BYTES {
        return bad("files too large");
    }
    Ok(size)
}

/// How much a request sends, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Size {
    pub(super) text: usize,
    pub(super) media: usize,
}

fn tool_bytes(tool: &ToolSpec) -> usize {
    tool.name.len() + tool.description.len() + json_bytes(&tool.input_schema)
}

/// How long a value is as JSON.
fn json_bytes(value: &Value) -> usize {
    struct Count(usize);
    impl io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    // Neither the counter nor a value can fail.
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

fn is_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn check_tools(request: &ChatRequest) -> Result<(), ChatError> {
    let tools = &request.tools;
    let mut names = HashSet::new();
    for tool in tools {
        check_tool(tool)?;
        if !names.insert(tool.name.as_str()) {
            return bad("two tools of one name");
        }
    }
    match &request.tool_choice {
        ToolChoice::Auto | ToolChoice::None => {}
        ToolChoice::Required if tools.is_empty() => return bad("no tools to choose from"),
        ToolChoice::Required => {}
        ToolChoice::Named(name) if names.contains(name.as_str()) => {}
        ToolChoice::Named(_) => return bad("the chosen tool is not there"),
    }
    let forces = matches!(
        request.tool_choice,
        ToolChoice::Required | ToolChoice::Named(_)
    );
    match &request.output {
        OutputFormat::Text => Ok(()),
        _ if forces => bad("a forced tool and a structured answer"),
        OutputFormat::JsonSchema { name, schema } if is_name(name) && schema.is_object() => Ok(()),
        OutputFormat::JsonSchema { .. } => bad("the schema or its name"),
        OutputFormat::ForcedTool(tool) if names.contains(tool.name.as_str()) => {
            bad("two tools of one name")
        }
        OutputFormat::ForcedTool(tool) => check_tool(tool),
    }
}

fn check_tool(tool: &ToolSpec) -> Result<(), ChatError> {
    if !is_name(&tool.name) {
        return bad("the name of a tool");
    }
    if !tool.input_schema.is_object() {
        return bad("the schema of a tool");
    }
    Ok(())
}

/// From the user to the user or a tool, and every call of a tool answered in the next message.
fn check_order(messages: &[ChatMessage]) -> Result<(), ChatError> {
    if messages.first().map(|m| m.role) != Some(ChatRole::User) {
        return bad("the first message must be from the user");
    }
    if messages.last().map(|m| m.role) == Some(ChatRole::Assistant) {
        return bad("the last message must not be from the model");
    }
    let mut open: HashSet<&str> = HashSet::new();
    for message in messages {
        if message.role == ChatRole::Tool {
            for part in &message.parts {
                let ContentPart::ToolResult(result) = part else {
                    continue;
                };
                if !open.remove(result.call_id.as_str()) {
                    return bad("a tool result without its call");
                }
            }
        }
        if !open.is_empty() {
            return bad("a tool call without its result");
        }
        if message.role == ChatRole::Assistant {
            for part in &message.parts {
                if let ContentPart::ToolCall(call) = part
                    && !open.insert(&call.id)
                {
                    return bad("two tool calls of one id");
                }
            }
        }
    }
    Ok(())
}

fn check_part(role: ChatRole, part: &ContentPart, size: &mut Size) -> Result<(), ChatError> {
    let source = match (role, part) {
        (ChatRole::User | ChatRole::Assistant, ContentPart::Text(text)) => {
            size.text += text.len();
            return Ok(());
        }
        (ChatRole::Tool, ContentPart::ToolResult(result)) => {
            size.text += result.text.len();
            return Ok(());
        }
        (ChatRole::Assistant, ContentPart::ToolCall(call)) => {
            size.text += json_bytes(&call.input);
            return Ok(());
        }
        (ChatRole::Assistant, ContentPart::ProviderState(state)) => {
            size.text += json_bytes(&state.data);
            return Ok(());
        }
        (ChatRole::User, ContentPart::Image { mime, source }) => {
            if !IMAGES.contains(&mime.as_str()) {
                return bad("the type of a picture");
            }
            source
        }
        (ChatRole::User, ContentPart::Audio { mime, source }) => {
            if !mime.starts_with("audio/") {
                return bad("the type of a recording");
            }
            source
        }
        (ChatRole::User, ContentPart::Pdf { name, source }) => {
            size.text += name.as_ref().map_or(0, String::len);
            source
        }
        _ => return bad("a part that does not belong to the role"),
    };
    match source {
        MediaSource::Bytes(bytes) if bytes.is_empty() => bad("an empty file"),
        MediaSource::Bytes(bytes) if bytes.len() > MAX_PART_BYTES => bad("file too large"),
        MediaSource::Bytes(bytes) => {
            size.media += bytes.len();
            Ok(())
        }
        MediaSource::Url(url) if url.starts_with("https://") => {
            size.text += url.len();
            Ok(())
        }
        MediaSource::Url(_) => bad("the address of a file"),
    }
}

/// Says whether something was taken out.
fn clean(text: &mut String) -> bool {
    let Cow::Owned(redacted) = redact_contact_details(text) else {
        return false;
    };
    *text = redacted;
    true
}

/// The same for all texts, names of fields and whole numbers of a value.
fn clean_json(value: &mut Value) -> bool {
    match value {
        Value::String(text) => clean(text),
        Value::Number(number) if is_long(number) => {
            *value = Value::String(NUMBER_MARK.to_owned());
            true
        }
        Value::Array(list) => list.iter_mut().fold(false, |did, v| clean_json(v) | did),
        Value::Object(fields) => {
            let did = fields
                .values_mut()
                .fold(false, |did, v| clean_json(v) | did);
            clean_names(fields) | did
        }
        _ => false,
    }
}

fn is_long(number: &Number) -> bool {
    let size = number.as_u64().or(number.as_i64().map(i64::unsigned_abs));
    size.is_some_and(|n| n >= LONG_NUMBER)
}

fn clean_names(fields: &mut Map<String, Value>) -> bool {
    let harmless = |name: &String| matches!(redact_contact_details(name), Cow::Borrowed(_));
    if fields.keys().all(harmless) {
        return false;
    }
    let old = std::mem::take(fields);
    for (n, (mut name, value)) in old.into_iter().enumerate() {
        // The place keeps two of them apart.
        if clean(&mut name) {
            name = format!("{name} {n}");
        }
        fields.insert(name, value);
    }
    true
}

/// Takes contact details out of the instructions, the text, the calls and results of tools, their descriptions and
/// the names of files. Schemas stay, as they can hold patterns and addresses that mean something. So does the state
/// of a provider, which is signed or opaque.
pub(super) fn withhold(request: &mut ChatRequest) {
    clean(&mut request.system);
    for tool in &mut request.tools {
        clean(&mut tool.description);
    }
    if let OutputFormat::ForcedTool(tool) = &mut request.output {
        clean(&mut tool.description);
    }
    for message in &mut request.messages {
        let mut changed = false;
        message.parts.retain_mut(|part| {
            changed |= match part {
                ContentPart::Text(text) => clean(text),
                ContentPart::ToolCall(call) => clean_json(&mut call.input),
                ContentPart::ToolResult(result) => clean(&mut result.text),
                ContentPart::Pdf {
                    name: Some(name), ..
                } => clean(name),
                // Its reasoning is signed together with what the model wrote before it, and refused after a change.
                // Later answers were made without it, so theirs stays good.
                ContentPart::ProviderState(state) if changed => {
                    return state.provider != anthropic::PROVIDER;
                }
                _ => false,
            };
            true
        });
    }
}
