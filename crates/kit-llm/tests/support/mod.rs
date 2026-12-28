//! A fake HTTP server that answers from a function and keeps what it was asked.
#![allow(dead_code, reason = "each test binary uses a part of it")]

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use kit_egress::{Egress, EgressConfig};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// One request.
#[derive(Clone, Debug)]
pub(crate) struct Seen {
    /// The method and the path.
    pub(crate) line: String,
    /// All of the head in lower case.
    pub(crate) head: String,
    /// The body, `Null` when it is no JSON.
    pub(crate) body: Value,
}

/// A status with a body, no answer at all, half of a good one, or a connection that is closed instead.
pub(crate) enum Reply {
    Json(u16, Value),
    Hang,
    Half,
    Close,
}

pub(crate) struct Fake {
    pub(crate) base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Fake {
    pub(crate) fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

pub(crate) fn egress() -> Arc<Egress> {
    Arc::new(Egress::new(EgressConfig::default()).unwrap())
}

pub(crate) async fn fake(answer: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (log, answer) = (seen.clone(), Arc::new(answer));
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (log, answer) = (log.clone(), answer.clone());
            tokio::spawn(async move {
                let Some(request) = read(&mut sock).await else {
                    return;
                };
                log.lock().unwrap().push(request.clone());
                let (status, body) = match answer(&request) {
                    Reply::Json(status, body) => (status, body.to_string()),
                    Reply::Hang => return tokio::time::sleep(Duration::from_secs(30)).await,
                    Reply::Close => return,
                    Reply::Half => {
                        let half = b"HTTP/1.1 200 X\r\ncontent-length: 100\r\n\r\n{\"choices\":";
                        let _ = sock.write_all(half).await;
                        return;
                    }
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all((head + &body).as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    Fake { base, seen }
}

async fn read(sock: &mut tokio::net::TcpStream) -> Option<Seen> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..n]);
        let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
        let lower = head.to_lowercase();
        let length = lower
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "));
        let length: usize = length.map_or(0, |l| l.trim().parse().unwrap());
        if bytes.len() < end + 4 + length {
            continue;
        }
        let line = head.lines().next()?.trim_end_matches(" HTTP/1.1");
        return Some(Seen {
            line: line.to_owned(),
            head: lower,
            body: serde_json::from_slice(&bytes[end + 4..]).unwrap_or_default(),
        });
    }
}
