#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

//! `ResponseExt::bytes_capped`: announced and streamed bodies over the cap are refused.

mod common;

use common::{Mode, egress, spawn};
use kit_egress::{BodyError, ResponseExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const DIRECT: &str = "[default]\nroutes = [\"direct\"]\n";

/// Answers every request with `chunks` chunks of `size` bytes, without a Content-Length.
async fn chunked(chunks: usize, size: usize) -> std::net::SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n")
                    .await;
                let data = vec![b'x'; size];
                for _ in 0..chunks {
                    let head = format!("{size:x}\r\n");
                    if sock.write_all(head.as_bytes()).await.is_err()
                        || sock.write_all(&data).await.is_err()
                        || sock.write_all(b"\r\n").await.is_err()
                    {
                        return;
                    }
                }
                let _ = sock.write_all(b"0\r\n\r\n").await;
                let _ = sock.shutdown().await;
            });
        }
    });
    addr
}

#[tokio::test]
async fn a_body_within_the_cap_is_read_whole() {
    let origin = spawn(Mode::Respond("200 OK", "hello")).await;
    let e = egress(DIRECT);
    let resp = e
        .get(&format!("http://{}/", origin.addr))
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(&resp.bytes_capped(5).await.unwrap()[..], b"hello");

    let addr = chunked(4, 1000).await;
    let resp = e
        .get(&format!("http://{addr}/"))
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(resp.bytes_capped(4000).await.unwrap().len(), 4000);
}

#[tokio::test]
async fn an_announced_length_over_the_cap_is_refused_before_reading() {
    let origin = spawn(Mode::Respond("200 OK", "hello")).await;
    let resp = egress(DIRECT)
        .get(&format!("http://{}/", origin.addr))
        .unwrap()
        .send()
        .await
        .unwrap();
    assert!(matches!(
        resp.bytes_capped(4).await,
        Err(BodyError::TooLarge { max: 4 })
    ));
}

#[tokio::test]
async fn a_streamed_body_stops_as_soon_as_it_passes_the_cap() {
    // 100 MB announced by nobody: the reader gives up after a few chunks.
    let addr = chunked(100_000, 1000).await;
    let resp = egress(DIRECT)
        .get(&format!("http://{addr}/"))
        .unwrap()
        .send()
        .await
        .unwrap();
    let started = std::time::Instant::now();
    assert!(matches!(
        resp.bytes_capped(10_000).await,
        Err(BodyError::TooLarge { max: 10_000 })
    ));
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}
