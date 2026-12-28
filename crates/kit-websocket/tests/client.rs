//! The socket against a real server, through `kit-egress`.
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use kit_egress::{
    Egress, EgressConfig,
    header::{AUTHORIZATION, HeaderValue},
};
use kit_websocket::{
    Client, Endpoint, EndpointError, Frame, LostReason, Opening, Socket, SocketEvent,
    SocketOptions, connect,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::tungstenite::{Message, handshake::derive_accept_key, protocol::Role};

fn egress() -> Egress {
    Egress::new(EgressConfig::default()).unwrap()
}

fn quick() -> SocketOptions {
    let mut options = SocketOptions::default();
    options.retry = (Duration::from_millis(100), Duration::from_millis(200));
    options
}

async fn server() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/stream?a=b", listener.local_addr().unwrap());
    (listener, url)
}

/// Reads the head of a request.
async fn head(listener: &TcpListener) -> (TcpStream, String) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(socket.read_u8().await.unwrap());
    }
    (socket, String::from_utf8(head).unwrap().to_lowercase())
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
}

/// Accepts a connection, says `greeting` in the same packet as the answer, and gives the socket.
async fn accept(
    listener: &TcpListener,
    greeting: &[u8],
) -> (tokio_tungstenite::WebSocketStream<TcpStream>, String) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(socket.read_u8().await.unwrap());
    }
    let head = String::from_utf8(head).unwrap();
    let key = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("sec-websocket-key")
                .then_some(value)
        })
        .unwrap();
    let mut answer = format!(
        "HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-accept: {}\r\n\r\n",
        derive_accept_key(key.as_bytes())
    )
    .into_bytes();
    answer.extend_from_slice(greeting);
    socket.write_all(&answer).await.unwrap();
    let stream =
        tokio_tungstenite::WebSocketStream::from_raw_socket(socket, Role::Server, None).await;
    (stream, head.to_lowercase())
}

async fn answer(listener: &TcpListener, answer: &str) {
    let (mut socket, _) = head(listener).await;
    socket.write_all(answer.as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
}

async fn lost(client: &mut Client) -> (LostReason, Duration) {
    match client.next().await.unwrap() {
        SocketEvent::Lost {
            reason, retry_in, ..
        } => (reason, retry_in),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_connection_opens_talks_and_comes_back() {
    let (listener, url) = server().await;
    let opening = Opening::new(url)
        .header(AUTHORIZATION, HeaderValue::from_static("Bearer abc"))
        .send(Frame::text("subscribe"));
    let mut client = connect(&egress(), opening, quick());

    // An unmasked text frame "hi" that arrives together with the answer.
    let (mut stream, head) = accept(&listener, b"\x81\x02hi").await;
    assert!(head.starts_with("get /stream?a=b http/1.1"), "{head}");
    assert_eq!(header(&head, "authorization"), Some("bearer abc"));
    assert_eq!(header(&head, "upgrade"), Some("websocket"));
    assert_eq!(header(&head, "sec-websocket-version"), Some("13"));
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first, Message::text("subscribe"));
    assert_eq!(client.next().await, Ok(SocketEvent::Connected));
    let hi = SocketEvent::Message(Frame::text("hi"));
    assert_eq!(client.next().await, Ok(hi));
    drop(stream);
    assert_eq!(lost(&mut client).await.0, LostReason::Broken);

    let (mut stream, _) = accept(&listener, b"").await;
    // Each connection is told what to subscribe to.
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first, Message::text("subscribe"));
    stream.send(Message::text("back")).await.unwrap();
    assert_eq!(client.next().await, Ok(SocketEvent::Connected));
    assert_eq!(client.next().await, Ok(SocketEvent::Resync));
    let back = SocketEvent::Message(Frame::text("back"));
    assert_eq!(client.next().await, Ok(back));
}

#[tokio::test]
async fn a_connection_outlives_the_timeout_of_requests() {
    let (listener, url) = server().await;
    let config = EgressConfig {
        default: kit_egress::DefaultRule {
            timeout_ms: Some(300),
            connect_timeout_ms: Some(200),
            ..EgressConfig::default().default
        },
        ..EgressConfig::default()
    };
    let egress = Egress::new(config).unwrap();
    let mut client = connect(&egress, Opening::new(url), quick());
    let (mut stream, _) = accept(&listener, b"").await;
    assert_eq!(client.next().await, Ok(SocketEvent::Connected));
    tokio::time::sleep(Duration::from_millis(600)).await;
    stream.send(Message::text("late")).await.unwrap();
    let late = SocketEvent::Message(Frame::text("late"));
    assert_eq!(client.next().await, Ok(late));
}

#[tokio::test]
async fn a_refusal_is_told_and_its_wait_is_kept() {
    let (listener, url) = server().await;
    let mut client = connect(&egress(), Opening::new(url), quick());
    answer(
        &listener,
        "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n",
    )
    .await;
    let (reason, wait) = lost(&mut client).await;
    assert_eq!(reason, LostReason::Refused { status: 401 });
    assert!(wait <= Duration::from_millis(100));

    let forged = "HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-accept: AAAA\r\n\r\n";
    answer(&listener, forged).await;
    assert_eq!(lost(&mut client).await.0, LostReason::Protocol);

    let busy = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 90\r\ncontent-length: 0\r\n\r\n";
    answer(&listener, busy).await;
    let (reason, wait) = lost(&mut client).await;
    assert_eq!(reason, LostReason::Refused { status: 429 });
    assert_eq!(wait, Duration::from_secs(90));
}

#[tokio::test]
async fn a_server_that_is_not_there_is_unreachable() {
    let (listener, url) = server().await;
    let address = listener.local_addr().unwrap();
    drop(listener);
    let mut client = connect(&egress(), Opening::new(url), quick());
    assert_eq!(lost(&mut client).await.0, LostReason::Unreachable);
    // It comes up. What happened before is unknown, although this is the first connection.
    let listener = TcpListener::bind(address).await.unwrap();
    let _stream = accept(&listener, b"").await;
    loop {
        match client.next().await.unwrap() {
            SocketEvent::Lost { .. } => {}
            event => break assert_eq!(event, SocketEvent::Connected),
        }
    }
    assert_eq!(client.next().await, Ok(SocketEvent::Resync));
}

/// Fails at first, as when a token cannot be fetched.
struct Fickle {
    url: String,
    asked: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Endpoint for Fickle {
    async fn open(&self) -> Result<Opening, EndpointError> {
        if self.asked.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err("no token".into());
        }
        Ok(Opening::new(&self.url))
    }
}

#[tokio::test]
async fn the_endpoint_is_asked_before_each_attempt() {
    let (listener, url) = server().await;
    let asked = Arc::new(AtomicUsize::new(0));
    let endpoint = Fickle {
        url,
        asked: Arc::clone(&asked),
    };
    let mut client = connect(&egress(), endpoint, quick());
    assert_eq!(lost(&mut client).await.0, LostReason::NotOpened);
    let _stream = accept(&listener, b"").await;
    assert_eq!(client.next().await, Ok(SocketEvent::Connected));
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_application_that_is_too_slow_is_told() {
    let (listener, url) = server().await;
    let mut options = quick();
    options.queue = 3;
    options.patience = Duration::from_millis(100);
    let mut client = connect(&egress(), Opening::new(url), options);
    let (mut stream, _) = accept(&listener, b"").await;
    for text in ["1", "2", "3"] {
        stream.send(Message::text(text)).await.unwrap();
    }
    while let Some(Ok(_)) = stream.next().await {}
    let text = |text| Ok(SocketEvent::Message(Frame::text(text)));
    assert_eq!(client.next().await, Ok(SocketEvent::Connected));
    assert_eq!(client.next().await, text("1"));
    assert_eq!(client.next().await, text("2"));
    assert_eq!(lost(&mut client).await.0, LostReason::TooSlow);
    let _stream = accept(&listener, b"").await;
    assert_eq!(client.next().await, Ok(SocketEvent::Connected));
    assert_eq!(client.next().await, Ok(SocketEvent::Resync));
}
