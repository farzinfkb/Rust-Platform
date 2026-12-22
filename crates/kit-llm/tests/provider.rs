//! Provider request and response shapes against a fake HTTP server (no external network).
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use kit_egress::{Egress, EgressConfig, Secret};
use kit_llm::{HttpLlm, LlmConfig, MAX_PROMPT_CHARS, Provider};
use ports::llm::{LlmError, LlmMessage, LlmPort, LlmRequest, LlmStopReason};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[derive(Clone)]
enum Reply {
    Json(u16, String),
    Hang,
}

struct Fake {
    addr: SocketAddr,
    /// (lower-cased head, body) per request.
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

async fn fake(reply: Reply) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let log = log.clone();
            let reply = reply.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
                let want = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while buf.len() < head_end + want {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let body = String::from_utf8_lossy(&buf[head_end..]).into_owned();
                log.lock().unwrap().push((head, body));
                match reply {
                    Reply::Json(status, body) => {
                        let resp = format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    }
                    Reply::Hang => tokio::time::sleep(Duration::from_secs(30)).await,
                }
            });
        }
    });
    Fake { addr, seen }
}

fn llm(provider: Provider, base: String, model: &str, timeout: Duration, cap: usize) -> HttpLlm {
    HttpLlm::new(
        LlmConfig {
            provider,
            base_url: base,
            api_key: Secret::new("sk-test-key-123"),
            model: model.to_owned(),
            effort: (provider == Provider::Anthropic).then(|| "low".to_owned()),
            token_field: kit_llm::TokenField::default(),
            timeout,
            max_concurrent: cap,
        },
        Arc::new(Egress::new(EgressConfig::default()).unwrap()),
    )
}

fn request() -> LlmRequest {
    let mut r = LlmRequest::new(
        "You are a support agent.",
        vec![
            LlmMessage::user("Hello"),
            LlmMessage::assistant("Hi"),
            LlmMessage::user("Where is my order?"),
        ],
        300,
    );
    r.temperature = Some(0.2);
    r.response_format =
        Some(json!({"type": "object", "properties": {"reply": {"type": "string"}}}));
    r
}

#[tokio::test]
async fn anthropic_request_and_response_shape() {
    let f = fake(Reply::Json(
        200,
        json!({
            "content": [{"type": "text", "text": "{\"reply\":"}, {"type": "text", "text": "\"ok\"}"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 41, "output_tokens": 7}
        })
        .to_string(),
    ))
    .await;
    let c = llm(
        Provider::Anthropic,
        format!("http://{}", f.addr),
        "claude-sonnet-5-6",
        Duration::from_secs(5),
        2,
    );
    let out = c.complete(request()).await.unwrap();
    assert_eq!(out.text, "{\"reply\":\"ok\"}");
    assert_eq!(out.usage.input_tokens, 41);
    assert_eq!(out.usage.output_tokens, 7);
    assert_eq!(out.stop_reason, LlmStopReason::EndTurn);

    let (head, body) = f.seen.lock().unwrap()[0].clone();
    assert!(head.starts_with("post /v1/messages "), "{head}");
    assert!(head.contains("x-api-key: sk-test-key-123"));
    assert!(head.contains("anthropic-version: 2023-06-01"));
    assert!(head.contains("content-type: application/json"));
    assert!(!head.contains("authorization"));
    let b: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(b["model"], "claude-sonnet-5-6");
    assert_eq!(b["max_tokens"], 300);
    assert_eq!(b["system"], "You are a support agent.");
    assert!(b["temperature"].is_null(), "the API refuses it");
    assert_eq!(b["output_config"]["effort"], "low");
    assert_eq!(b["messages"].as_array().unwrap().len(), 3);
    assert_eq!(b["messages"][1]["role"], "assistant");
    assert_eq!(b["messages"][2]["content"], "Where is my order?");
    assert_eq!(b["output_config"]["format"]["type"], "json_schema");
    assert_eq!(
        b["output_config"]["format"]["schema"]["properties"]["reply"]["type"],
        "string"
    );
}

#[tokio::test]
async fn openai_compatible_request_and_response_shape() {
    let f = fake(Reply::Json(
        200,
        json!({
            "choices": [{"message": {"role": "assistant", "content": "cut"}, "finish_reason": "length"}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 3}
        })
        .to_string(),
    ))
    .await;
    let c = llm(
        Provider::OpenAiCompatible,
        format!("http://{}/v1", f.addr),
        "gpt-x",
        Duration::from_secs(5),
        2,
    );
    let mut r = request();
    r.temperature = None;
    let out = c.complete(r).await.unwrap();
    assert_eq!(out.text, "cut");
    assert_eq!(out.stop_reason, LlmStopReason::MaxTokens);
    assert_eq!((out.usage.input_tokens, out.usage.output_tokens), (12, 3));

    let (head, body) = f.seen.lock().unwrap()[0].clone();
    assert!(head.starts_with("post /v1/chat/completions "), "{head}");
    assert!(head.contains("authorization: bearer sk-test-key-123"));
    assert!(!head.contains("x-api-key"));
    let b: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(b["model"], "gpt-x");
    assert_eq!(b["max_tokens"], 300);
    assert!(b.get("temperature").is_none());
    let m = b["messages"].as_array().unwrap();
    assert_eq!(m.len(), 4);
    assert_eq!(m[0]["role"], "system");
    assert_eq!(m[0]["content"], "You are a support agent.");
    assert_eq!(m[3]["content"], "Where is my order?");
    assert_eq!(b["response_format"]["type"], "json_schema");
    assert_eq!(
        b["response_format"]["json_schema"]["schema"]["type"],
        "object"
    );
    assert!(b.get("system").is_none());
}

#[tokio::test]
async fn every_way_a_provider_refuses_is_a_refusal() {
    let anthropic = json!({
        "content": [], "stop_reason": "refusal", "usage": {"input_tokens": 5, "output_tokens": 0}
    });
    let openai = |message: Value, finish: &str| {
        json!({"choices": [{"message": message, "finish_reason": finish}],
               "usage": {"prompt_tokens": 5, "completion_tokens": 2}})
    };
    let refused =
        json!({"role": "assistant", "content": null, "refusal": "I cannot help with that."});
    let filtered = json!({"role": "assistant", "content": ""});
    let plain = json!({"role": "assistant", "content": "ok", "refusal": null});
    for (provider, answer, want, text) in [
        (Provider::Anthropic, anthropic, LlmStopReason::Refusal, ""),
        (
            Provider::OpenAiCompatible,
            openai(refused, "stop"),
            LlmStopReason::Refusal,
            "",
        ),
        (
            Provider::OpenAiCompatible,
            openai(filtered, "content_filter"),
            LlmStopReason::Refusal,
            "",
        ),
        (
            Provider::OpenAiCompatible,
            openai(plain, "stop"),
            LlmStopReason::EndTurn,
            "ok",
        ),
    ] {
        let f = fake(Reply::Json(200, answer.to_string())).await;
        let base = format!("http://{}", f.addr);
        let c = llm(provider, base, "m", Duration::from_secs(5), 1);
        let out = c.complete(request()).await.unwrap();
        assert_eq!(out.stop_reason, want, "{answer}");
        assert_eq!(out.text, text, "{answer}");
        assert_eq!(out.usage.input_tokens, 5);
    }
}

#[tokio::test]
async fn an_answer_in_parts_is_joined_and_an_odd_one_is_refused() {
    for (content, want) in [
        (
            json!([{"type": "text", "text": "a"}, {"type": "other"}, {"type": "text", "text": "b"}]),
            Some("ab"),
        ),
        (json!(null), Some("")),
        (json!(7), None),
        (json!({"text": "a"}), None),
    ] {
        let answer =
            json!({"choices": [{"message": {"content": content}, "finish_reason": "stop"}]});
        let f = fake(Reply::Json(200, answer.to_string())).await;
        let base = format!("http://{}", f.addr);
        let c = llm(
            Provider::OpenAiCompatible,
            base,
            "m",
            Duration::from_secs(5),
            1,
        );
        let got = c.complete(request()).await;
        match want {
            Some(text) => assert_eq!(got.unwrap().text, text, "{answer}"),
            None => assert_eq!(got.unwrap_err(), LlmError::BadResponse, "{answer}"),
        }
    }
}

#[tokio::test]
async fn provider_errors_carry_no_body_or_key() {
    let f = fake(Reply::Json(
        429,
        "{\"error\":\"sk-test-key-123 leaked\"}".into(),
    ))
    .await;
    let c = llm(
        Provider::Anthropic,
        format!("http://{}", f.addr),
        "m",
        Duration::from_secs(5),
        1,
    );
    let e = c.complete(request()).await.unwrap_err();
    assert_eq!(e, LlmError::Provider(429));
    assert!(!format!("{e:?} {e}").contains("sk-test"));

    let f = fake(Reply::Json(200, "not json".into())).await;
    let c = llm(
        Provider::OpenAiCompatible,
        format!("http://{}", f.addr),
        "m",
        Duration::from_secs(5),
        1,
    );
    assert_eq!(
        c.complete(request()).await.unwrap_err(),
        LlmError::BadResponse
    );
}

#[tokio::test]
async fn an_answer_over_one_mebibyte_is_refused() {
    let answer = |padding: usize| {
        let head = r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","pad":""#;
        let size = padding - head.len() - 2;
        format!("{head}{}\"}}", "x".repeat(size))
    };
    for (size, want) in [
        (1 << 20, Ok("ok".to_owned())),
        ((1 << 20) + 1, Err(LlmError::BadResponse)),
    ] {
        let f = fake(Reply::Json(200, answer(size))).await;
        let c = llm(
            Provider::Anthropic,
            format!("http://{}", f.addr),
            "m",
            Duration::from_secs(30),
            1,
        );
        assert_eq!(c.complete(request()).await.map(|r| r.text), want, "{size}");
    }
}

#[tokio::test]
async fn a_prompt_over_the_limit_is_never_sent() {
    let answer = json!({"content": [], "stop_reason": "end_turn"}).to_string();
    let f = fake(Reply::Json(200, answer)).await;
    let c = llm(
        Provider::Anthropic,
        format!("http://{}", f.addr),
        "m",
        Duration::from_secs(30),
        1,
    );
    // Characters, not bytes, and the system text counts too.
    let prompt =
        |chars: usize| LlmRequest::new("س", vec![LlmMessage::user("س".repeat(chars - 1))], 10);
    let e = c.complete(prompt(MAX_PROMPT_CHARS + 1)).await.unwrap_err();
    assert_eq!(e, LlmError::InvalidRequest("prompt too large"));
    assert!(f.seen.lock().unwrap().is_empty());
    c.complete(prompt(MAX_PROMPT_CHARS)).await.unwrap();
    assert_eq!(f.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn timeout_and_concurrency_cap() {
    let f = fake(Reply::Hang).await;
    let c = Arc::new(llm(
        Provider::Anthropic,
        format!("http://{}", f.addr),
        "m",
        Duration::from_millis(600),
        1,
    ));
    let first = {
        let c = c.clone();
        tokio::spawn(async move { c.complete(request()).await })
    };
    // Wait until the first call is in flight (the fake saw it).
    for _ in 0..100 {
        if !f.seen.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(c.complete(request()).await.unwrap_err(), LlmError::Busy);
    assert_eq!(first.await.unwrap().unwrap_err(), LlmError::Timeout);
    // The permit came back.
    let again = c.complete(request());
    assert_ne!(again.await.unwrap_err(), LlmError::Busy);
}

#[tokio::test]
async fn unreachable_provider_and_bad_requests() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = l.local_addr().unwrap();
    drop(l);
    let c = llm(
        Provider::Anthropic,
        format!("http://{dead}"),
        "m",
        Duration::from_secs(2),
        1,
    );
    assert_eq!(
        c.complete(request()).await.unwrap_err(),
        LlmError::Transport
    );
    let mut r = request();
    r.messages.clear();
    assert!(matches!(
        c.complete(r).await.unwrap_err(),
        LlmError::InvalidRequest(_)
    ));
    // An unfinished answer to go on with: the newer models refuse it.
    let mut r = request();
    r.messages.push(LlmMessage::assistant("{"));
    assert!(matches!(
        c.complete(r).await.unwrap_err(),
        LlmError::InvalidRequest(_)
    ));
    let mut r = request();
    r.max_tokens = 0;
    assert!(matches!(
        c.complete(r).await.unwrap_err(),
        LlmError::InvalidRequest(_)
    ));
}

#[tokio::test]
async fn not_configured_port() {
    let p = kit_llm::build(
        None,
        Arc::new(Egress::new(EgressConfig::default()).unwrap()),
    );
    assert!(!p.is_configured());
    assert_eq!(
        p.complete(request()).await.unwrap_err(),
        LlmError::NotConfigured
    );
}
