//! The gate a host puts before every call.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::sync::{Arc, Mutex};

use common::{err, message, ok, spawn};
use kit_telegram::{CallGate, CallPass, Health, SendMessage, TelegramError};

/// Admits while `open` is false and records what every admitted call showed.
#[derive(Default)]
struct Gate {
    open: std::sync::atomic::AtomicBool,
    seen: Arc<Mutex<Vec<Health>>>,
}

struct Pass(Arc<Mutex<Vec<Health>>>);

impl CallGate for Gate {
    fn admit(&self) -> Option<Box<dyn CallPass>> {
        (!self.open.load(std::sync::atomic::Ordering::SeqCst))
            .then(|| Box::new(Pass(self.seen.clone())) as Box<dyn CallPass>)
    }
}

impl CallPass for Pass {
    fn finish(self: Box<Self>, health: Health) {
        self.0.lock().unwrap().push(health);
    }
}

#[tokio::test]
async fn the_gate_learns_outages_not_refusals_and_can_refuse_every_call() {
    let mock = spawn(|r| match r.json()["chat_id"].as_i64().unwrap() {
        1 => ok(message(1, 1)),
        2 => err(403, "Forbidden: bot was blocked by the user", None),
        3 => err(400, "Bad Request: chat not found", None),
        4 => err(429, "Too Many Requests", Some(3600)),
        5 => (502, b"<html>bad gateway</html>".to_vec()),
        _ => (200, b"not json".to_vec()),
    })
    .await;
    let gate = Arc::new(Gate::default());
    let client = mock.client().with_gate(gate.clone());
    for chat in 1..=6 {
        let _ = client.send_message(&SendMessage::new(chat, "x")).await;
    }
    use Health::{Answered, Failed};
    assert_eq!(
        *gate.seen.lock().unwrap(),
        [Answered, Answered, Answered, Answered, Failed, Failed]
    );

    gate.open.store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = client.send_message(&SendMessage::new(1, "x")).await;
    assert_eq!(refused.unwrap_err(), TelegramError::CircuitOpen);
    let file = client.download_file("a/b.jpg", 10).await;
    assert_eq!(file.unwrap_err(), TelegramError::CircuitOpen);
    assert!(TelegramError::CircuitOpen.is_transient());
    assert_eq!(mock.requests().len(), 6, "a refused call reaches nothing");
    assert_eq!(gate.seen.lock().unwrap().len(), 6);
}
