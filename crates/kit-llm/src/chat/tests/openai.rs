//! The format that most providers speak, and how its answers end and are counted.

use ports::llm_chat::{ChatError, ChatMessage, ChatStop, ContentPart, ToolChoice};
use serde_json::{Value, json};

use super::{ask, bytes, call, read, result, schema, sent, state, tool};
use crate::core::ProviderId;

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
