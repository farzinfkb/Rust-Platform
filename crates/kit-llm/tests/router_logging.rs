//! What the router logs. A test binary of its own for the same reason as `logging.rs`.
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

mod support;

use std::{
    io::Write,
    sync::{Arc, Mutex},
};

use kit_egress::Secret;
use kit_llm::{LlmRouter, StaticKeys, core::ProviderId};
use ports::llm_chat::{CallMeta, ChatMessage, ChatRequest, LlmChatPort, ToolSpec};
use serde_json::json;
use support::{Reply, egress, fake};

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn no_prompt_answer_or_key_reaches_logs_or_errors() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let fake = fake(|seen| match seen.body["model"].as_str() {
        Some("good") => {
            let call = json!({"id": "1", "function": {"name": "find", "arguments": "{\"q\":\"CALL-LEAK\"}"}});
            let message = json!({"content": "ANSWER-LEAK", "tool_calls": [call]});
            Reply::Json(200, json!({"model": "good", "choices": [{"message": message}]}))
        }
        Some("refused") => Reply::Json(400, json!({"error": "bad prompt: USER-LEAK BODY-LEAK"})),
        Some(_) => Reply::Json(200, json!({"unreadable": "USER-LEAK BODY-LEAK"})),
        None => Reply::Json(401, json!({"error": "unknown key KEY-LEAK"})),
    })
    .await;
    let key = Secret::new("KEY-LEAK");
    let keys = StaticKeys::new().with(ProviderId::OpenAi, key.clone());
    let router = LlmRouter::builder(egress(), Arc::new(keys))
        .base_url(ProviderId::OpenAi, fake.base.as_str())
        .build();
    let ask = |model: &str| {
        let messages = vec![ChatMessage::user("USER-LEAK")];
        let route = format!("direct/openai/{model}");
        let mut request = ChatRequest::new(route, CallMeta::app("reply"), messages, 10);
        request.system = "SYSTEM-LEAK".to_owned();
        request.tools = vec![ToolSpec::new(
            "find",
            "TOOL-LEAK",
            json!({"type": "object"}),
        )];
        request
    };

    let answer = router.chat(ask("good")).await.unwrap();
    assert_eq!(answer.text(), "ANSWER-LEAK");
    // The request and the answer are safe to log as a whole.
    let mut told = format!("{:?} {answer:?} {router:?}\n", ask("good"));
    for model in ["refused", "odd"] {
        let e = router.chat(ask(model)).await.unwrap_err();
        told.push_str(&format!("{e} {e:?}\n"));
    }
    let e = router.list_models(ProviderId::OpenAi, &key).await;
    told.push_str(&format!("{e:?}\n"));

    let logs = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    for event in [
        "llm call",
        "llm call failed",
        "llm provider question failed",
        "reply",
    ] {
        assert!(logs.contains(event), "{event} is missing: {logs}");
    }
    assert!(!logs.contains("LEAK"), "{logs}");
    assert!(!told.contains("LEAK"), "{told}");
}
