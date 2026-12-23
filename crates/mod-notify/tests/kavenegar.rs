//! The Kavenegar SMS adapter against a mock server.

use std::sync::{Arc, Mutex};

use axum::{Router, extract::Path, routing::post};
use kit_egress::{Egress, EgressConfig, Secret};
use mod_notify::{Kavenegar, KavenegarConfig, NotifyError};

async fn mock(status: i64) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    let app = Router::new().route(
        "/v1/{key}/verify/lookup.json",
        post(move |Path(key): Path<String>, body: String| {
            let s = s.clone();
            async move {
                s.lock().expect("lock").push((key, body));
                axum::Json(serde_json::json!({"return": {"status": status, "message": "x"}, "entries": []}))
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

fn client(base: String) -> Kavenegar {
    Kavenegar::new(
        KavenegarConfig {
            api_key: Secret::new("test-key"),
            otp_template: "login".into(),
            base_url: base,
        },
        Arc::new(Egress::new(EgressConfig::default()).expect("egress")),
    )
}

#[tokio::test]
async fn sends_lookup() {
    let (base, seen) = mock(200).await;
    client(base)
        .send_otp("+989121234567", "48213")
        .await
        .expect("sent");
    let seen = seen.lock().expect("lock");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "test-key");
    assert_eq!(seen[0].1, "receptor=09121234567&template=login&token=48213");
}

#[tokio::test]
async fn provider_errors_are_safe() {
    let (base, _) = mock(418).await;
    let k = client(base);
    assert_eq!(
        k.send_otp("+989121234567", "1").await,
        Err(NotifyError::Provider(418))
    );
    assert_eq!(
        k.send_otp("+12025550123", "1").await,
        Err(NotifyError::BadRecipient)
    );
    let down = client("http://127.0.0.1:9".into());
    let e = down.send_otp("+989121234567", "1").await.expect_err("down");
    assert_eq!(e, NotifyError::Unreachable);
    assert!(!e.to_string().contains("test-key"));
}

#[tokio::test]
async fn a_gateway_error_page_can_be_retried() {
    for status in [502, 429] {
        let status = axum::http::StatusCode::from_u16(status).expect("status");
        let app = Router::new().fallback(move || async move { (status, "<html>not now</html>") });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        assert_eq!(
            client(base).send_otp("+989121234567", "48213").await,
            Err(NotifyError::Unreachable),
            "{status}"
        );
    }
}
