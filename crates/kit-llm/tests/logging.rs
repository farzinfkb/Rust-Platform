//! What the client logs. A test binary of its own: tracing caches callsite interest for the whole
//! process, which tests without a subscriber would spoil.
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

use std::{
    io::Write,
    sync::{Arc, Mutex},
    time::Duration,
};

use kit_egress::{Egress, EgressConfig, Secret};
use kit_llm::{HttpLlm, LlmConfig, Provider};
use ports::llm::{LlmMessage, LlmPort, LlmRequest};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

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

/// Answers one request with each of `replies` in turn, then refuses connections.
async fn provider(replies: Vec<(u16, &'static str)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        for (status, body) in replies {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            let mut chunk = [0u8; 4096];
            while !seen.ends_with(b"}") {
                let n = sock.read(&mut chunk).await.unwrap();
                seen.extend_from_slice(&chunk[..n]);
            }
            let head = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(body.as_bytes()).await.unwrap();
        }
    });
    base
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

    let base = provider(vec![
        (
            200,
            r#"{"content":[{"type":"text","text":"ANSWER-LEAK"}],"stop_reason":"end_turn"}"#,
        ),
        (400, r#"{"error":"bad prompt: USER-LEAK BODY-LEAK"}"#),
        (200, r#"{"unreadable":"USER-LEAK BODY-LEAK"}"#),
    ])
    .await;
    let llm = HttpLlm::new(
        LlmConfig {
            provider: Provider::Anthropic,
            base_url: base,
            api_key: Secret::new("KEY-LEAK"),
            model: "m".to_owned(),
            effort: None,
            token_field: kit_llm::TokenField::default(),
            timeout: Duration::from_secs(10),
            max_concurrent: 1,
        },
        Arc::new(Egress::new(EgressConfig::default()).unwrap()),
    );
    let ask = || LlmRequest::new("SYSTEM-LEAK", vec![LlmMessage::user("USER-LEAK")], 10);
    assert_eq!(llm.complete(ask()).await.unwrap().text, "ANSWER-LEAK");
    let mut told = String::new();
    // A refused call, an unreadable answer and an unreachable provider.
    for _ in 0..3 {
        let e = llm.complete(ask()).await.unwrap_err();
        told.push_str(&format!("{e} {e:?}\n"));
    }

    let logs = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    for event in [
        "llm completion",
        "llm provider error",
        "llm answer unreadable",
        "llm request failed",
    ] {
        assert!(logs.contains(event), "{event} is missing: {logs}");
    }
    assert!(!logs.contains("LEAK"), "{logs}");
    assert!(!told.contains("LEAK"), "{told}");
}
