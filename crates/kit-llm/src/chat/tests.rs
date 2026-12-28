//! What each provider is sent and how its answers are read.

use std::sync::Arc;

use ports::llm_chat::{
    CallMeta, Capability, ChatError, ChatMessage, ChatRequest, ChatStop, ContentPart, MediaSource,
    OutputFormat, ProviderState, ToolCall, ToolChoice, ToolResult, ToolSpec,
};
use serde_json::{Value, json};

use super::{
    provider,
    wire::{Answer, Ask, Shape},
};
use crate::core::ProviderId;

mod checks;
mod openai;

fn ask(messages: Vec<ChatMessage>) -> ChatRequest {
    let mut request = ChatRequest::new("a/b", CallMeta::app("test"), messages, 100);
    request.system = "Be brief.".into();
    request.temperature = Some(0.5);
    request
}

fn tool(name: &str) -> ToolSpec {
    ToolSpec::new(name, "Looks it up.", json!({"type": "object"}))
}

fn schema() -> OutputFormat {
    OutputFormat::JsonSchema {
        name: "reply".into(),
        schema: json!({"type": "object", "properties": {"ok": {"type": "boolean"}}}),
    }
}

fn bytes() -> MediaSource {
    MediaSource::Bytes(Arc::from(*b"abc"))
}

fn call(id: &str) -> ContentPart {
    call_with(id, json!({"q": 1}))
}

fn call_with(id: &str, input: Value) -> ContentPart {
    ContentPart::ToolCall(ToolCall {
        id: id.into(),
        name: "find".into(),
        input,
    })
}

fn result(id: &str, is_error: bool) -> ToolResult {
    ToolResult {
        call_id: id.into(),
        name: "find".into(),
        text: "none".into(),
        is_error,
    }
}

fn state(provider: &str, data: Value) -> ContentPart {
    let provider = provider.into();
    ContentPart::ProviderState(ProviderState { provider, data })
}

fn with_ask<T>(provider: ProviderId, request: &ChatRequest, f: impl FnOnce(&Ask<'_>) -> T) -> T {
    let shape = Shape::of(request, provider::structure(provider)).unwrap();
    let instead = [];
    f(&Ask {
        request,
        model: "m",
        instead: &instead,
        shape,
    })
}

fn sent(provider: ProviderId, request: &ChatRequest) -> Result<Value, ChatError> {
    with_ask(provider, request, |ask| {
        provider::build(provider, ask).map(|(_, body)| body)
    })
}

fn read(provider: ProviderId, answer: Value) -> Result<Answer, ChatError> {
    let request = ask(vec![ChatMessage::user("hi")]);
    with_ask(provider, &request, |ask| {
        provider::parse(provider, ask, answer)
    })
}

/// The text of every provider's answer format, with one call of a tool.
fn answer_with_call(provider: ProviderId, arguments: &str) -> Value {
    let parsed: Value = serde_json::from_str(arguments).unwrap_or(json!(arguments));
    match provider {
        ProviderId::Anthropic => json!({
            "model": "m", "stop_reason": "tool_use",
            "content": [{"type": "text", "text": "Wait"},
                {"type": "tool_use", "id": "c1", "name": "find", "input": parsed}],
            "usage": {"input_tokens": 7, "output_tokens": 3},
        }),
        ProviderId::Google => json!({
            "modelVersion": "m",
            "candidates": [{"finishReason": "STOP", "content": {"parts": [{"text": "Wait"},
                {"functionCall": {"id": "c1", "name": "find", "args": parsed}}]}}],
            "usageMetadata": {"promptTokenCount": 7, "candidatesTokenCount": 3},
        }),
        ProviderId::Cohere => json!({
            "finish_reason": "TOOL_CALL",
            "message": {"content": [{"type": "text", "text": "Wait"}],
                "tool_calls": [{"id": "c1", "function": {"name": "find", "arguments": arguments}}]},
            "usage": {"tokens": {"input_tokens": 7, "output_tokens": 3}},
        }),
        _ => json!({
            "model": "m",
            "choices": [{"finish_reason": "tool_calls", "message": {"content": "Wait",
                "tool_calls": [{"id": "c1", "function": {"name": "find", "arguments": arguments}}]}}],
            "usage": {"prompt_tokens": 7, "completion_tokens": 3},
        }),
    }
}

#[test]
fn every_provider_gives_text_and_calls() {
    for &provider in ProviderId::ALL {
        let answer = read(provider, answer_with_call(provider, r#"{"q":1}"#)).unwrap();
        let want = [ContentPart::Text("Wait".into()), call("c1")];
        assert_eq!(answer.parts, want, "{provider}");
        assert_eq!(answer.stop, ChatStop::ToolUse, "{provider}");
        assert_eq!(
            (answer.usage.input_tokens, answer.usage.output_tokens),
            (7, 3)
        );
        for nonsense in [json!({}), json!([]), json!(null), json!({"choices": []})] {
            let read = read(provider, nonsense);
            assert_eq!(read.err(), Some(ChatError::BadResponse), "{provider}");
        }
    }
}

#[test]
fn broken_arguments_are_told_and_missing_ones_are_empty() {
    for provider in [ProviderId::OpenAi, ProviderId::Mistral, ProviderId::Cohere] {
        let answer = read(provider, answer_with_call(provider, "{\"q\":")).unwrap();
        assert_eq!(answer.stop, ChatStop::InvalidToolInput, "{provider}");
        let answer = read(provider, answer_with_call(provider, "")).unwrap();
        assert_eq!(answer.stop, ChatStop::ToolUse, "{provider}");
        let ContentPart::ToolCall(call) = &answer.parts[1] else {
            panic!("no call");
        };
        assert_eq!(call.input, json!({}));
    }
}

#[test]
fn a_schema_next_to_tools_is_refused_where_it_cannot_be_kept() {
    let mut request = ask(vec![ChatMessage::user("hi")]);
    request.tools = vec![tool("find")];
    request.output = schema();
    for &provider in ProviderId::ALL {
        let shape = Shape::of(&request, provider::structure(provider));
        let refused = matches!(
            shape,
            Err(ChatError::Unsupported(Capability::ToolsWithSchema))
        );
        let want = matches!(
            provider,
            ProviderId::DeepSeek | ProviderId::Groq | ProviderId::Google | ProviderId::Cohere
        );
        assert_eq!(refused, want, "{provider}");
    }
}

#[test]
fn files_go_only_where_they_are_read() {
    let url = || MediaSource::Url("https://example.com/f".into());
    let image = |source| ContentPart::Image {
        mime: "image/png".into(),
        source,
    };
    let pdf = |source| ContentPart::Pdf { name: None, source };
    let audio = |mime: &str, source| ContentPart::Audio {
        mime: mime.into(),
        source,
    };
    let refused = |provider, part| {
        let request = ask(vec![ChatMessage::user_parts(vec![part])]);
        match sent(provider, &request) {
            Ok(_) => None,
            Err(ChatError::Unsupported(what)) => Some(what),
            Err(e) => panic!("{e}"),
        }
    };
    use Capability::{Audio, MediaUrl, Pdf};
    // provider, an image by address, PDF, PDF by address, WAV, FLAC, WAV by address
    let table = [
        (
            ProviderId::OpenRouter,
            None,
            None,
            None,
            None,
            None,
            Some(MediaUrl),
        ),
        (
            ProviderId::Anthropic,
            None,
            None,
            None,
            Some(Audio),
            Some(Audio),
            Some(Audio),
        ),
        (
            ProviderId::OpenAi,
            None,
            None,
            Some(MediaUrl),
            None,
            Some(Audio),
            Some(MediaUrl),
        ),
        (
            ProviderId::Google,
            Some(MediaUrl),
            None,
            Some(MediaUrl),
            None,
            None,
            Some(MediaUrl),
        ),
        (ProviderId::Mistral, None, None, None, None, None, None),
        (
            ProviderId::Xai,
            None,
            Some(Pdf),
            Some(Pdf),
            Some(Audio),
            Some(Audio),
            Some(Audio),
        ),
        (
            ProviderId::DeepSeek,
            None,
            None,
            Some(MediaUrl),
            Some(Audio),
            Some(Audio),
            Some(Audio),
        ),
        (
            ProviderId::Groq,
            None,
            Some(Pdf),
            Some(Pdf),
            Some(Audio),
            Some(Audio),
            Some(Audio),
        ),
        (
            ProviderId::TogetherAi,
            None,
            Some(Pdf),
            Some(Pdf),
            None,
            Some(Audio),
            Some(MediaUrl),
        ),
        (
            ProviderId::Fireworks,
            None,
            Some(Pdf),
            Some(Pdf),
            Some(Audio),
            Some(Audio),
            Some(Audio),
        ),
        (
            ProviderId::Cohere,
            None,
            Some(Pdf),
            Some(Pdf),
            Some(Audio),
            Some(Audio),
            Some(Audio),
        ),
    ];
    assert_eq!(table.len(), ProviderId::ALL.len());
    for (provider, image_url, pdf_bytes, pdf_url, wav, flac, wav_url) in table {
        assert_eq!(refused(provider, image(bytes())), None, "{provider}");
        assert_eq!(refused(provider, image(url())), image_url, "{provider}");
        assert_eq!(refused(provider, pdf(bytes())), pdf_bytes, "{provider}");
        assert_eq!(refused(provider, pdf(url())), pdf_url, "{provider}");
        assert_eq!(
            refused(provider, audio("audio/wav", bytes())),
            wav,
            "{provider}"
        );
        assert_eq!(
            refused(provider, audio("audio/flac", bytes())),
            flac,
            "{provider}"
        );
        assert_eq!(
            refused(provider, audio("audio/wav", url())),
            wav_url,
            "{provider}"
        );
    }
}

#[test]
fn mistral_gets_ids_of_nine_characters_and_its_own_parts() {
    let request = ask(vec![
        ChatMessage::user_parts(vec![
            ContentPart::Image {
                mime: "image/png".into(),
                source: bytes(),
            },
            ContentPart::Pdf {
                name: None,
                source: bytes(),
            },
        ]),
        ChatMessage::assistant(vec![call("toolu_long_id"), call("abcDEF123")]),
        ChatMessage::tool_results(vec![
            result("toolu_long_id", false),
            result("abcDEF123", false),
        ]),
    ]);
    let body = sent(ProviderId::Mistral, &request).unwrap();
    let messages = &body["messages"];
    let content = &messages[1]["content"];
    assert_eq!(content[0]["image_url"], "data:image/png;base64,YWJj");
    assert_eq!(content[1]["type"], "document_url");
    assert_eq!(content[1]["document_name"], "document.pdf");
    let id = messages[2]["tool_calls"][0]["id"].as_str().unwrap();
    assert!(id.len() == 9 && id.bytes().all(|b| b.is_ascii_alphanumeric()));
    assert_eq!(messages[3]["tool_call_id"], id);
    assert_eq!(messages[3]["name"], "find");
    assert_eq!(messages[2]["tool_calls"][1]["id"], "abcDEF123");
    assert_eq!(messages[4]["tool_call_id"], "abcDEF123");
}

#[test]
fn reasoning_goes_back_to_its_own_provider_only() {
    for (provider, field, data) in [
        (ProviderId::DeepSeek, "reasoning_content", json!("because")),
        (
            ProviderId::OpenRouter,
            "reasoning_details",
            json!([{"type": "reasoning.text"}]),
        ),
    ] {
        let mut answer = answer_with_call(provider, "{}");
        answer["choices"][0]["message"][field] = data.clone();
        let parts = read(provider, answer).unwrap().parts;
        assert_eq!(parts[0], state(provider.as_str(), data.clone()));
        let request = ask(vec![
            ChatMessage::user("hi"),
            ChatMessage::assistant(parts),
            ChatMessage::tool_results(vec![result("c1", false)]),
        ]);
        let body = sent(provider, &request).unwrap();
        assert_eq!(body["messages"][2][field], data);
        let other = sent(ProviderId::OpenAi, &request).unwrap();
        assert!(other["messages"][2].get(field).is_none());
    }
}

#[test]
fn anthropic_format() {
    let thinking = json!({"type": "thinking", "thinking": "", "signature": "s"});
    let mut request = ask(vec![
        ChatMessage::user_parts(vec![
            ContentPart::Text(" \n".into()),
            ContentPart::Image {
                mime: "image/png".into(),
                source: MediaSource::Url("https://example.com/i".into()),
            },
            ContentPart::Pdf {
                name: Some("a.pdf".into()),
                source: bytes(),
            },
        ]),
        ChatMessage::assistant(vec![
            state("anthropic", thinking.clone()),
            state("google", json!("x")),
            call("call.1"),
        ]),
        ChatMessage::tool_results(vec![result("call.1", true)]),
    ]);
    request.tools = vec![tool("find")];
    request.tool_choice = ToolChoice::Required;
    assert_eq!(
        sent(ProviderId::Anthropic, &request).unwrap(),
        json!({
            "model": "m",
            "max_tokens": 100,
            "system": "Be brief.",
            "messages": [
                {"role": "user", "content": [
                    {"type": "image", "source": {"type": "url", "url": "https://example.com/i"}},
                    {"type": "document", "title": "a.pdf", "source": {
                        "type": "base64", "media_type": "application/pdf", "data": "YWJj",
                    }},
                ]},
                {"role": "assistant", "content": [
                    thinking,
                    {"type": "tool_use", "id": "call_1", "name": "find", "input": {"q": 1}},
                ]},
                {"role": "user", "content": [{
                    "type": "tool_result", "tool_use_id": "call_1", "content": "none", "is_error": true,
                }]},
            ],
            "tools": [{"name": "find", "description": "Looks it up.", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "any"},
        })
    );
}

#[test]
fn anthropic_gets_a_schema_for_a_forced_tool() {
    let mut request = ask(vec![ChatMessage::user("hi")]);
    request.output = OutputFormat::ForcedTool(tool("reply"));
    let body = sent(ProviderId::Anthropic, &request).unwrap();
    let format = json!({"type": "json_schema", "schema": {"type": "object"}});
    assert_eq!(body["output_config"]["format"], format);
    assert!(body.get("tools").is_none());
    request.tools = vec![tool("find")];
    let body = sent(ProviderId::Anthropic, &request).unwrap();
    assert_eq!(body["tool_choice"]["type"], "none");
}

#[test]
fn anthropic_answers() {
    let answer = read(
        ProviderId::Anthropic,
        json!({
            "model": "m", "stop_reason": "model_context_window_exceeded",
            "content": [
                {"type": "thinking", "thinking": "t", "signature": "s"},
                {"type": "text", "text": "x"},
                {"type": "later_kind", "data": 1},
            ],
            "usage": {"input_tokens": 1, "cache_creation_input_tokens": 2,
                "cache_read_input_tokens": 4, "output_tokens": 8,
                "output_tokens_details": {"thinking_tokens": 5}},
        }),
    )
    .unwrap();
    assert_eq!(answer.stop, ChatStop::MaxTokens);
    assert_eq!(
        (answer.usage.input_tokens, answer.usage.cached_input_tokens),
        (7, Some(4))
    );
    assert_eq!(answer.usage.reasoning_tokens, Some(5));
    let thinking = json!({"type": "thinking", "thinking": "t", "signature": "s"});
    assert_eq!(answer.parts[0], state("anthropic", thinking));
    assert_eq!(
        answer.parts[2],
        state("anthropic", json!({"type": "later_kind", "data": 1}))
    );
    let refusal = json!({"stop_reason": "refusal", "content": []});
    let refusal = read(ProviderId::Anthropic, refusal).unwrap();
    assert_eq!(refusal.stop, ChatStop::Refusal);
}

#[test]
fn google_format() {
    let mut request = ask(vec![
        ChatMessage::user("a"),
        ChatMessage::assistant(vec![
            state("google", json!("s1")),
            call("gen-1-0"),
            call("c2"),
            state("google", json!("s2")),
        ]),
        ChatMessage::tool_results(vec![result("gen-1-0", false), result("c2", true)]),
        ChatMessage::user_parts(vec![ContentPart::Audio {
            mime: "audio/wav".into(),
            source: bytes(),
        }]),
    ]);
    request.tools = vec![tool("find")];
    request.tool_choice = ToolChoice::Named("find".into());
    assert_eq!(
        sent(ProviderId::Google, &request).unwrap(),
        json!({
            "systemInstruction": {"parts": [{"text": "Be brief."}]},
            "contents": [
                {"role": "user", "parts": [{"text": "a"}]},
                {"role": "model", "parts": [
                    {"functionCall": {"name": "find", "args": {"q": 1}}, "thoughtSignature": "s1"},
                    {"functionCall": {"id": "c2", "name": "find", "args": {"q": 1}}},
                    {"text": "", "thoughtSignature": "s2"},
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "find", "response": {"result": "none"}}},
                    {"functionResponse": {"id": "c2", "name": "find", "response": {"error": "none"}}},
                    {"inlineData": {"mimeType": "audio/wav", "data": "YWJj"}},
                ]},
            ],
            "generationConfig": {"maxOutputTokens": 100, "temperature": 0.5},
            "tools": [{"functionDeclarations": [{
                "name": "find", "description": "Looks it up.",
                "parametersJsonSchema": {"type": "object"},
            }]}],
            "toolConfig": {"functionCallingConfig": {
                "mode": "ANY", "allowedFunctionNames": ["find"],
            }},
        })
    );
    let mut request = ask(vec![ChatMessage::user("a")]);
    request.output = schema();
    let body = sent(ProviderId::Google, &request).unwrap();
    let config = &body["generationConfig"];
    assert_eq!(config["responseMimeType"], "application/json");
    assert_eq!(config["responseJsonSchema"]["type"], "object");
}

#[test]
fn google_answers() {
    let answer = read(
        ProviderId::Google,
        json!({
            "candidates": [{"finishReason": "STOP", "content": {"parts": [
                {"text": "hidden", "thought": true},
                {"functionCall": {"name": "find", "args": {"q": 1}}, "thoughtSignature": "s"},
                {"functionCall": {"name": "find"}},
            ]}}],
            "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 2,
                "thoughtsTokenCount": 3, "cachedContentTokenCount": 1},
        }),
    )
    .unwrap();
    assert_eq!(answer.stop, ChatStop::ToolUse);
    assert_eq!(answer.parts.len(), 3, "{:?}", answer.parts);
    assert_eq!(answer.parts[0], state("google", json!("s")));
    let ids: Vec<_> = answer
        .parts
        .iter()
        .filter_map(|p| match p {
            ContentPart::ToolCall(call) => Some(call.id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["gen-1-1", "gen-1-2"]);
    assert_eq!(answer.usage.output_tokens, 5);
    assert_eq!(answer.usage.reasoning_tokens, Some(3));
    assert_eq!(answer.usage.cached_input_tokens, Some(1));

    let blocked = json!({"promptFeedback": {"blockReason": "SAFETY"}});
    let blocked = read(ProviderId::Google, blocked).unwrap();
    assert_eq!(blocked.stop, ChatStop::Refusal);
    let broken = json!({"candidates": [{"finishReason": "MALFORMED_FUNCTION_CALL"}]});
    let broken = read(ProviderId::Google, broken).unwrap();
    assert_eq!(broken.stop, ChatStop::InvalidToolInput);
}

#[test]
fn google_is_told_of_calls_that_others_made() {
    let mut request = ask(vec![
        ChatMessage::user("a"),
        ChatMessage::assistant(vec![
            state("anthropic", json!({"type": "thinking"})),
            call("c1"),
            call("c2"),
        ]),
        ChatMessage::tool_results(vec![result("c1", false), result("c2", false)]),
    ]);
    request.tools = vec![tool("find")];
    let signatures = |model: &str| {
        let ask = Ask {
            request: &request,
            model,
            instead: &[],
            shape: Shape::Free,
        };
        let (_, body) = provider::build(ProviderId::Google, &ask).unwrap();
        let parts = body["contents"][1]["parts"].as_array().unwrap().clone();
        let signature = |p: &Value| p.get("thoughtSignature").cloned();
        parts.iter().map(signature).collect::<Vec<_>>()
    };
    let skip = json!("skip_thought_signature_validator");
    assert_eq!(signatures("gemini-3-pro"), [Some(skip), None]);
    assert_eq!(signatures("gemini-2.5-pro"), [None, None]);
}

#[test]
fn a_call_without_an_id_gets_one_of_its_own() {
    for provider in [ProviderId::Groq, ProviderId::Cohere] {
        let id_after = |messages: Vec<ChatMessage>| {
            let body = answer_with_call(provider, "{}").to_string();
            let body = body
                .replace(r#""id":"c1","#, "")
                .replace(r#","id":"c1""#, "");
            let body = serde_json::from_str(&body).unwrap();
            let request = ask(messages);
            let answer = with_ask(provider, &request, |ask| {
                provider::parse(provider, ask, body)
            });
            match answer.unwrap().parts.pop() {
                Some(ContentPart::ToolCall(call)) => call.id,
                other => panic!("{other:?}"),
            }
        };
        let first = id_after(vec![ChatMessage::user("a")]);
        let later = id_after(vec![ChatMessage::user("a"), ChatMessage::user("b")]);
        assert_eq!((first.as_str(), later.as_str()), ("call_1-0", "call_2-0"));
    }
}

#[test]
fn the_name_of_the_model_that_answered_is_cut() {
    let mut body = answer_with_call(ProviderId::OpenAi, "{}");
    body["model"] = json!("m".repeat(5_000));
    let answer = read(ProviderId::OpenAi, body).unwrap();
    assert_eq!(answer.served_model.unwrap().len(), 200);
}

#[test]
fn cohere_format_and_answers() {
    let mut request = ask(vec![
        ChatMessage::user("a"),
        ChatMessage::assistant(vec![state("cohere", json!("plan")), call("c1")]),
        ChatMessage::tool_results(vec![result("c1", false)]),
    ]);
    request.tools = vec![tool("other"), tool("find")];
    request.tool_choice = ToolChoice::Named("find".into());
    let body = sent(ProviderId::Cohere, &request).unwrap();
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(body["tools"][0]["function"]["name"], "find");
    assert_eq!(body["tool_choice"], "REQUIRED");
    assert_eq!(body["messages"][2]["tool_plan"], "plan");
    assert!(body["messages"][2].get("content").is_none());
    assert_eq!(body["messages"][3]["tool_call_id"], "c1");

    let mut request = ask(vec![ChatMessage::user("a")]);
    request.output = schema();
    let body = sent(ProviderId::Cohere, &request).unwrap();
    assert_eq!(body["response_format"]["type"], "json_object");

    let mut answer = answer_with_call(ProviderId::Cohere, "{}");
    answer["message"]["tool_plan"] = json!("plan");
    let parts = read(ProviderId::Cohere, answer).unwrap().parts;
    assert_eq!(parts[0], state("cohere", json!("plan")));
    for (reason, status) in [("ERROR", 502), ("TIMEOUT", 504)] {
        let read = read(ProviderId::Cohere, json!({"finish_reason": reason}));
        assert_eq!(read.err(), Some(ChatError::Provider(status)));
    }
}

#[test]
fn structured_values_leave_the_answer() {
    let mut request = ask(vec![ChatMessage::user("hi")]);
    request.output = OutputFormat::ForcedTool(tool("find"));
    let shape = Shape::of(&request, provider::structure(ProviderId::Groq)).unwrap();
    let mut answer = read(
        ProviderId::Groq,
        answer_with_call(ProviderId::Groq, r#"{"q":1}"#),
    )
    .unwrap();
    assert_eq!(answer.structured(shape), Some(json!({"q": 1})));
    assert_eq!(answer.parts, [ContentPart::Text("Wait".into())]);
    assert_eq!(answer.stop, ChatStop::EndTurn);

    // Broken input is no value, and the end still tells why.
    let mut answer = read(ProviderId::Groq, answer_with_call(ProviderId::Groq, "{")).unwrap();
    assert_eq!(answer.structured(shape), None);
    assert_eq!(answer.stop, ChatStop::InvalidToolInput);

    request.output = schema();
    let shape = Shape::of(&request, provider::structure(ProviderId::OpenAi)).unwrap();
    for (text, want) in [
        (r#"{"ok":true}"#, Some(json!({"ok": true}))),
        ("```json\n{\"ok\":true}\n```", Some(json!({"ok": true}))),
        ("```\n[1]\n```", Some(json!([1]))),
        ("Sure!", None),
        ("", None),
    ] {
        let body = json!({"choices": [{"message": {"content": text}, "finish_reason": "stop"}]});
        let mut answer = read(ProviderId::OpenAi, body).unwrap();
        assert_eq!(answer.structured(shape), want, "{text}");
    }
}
