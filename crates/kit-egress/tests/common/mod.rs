//! Shared helpers: local origin/relay servers and config builders.
#![allow(
    dead_code,
    clippy::unwrap_used,
    reason = "shared by several test binaries, not all use everything"
)]

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use kit_egress::{Egress, EgressConfig};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    /// Reply with this status line and body.
    Respond(&'static str, &'static str),
    /// Redirect to this path-less address.
    Redirect(SocketAddr),
    /// Accept, read, never answer.
    Hang,
}

pub(crate) struct TestServer {
    pub(crate) addr: SocketAddr,
    /// Request heads (request line + headers, lower-cased) in arrival order.
    heads: Arc<Mutex<Vec<String>>>,
}

impl TestServer {
    pub(crate) fn hits(&self) -> usize {
        self.heads.lock().unwrap().len()
    }
    pub(crate) fn last_head(&self) -> String {
        self.heads
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }
}

/// A server that records request heads and answers per `mode`. Used both as an
/// origin and as a relay: for plain-http destinations a proxy receives an
/// absolute-form request line, so answering directly proves the path taken.
pub(crate) async fn spawn(mode: Mode) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen = heads.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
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
                seen.lock().unwrap().push(head);
                match mode {
                    Mode::Respond(status, body) => {
                        let resp = format!(
                            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    }
                    Mode::Redirect(to) => {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nlocation: http://{to}/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    }
                    Mode::Hang => {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                }
            });
        }
    });
    TestServer { addr, heads }
}

/// An address nothing listens on (connection refused).
pub(crate) async fn dead_addr() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap()
}

pub(crate) fn relay(name: &str, addr: SocketAddr, user: &str, pass: &str) -> String {
    format!(
        "[[relays]]\nname = \"{name}\"\nurl = \"http://{addr}\"\nusername = \"{user}\"\npassword = \"{pass}\"\n"
    )
}

pub(crate) fn egress(toml: &str) -> Egress {
    Egress::new(toml::from_str::<EgressConfig>(toml).unwrap()).unwrap()
}

pub(crate) async fn body(r: kit_egress::Response) -> String {
    r.text().await.unwrap()
}
