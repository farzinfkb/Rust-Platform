//! What each provider is sent and how its answers are read.

use std::sync::Arc;

use ports::llm_chat::{
    CallMeta, Capability, ChatError, ChatMessage, ChatRequest, ChatStop, ContentPart, MediaSource,
    OutputFormat, ProviderState, ToolCall, ToolChoice, ToolResult, ToolSpec,
};
use serde_json::{Value, json};

use super::{
    check::{MAX_MEDIA_BYTES, MAX_PART_BYTES, MAX_TEXT_BYTES, check, withhold},
    provider,
    wire::{Answer, Ask, Shape},
};
use crate::core::ProviderId;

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
fn openai_format() {
    let mut request = ask(vec![
        ChatMessage::user_parts(vec![
            ContentPart::Text("Look".into()),
            ContentPart::Image {
                mime: "image/png".into(),
                source: bytes(),
            },
            ContentPart::Pdf {
                name: Some("a.pdf".into()),
                source: bytes(),
            },
            ContentPart::Audio {
                mime: "audio/mpeg".into(),
                source: bytes(),
            },
        ]),
        ChatMessage::assistant(vec![state("deepseek", json!("x")), call("c1")]),
        ChatMessage::tool_results(vec![result("c1", true)]),
    ]);
    request.tools = vec![tool("find")];
    request.tool_choice = ToolChoice::Named("find".into());
    assert_eq!(
        sent(ProviderId::OpenAi, &request).unwrap(),
        json!({
            "model": "m",
            "max_completion_tokens": 100,
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": [
                    {"type": "text", "text": "Look"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,YWJj"}},
                    {"type": "file", "file": {
                        "filename": "a.pdf", "file_data": "data:application/pdf;base64,YWJj",
                    }},
                    {"type": "input_audio", "input_audio": {"data": "YWJj", "format": "mp3"}},
                ]},
                {"role": "assistant", "content": null, "tool_calls": [{
                    "id": "c1", "type": "function",
                    "function": {"name": "find", "arguments": "{\"q\":1}"},
                }]},
                {"role": "tool", "tool_call_id": "c1", "content": "Error: none"},
            ],
            "tools": [{"type": "function", "function": {
                "name": "find", "description": "Looks it up.", "parameters": {"type": "object"},
            }}],
            "tool_choice": {"type": "function", "function": {"name": "find"}},
        })
    );
}

#[test]
fn openai_format_with_a_schema() {
    let mut request = ask(vec![ChatMessage::user("hi")]);
    request.output = schema();
    for provider in [
        ProviderId::OpenAi,
        ProviderId::Xai,
        ProviderId::Mistral,
        ProviderId::TogetherAi,
        ProviderId::Fireworks,
        ProviderId::OpenRouter,
    ] {
        let body = sent(provider, &request).unwrap();
        let format = &body["response_format"];
        assert_eq!(format["type"], "json_schema", "{provider}");
        assert_eq!(format["json_schema"]["name"], "reply");
        assert_eq!(format["json_schema"]["strict"], true);
        let gateway = provider == ProviderId::OpenRouter;
        assert_eq!(body["provider"]["require_parameters"] == true, gateway);
        assert_eq!(
            body["temperature"].is_null(),
            provider == ProviderId::OpenAi
        );
    }
    for provider in [ProviderId::DeepSeek, ProviderId::Groq] {
        let body = sent(provider, &request).unwrap();
        assert!(body["response_format"].is_null(), "{provider}");
        assert_eq!(body["tools"][0]["function"]["name"], "reply");
        assert_eq!(body["tool_choice"]["function"]["name"], "reply");
        let deepseek = provider == ProviderId::DeepSeek;
        assert_eq!(body["thinking"]["type"] == "disabled", deepseek);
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
fn openai_ends_errors_and_counts() {
    let answer = |reason: Value| json!({"choices": [{"finish_reason": reason, "message": {"content": "x"}}]});
    for (reason, want) in [
        (json!("stop"), ChatStop::EndTurn),
        (json!(null), ChatStop::EndTurn),
        (json!("length"), ChatStop::MaxTokens),
        (json!("model_length"), ChatStop::MaxTokens),
        (json!("content_filter"), ChatStop::Refusal),
        (json!("odd"), ChatStop::Other("odd".into())),
    ] {
        let read = read(ProviderId::Mistral, answer(reason)).unwrap();
        assert_eq!(read.stop, want);
    }
    let refused = json!({"choices": [{"finish_reason": "stop", "message": {"refusal": "no"}}]});
    let read_it = read(ProviderId::OpenAi, refused).unwrap();
    assert_eq!(read_it.stop, ChatStop::Refusal);

    for (body, status) in [
        (json!({"error": {"code": 429}}), 429),
        (json!({"error": {"message": "x"}}), 502),
        (json!({"error": {"code": 200}}), 502),
        (json!({"choices": [{"error": {"code": 503}}]}), 503),
        (answer(json!("error")), 502),
    ] {
        let read = read(ProviderId::OpenRouter, body);
        assert_eq!(read.err(), Some(ChatError::Provider(status)));
    }

    let usage = |provider, usage: Value| {
        let mut body = answer(json!("stop"));
        body["usage"] = usage;
        read(provider, body).unwrap().usage
    };
    let gateway = usage(
        ProviderId::OpenRouter,
        json!({"prompt_tokens": 5, "completion_tokens": 9, "total_tokens": 14, "cost": 0.0000015,
            "completion_tokens_details": {"reasoning_tokens": 4},
            "prompt_tokens_details": {"cached_tokens": 2}}),
    );
    assert_eq!(gateway.output_tokens, 9);
    assert_eq!(gateway.reasoning_tokens, Some(4));
    assert_eq!(gateway.cached_input_tokens, Some(2));
    assert_eq!(gateway.cost_micro_usd, Some(2));
    let xai = usage(
        ProviderId::Xai,
        json!({"prompt_tokens": 5, "completion_tokens": 9, "total_tokens": 18,
            "cost_in_usd_ticks": 70_001, "completion_tokens_details": {"reasoning_tokens": 4}}),
    );
    assert_eq!(xai.output_tokens, 13, "counted beside the answer");
    assert_eq!(xai.cost_micro_usd, Some(8));
    for (details, want) in [
        (json!({"upstream_inference_cost": 0.002}), Some(2_100)),
        (json!({}), None),
    ] {
        let own_key = json!({"cost": 0.0001, "is_byok": true, "cost_details": details});
        let own_key = usage(ProviderId::OpenRouter, own_key);
        assert_eq!(own_key.cost_micro_usd, want, "the fee is not all of it");
    }
    let deepseek = usage(
        ProviderId::DeepSeek,
        json!({"prompt_tokens": 5, "completion_tokens": 9, "prompt_cache_hit_tokens": 3}),
    );
    assert_eq!(deepseek.cached_input_tokens, Some(3));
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

fn refusal(request: &ChatRequest) -> Option<&'static str> {
    match check(request) {
        Ok(_) => None,
        Err(ChatError::InvalidRequest(why)) => Some(why),
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn conversations_have_an_order() {
    let user = || ChatMessage::user("a");
    let calls = |ids: &[&str]| ChatMessage::assistant(ids.iter().map(|id| call(id)).collect());
    let results =
        |ids: &[&str]| ChatMessage::tool_results(ids.iter().map(|id| result(id, false)).collect());
    let text = || ChatMessage::assistant(vec![ContentPart::Text("b".into())]);
    for (messages, want) in [
        (vec![user()], None),
        (vec![user(), user()], None),
        (vec![user(), text(), user()], None),
        (vec![user(), calls(&["1", "2"]), results(&["2", "1"])], None),
        (vec![user(), calls(&["1"]), results(&["1"]), user()], None),
        (vec![], Some("the first message must be from the user")),
        (
            vec![text()],
            Some("the first message must be from the user"),
        ),
        (
            vec![user(), text()],
            Some("the last message must not be from the model"),
        ),
        (
            vec![user(), calls(&["1"]), user()],
            Some("a tool call without its result"),
        ),
        (
            vec![user(), calls(&["1", "2"]), results(&["1"])],
            Some("a tool call without its result"),
        ),
        (
            vec![user(), results(&["1"])],
            Some("a tool result without its call"),
        ),
        (
            vec![user(), calls(&["1", "1"]), results(&["1", "1"])],
            Some("two tool calls of one id"),
        ),
        (
            vec![user(), calls(&["1"]), results(&["1", "1"])],
            Some("a tool result without its call"),
        ),
        (
            vec![ChatMessage::user_parts(vec![])],
            Some("a message without parts"),
        ),
        (
            vec![ChatMessage::user_parts(vec![call("1")])],
            Some("a part that does not belong to the role"),
        ),
    ] {
        assert_eq!(refusal(&ask(messages.clone())), want, "{messages:?}");
    }
}

#[test]
fn settings_that_cannot_work_are_refused() {
    let good = || ask(vec![ChatMessage::user("a")]);
    let refused = |change: fn(&mut ChatRequest)| {
        let mut request = good();
        change(&mut request);
        refusal(&request)
    };
    assert_eq!(refusal(&good()), None);
    assert_eq!(refused(|r| r.max_tokens = 0), Some("max_tokens is zero"));
    assert_eq!(
        refused(|r| r.temperature = Some(f32::NAN)),
        Some("temperature")
    );
    assert_eq!(refused(|r| r.temperature = Some(2.1)), Some("temperature"));
    let many = refused(|r| r.model.fallbacks = vec!["a/b".into(); 9]);
    assert_eq!(many, Some("too many fallbacks"));
    let twice = refused(|r| r.tools = vec![tool("a"), tool("a")]);
    assert_eq!(twice, Some("two tools of one name"));
    let long = refused(|r| r.tools = vec![tool(&"a".repeat(65))]);
    assert_eq!(long, Some("the name of a tool"));
    let shape = refused(|r| {
        r.tools = vec![tool("a")];
        r.tools[0].input_schema = json!([]);
    });
    assert_eq!(shape, Some("the schema of a tool"));
    let none = refused(|r| r.tool_choice = ToolChoice::Required);
    assert_eq!(none, Some("no tools to choose from"));
    let absent = refused(|r| {
        r.tools = vec![tool("a")];
        r.tool_choice = ToolChoice::Named("b".into());
    });
    assert_eq!(absent, Some("the chosen tool is not there"));
    let both = refused(|r| {
        r.tools = vec![tool("a")];
        r.tool_choice = ToolChoice::Required;
        r.output = schema();
    });
    assert_eq!(both, Some("a forced tool and a structured answer"));
    let same = refused(|r| {
        r.tools = vec![tool("a")];
        r.output = OutputFormat::ForcedTool(tool("a"));
    });
    assert_eq!(same, Some("two tools of one name"));
}

#[test]
fn files_and_text_have_limits() {
    let image = |mime: &str, source| ContentPart::Image {
        mime: mime.into(),
        source,
    };
    let of = |bytes: usize| MediaSource::Bytes(vec![0; bytes].into());
    let parts = |parts| refusal(&ask(vec![ChatMessage::user_parts(parts)]));
    assert_eq!(parts(vec![image("image/png", of(MAX_PART_BYTES))]), None);
    assert_eq!(
        parts(vec![image("image/png", of(MAX_PART_BYTES + 1))]),
        Some("file too large")
    );
    let half = of(MAX_MEDIA_BYTES / 2);
    let two = || vec![image("image/png", half.clone()); 2];
    assert_eq!(parts(two()), None);
    let mut three = two();
    three.push(image("image/png", of(1)));
    assert_eq!(parts(three), Some("files too large"));
    assert_eq!(
        parts(vec![image("image/png", of(0))]),
        Some("an empty file")
    );
    assert_eq!(
        parts(vec![image("image/svg+xml", of(1))]),
        Some("the type of a picture")
    );
    let plain = MediaSource::Url("http://example.com/a.png".into());
    assert_eq!(
        parts(vec![image("image/png", plain)]),
        Some("the address of a file")
    );
    let mut request = ask(vec![ChatMessage::user("a".repeat(MAX_TEXT_BYTES))]);
    assert_eq!(refusal(&request), Some("text too large"));
    request.system.clear();
    assert_eq!(refusal(&request), None);

    // What is no text of a message counts as well.
    let big = || json!({"x": "a".repeat(MAX_TEXT_BYTES)});
    let with_state = vec![ChatMessage::assistant(vec![state("anthropic", big())])];
    let with_call = vec![ChatMessage::assistant(vec![call_with("1", big())])];
    for part in [with_state, with_call] {
        let messages = [vec![ChatMessage::user("a")], part].concat();
        assert_eq!(refusal(&ask(messages)), Some("text too large"));
    }
    let mut request = ask(vec![ChatMessage::user("a")]);
    request.tools = vec![ToolSpec::new("find", "", big())];
    assert_eq!(refusal(&request), Some("text too large"));
    request.tools.clear();
    request.output = OutputFormat::ForcedTool(ToolSpec::new("find", "", big()));
    assert_eq!(refusal(&request), Some("text too large"));
}

#[test]
fn contact_details_leave_every_text() {
    let mut request = ask(vec![
        ChatMessage::user_parts(vec![
            ContentPart::Text("mail a@example.com".into()),
            ContentPart::Pdf {
                name: Some("a@example.com.pdf".into()),
                source: bytes(),
            },
        ]),
        ChatMessage::assistant(vec![ContentPart::ToolCall(ToolCall {
            id: "c1".into(),
            name: "find".into(),
            input: json!({"to": [{"mail": "a@example.com"}], "id": 7}),
        })]),
        ChatMessage::tool_results(vec![ToolResult {
            text: "a@example.com".into(),
            ..result("c1", false)
        }]),
    ]);
    request.system = "Ask a@example.com".into();
    withhold(&mut request);
    let body = sent(ProviderId::OpenAi, &request).unwrap().to_string();
    assert!(!body.contains("example.com"), "{body}");
}

#[test]
fn contact_details_leave_the_input_and_the_description_of_tools() {
    let input = json!({
        "a@example.com": 1, "b@example.com": 2, "phone": 989_121_234_567_u64, "low": -989_121_234_567_i64,
        "count": 12_345_678, "price": 12_345_678_901.5, "list": ["www.example.com"], "note": "fine",
    });
    let mut request = ask(vec![
        ChatMessage::user("a"),
        ChatMessage::assistant(vec![call_with("1", input)]),
        ChatMessage::tool_results(vec![result("1", false)]),
    ]);
    let described = |name| {
        let schema = json!({"$schema": "https://json-schema.org/draft/2020-12/schema"});
        ToolSpec::new(name, "Ask a@example.com", schema)
    };
    request.tools = vec![described("find")];
    request.output = OutputFormat::ForcedTool(described("reply"));
    withhold(&mut request);

    let ContentPart::ToolCall(call) = &request.messages[1].parts[0] else {
        panic!("no call");
    };
    assert_eq!(call.input["phone"], "[number]");
    assert_eq!(call.input["low"], "[number]");
    assert_eq!(call.input["count"], 12_345_678);
    assert_eq!(call.input["price"], 12_345_678_901.5);
    assert_eq!(call.input["list"], json!(["[link]"]));
    assert_eq!(call.input["note"], "fine");
    assert_eq!(call.input.as_object().unwrap().len(), 8, "no field is lost");
    assert!(!call.input.to_string().contains("example.com"));
    let OutputFormat::ForcedTool(reply) = &request.output else {
        panic!("no tool");
    };
    for tool in [&request.tools[0], reply] {
        assert_eq!(tool.description, "Ask [email]");
        assert!(
            tool.input_schema["$schema"]
                .as_str()
                .unwrap()
                .starts_with("https://")
        );
    }
}

#[test]
fn reasoning_behind_a_text_that_changed_is_left_out() {
    let signed = |n: u8| state("anthropic", json!({"type": "thinking", "signature": n}));
    let text = |text: &str| ContentPart::Text(text.into());
    let mut request = ask(vec![
        ChatMessage::user("a"),
        ChatMessage::assistant(vec![
            signed(1),
            text("Mail a@example.com"),
            signed(2),
            state("google", json!("s")),
        ]),
        ChatMessage::user("b"),
        ChatMessage::assistant(vec![signed(3), text("Fine"), signed(4)]),
        ChatMessage::user("c"),
    ]);
    withhold(&mut request);
    assert_eq!(
        request.messages[1].parts,
        [signed(1), text("Mail [email]"), state("google", json!("s"))]
    );
    assert_eq!(
        request.messages[3].parts,
        [signed(3), text("Fine"), signed(4)]
    );
}
