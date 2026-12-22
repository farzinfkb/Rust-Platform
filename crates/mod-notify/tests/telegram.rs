//! The Telegram adapter against a mock server.

use std::sync::{Arc, Mutex};

use axum::{Router, extract::Path, http::StatusCode, response::IntoResponse, routing::post};
use kit_egress::{Egress, EgressConfig, Secret};
use mod_notify::{NotifyError, Telegram, TelegramConfig};

type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// Mock Bot API answering every call with `status` and `body`.
async fn mock(status: u16, body: serde_json::Value) -> (String, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    let app = Router::new().route(
        "/{bot}/sendMessage",
        post(move |Path(bot): Path<String>, text: String| {
            let s = s.clone();
            let body = body.clone();
            async move {
                s.lock().expect("lock").push((bot, text));
                (
                    StatusCode::from_u16(status).expect("status"),
                    axum::Json(body),
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    (format!("http://{addr}"), seen)
}

fn client(base: String) -> Telegram {
    Telegram::new(
        TelegramConfig {
            bot_token: Secret::new("123:secret-token"),
            base_url: base,
        },
        Arc::new(Egress::new(EgressConfig::default()).expect("egress")),
    )
}

#[tokio::test]
async fn sends_message() {
    let (base, seen) = mock(200, serde_json::json!({"ok": true, "result": {}})).await;
    client(base)
        .send_message("-1001", "سلام")
        .await
        .expect("sent");
    let seen = seen.lock().expect("lock");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "bot123:secret-token");
    let body: serde_json::Value = serde_json::from_str(&seen[0].1).expect("json");
    assert_eq!(body["chat_id"], "-1001");
    assert_eq!(body["text"], "سلام");
    assert_eq!(body["disable_web_page_preview"], true);
}

#[tokio::test]
async fn rate_limit_carries_retry_after() {
    let (base, _) = mock(
        429,
        serde_json::json!({"ok": false, "error_code": 429, "parameters": {"retry_after": 7}}),
    )
    .await;
    assert_eq!(
        client(base).send_message("1", "x").await,
        Err(NotifyError::RateLimited {
            retry_after_secs: 7
        })
    );
    let (base, _) = mock(429, serde_json::json!({})).await;
    assert_eq!(
        client(base).send_message("1", "x").await,
        Err(NotifyError::RateLimited {
            retry_after_secs: 30
        })
    );
}

#[tokio::test]
async fn server_errors_retry_client_errors_do_not() {
    let (base, _) = mock(502, serde_json::json!({"ok": false})).await;
    assert_eq!(
        client(base).send_message("1", "x").await,
        Err(NotifyError::Unreachable)
    );
    let (base, _) = mock(
        403,
        serde_json::json!({"ok": false, "description": "bot was blocked"}),
    )
    .await;
    assert_eq!(
        client(base).send_message("1", "x").await,
        Err(NotifyError::Provider(403))
    );
    let (base, _) = mock(200, serde_json::json!({"ok": false})).await;
    assert_eq!(
        client(base).send_message("1", "x").await,
        Err(NotifyError::BadResponse)
    );
}

#[tokio::test]
async fn errors_never_carry_token_or_chat() {
    let down = client("http://127.0.0.1:9".into());
    let e = down.send_message("-1001", "x").await.expect_err("down");
    assert_eq!(e, NotifyError::Unreachable);
    let shown = format!("{e} {e:?}");
    assert!(!shown.contains("secret-token") && !shown.contains("1001"));
    assert_eq!(
        down.send_message(" ", "x").await,
        Err(NotifyError::BadRecipient)
    );
}

#[tokio::test]
async fn an_oversized_answer_is_not_read_to_the_end() {
    let padding = "x".repeat(70 * 1024);
    let (base, _) = mock(200, serde_json::json!({"ok": true, "padding": padding})).await;
    assert_eq!(
        client(base).send_message("1", "x").await,
        Err(NotifyError::Unreachable)
    );
}
