//! Local mock of the Telegram Bot API (never the real one).
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::sync::{Arc, Mutex};

use axum::{Router, body::Body, extract::Request, http::StatusCode, response::Response};
use kit_egress::{Egress, EgressConfig, Secret};
use kit_telegram::BotClient;
use serde_json::{Value, json};

pub(crate) const TOKEN: &str = "123456:SECRET-TOKEN";

#[derive(Debug, Clone)]
pub(crate) struct Req {
    pub(crate) path: String,
    pub(crate) content_type: String,
    pub(crate) body: Vec<u8>,
}

impl Req {
    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
    pub(crate) fn method(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or_default()
    }
}

pub(crate) type Reply = (u16, Vec<u8>);
type Responder = Arc<dyn Fn(&Req) -> Reply + Send + Sync>;

pub(crate) struct Mock {
    pub(crate) url: String,
    reqs: Arc<Mutex<Vec<Req>>>,
    /// Calls being answered now, and the most there ever were.
    open: Arc<Mutex<(usize, usize)>>,
}

impl Mock {
    pub(crate) fn most_at_once(&self) -> usize {
        self.open.lock().unwrap().1
    }
    pub(crate) fn requests(&self) -> Vec<Req> {
        self.reqs.lock().unwrap().clone()
    }
    pub(crate) fn client(&self) -> BotClient {
        BotClient::new(
            Egress::new(EgressConfig::default()).unwrap(),
            Secret::new(TOKEN),
        )
        .with_base_url(self.url.clone())
    }
}

pub(crate) fn ok(result: Value) -> Reply {
    let mut body = json!({"ok": true});
    body["result"] = result;
    (200, body.to_string().into_bytes())
}

pub(crate) fn err(code: u16, description: &str, retry_after: Option<u64>) -> Reply {
    let mut v = json!({"ok": false, "error_code": code, "description": description});
    if let Some(r) = retry_after {
        v["parameters"] = json!({"retry_after": r});
    }
    (code, v.to_string().into_bytes())
}

pub(crate) fn message(chat_id: i64, id: i64) -> Value {
    json!({"message_id": id, "date": 1, "chat": {"id": chat_id, "type": "private"}, "text": "x"})
}

/// Serves `responder` for every path; records requests.
pub(crate) async fn spawn(responder: impl Fn(&Req) -> Reply + Send + Sync + 'static) -> Mock {
    spawn_delayed(std::time::Duration::ZERO, responder).await
}

/// [`spawn`] answering each call after `delay`.
pub(crate) async fn spawn_delayed(
    delay: std::time::Duration,
    responder: impl Fn(&Req) -> Reply + Send + Sync + 'static,
) -> Mock {
    let open: Arc<Mutex<(usize, usize)>> = Arc::default();
    let busy = open.clone();
    let reqs: Arc<Mutex<Vec<Req>>> = Arc::default();
    let responder: Responder = Arc::new(responder);
    let seen = reqs.clone();
    let app = Router::new().fallback(move |req: Request| {
        let (seen, responder) = (seen.clone(), responder.clone());
        let busy = busy.clone();
        async move {
            let path = req.uri().path().to_owned();
            let content_type = req
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec();
            let r = Req {
                path,
                content_type,
                body,
            };
            let (status, body) = responder(&r);
            seen.lock().unwrap().push(r);
            {
                let mut open = busy.lock().unwrap();
                open.0 += 1;
                open.1 = open.1.max(open.0);
            }
            tokio::time::sleep(delay).await;
            busy.lock().unwrap().0 -= 1;
            Response::builder()
                .status(StatusCode::from_u16(status).unwrap())
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Mock { url, reqs, open }
}
