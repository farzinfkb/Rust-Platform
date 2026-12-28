//! Uploads to a mock of Dropbox, and exports of data that is no database.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::io::{Cursor, Read as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use kit_egress::{Egress, EgressConfig, Secret};
use mod_backup::{
    AccessToken, Document, DocumentSink, DropboxBackup, EncryptedExport, ExportError, SendError,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

type Seen = Arc<Mutex<Vec<(HeaderMap, Vec<u8>)>>>;

/// Answers every upload with `status`, and with `body` or the file that it got.
async fn mock(status: u16, body: Option<Value>) -> (String, Seen) {
    let seen = Seen::default();
    let calls = seen.clone();
    let upload = move |headers: HeaderMap, bytes: Bytes| async move {
        let file = json!({ "id": "id:a", "name": "x", "size": bytes.len() });
        calls.lock().unwrap().push((headers, bytes.to_vec()));
        (
            StatusCode::from_u16(status).unwrap(),
            body.unwrap_or(file).to_string(),
        )
    };
    let app = Router::new().route("/2/files/upload", post(upload));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), seen)
}

fn dropbox(base: &str, folder: &str) -> DropboxBackup {
    let egress = Arc::new(Egress::new(EgressConfig::default()).unwrap());
    DropboxBackup::new(egress, Secret::new("sl.SECRET-token"), folder, base)
}

fn doc() -> Document {
    Document {
        file_name: "orders.gz.age.part001".to_owned(),
        caption: "orders".to_owned(),
        bytes: Arc::new(vec![0, 1, 2, 255, 13, 10]),
    }
}

#[tokio::test]
async fn a_part_goes_into_the_folder_and_overwrites_nothing() {
    let (base, seen) = mock(200, None).await;
    for folder in ["/پشتیبان/daily/", "", "/"] {
        dropbox(&base, folder).send(doc()).await.unwrap();
    }
    let seen = seen.lock().unwrap();
    let args = seen.iter().map(|(headers, _)| {
        serde_json::from_str::<Value>(headers["dropbox-api-arg"].to_str().unwrap()).unwrap()
    });
    let args: Vec<_> = args.collect();
    assert_eq!(
        args[0],
        json!({ "path": "/پشتیبان/daily/orders.gz.age.part001", "mode": "add", "autorename": false, "mute": true })
    );
    assert_eq!(args[1]["path"], "/orders.gz.age.part001");
    assert_eq!(args[2]["path"], "/orders.gz.age.part001");
    let (headers, body) = &seen[0];
    assert_eq!(headers["authorization"], "Bearer sl.SECRET-token");
    assert_eq!(headers["content-type"], "application/octet-stream");
    assert_eq!(*body, *doc().bytes);
}

#[tokio::test]
async fn what_is_refused_and_what_is_tried_again() {
    let expired = json!({ "error_summary": "expired_access_token/", "error": { ".tag": "expired_access_token" } });
    let (base, _) = mock(401, Some(expired)).await;
    let error = dropbox(&base, "").send(doc()).await.unwrap_err();
    assert_eq!(error, SendError::Rejected(401));
    let (base, _) = mock(200, Some(json!({ "ok": true }))).await;
    let error = dropbox(&base, "").send(doc()).await.unwrap_err();
    assert_eq!(error, SendError::Retryable { after: None });
    // Nothing listens there.
    let error = dropbox("http://127.0.0.1:1", "").send(doc()).await;
    assert_eq!(error, Err(SendError::Retryable { after: None }));
    // Not a header, and so never sent.
    let egress = Arc::new(Egress::new(EgressConfig::default()).unwrap());
    let broken = DropboxBackup::new(egress, Secret::new("a\nb"), "", base);
    assert_eq!(broken.send(doc()).await, Err(SendError::Rejected(0)));
}

/// Gives another token each time, and none after the second.
#[derive(Default)]
struct Rotating(Mutex<u32>);

#[async_trait]
impl AccessToken for Rotating {
    async fn access_token(&self) -> Result<Secret, SendError> {
        let mut given = self.0.lock().unwrap();
        *given += 1;
        if *given > 2 {
            return Err(SendError::Rejected(401));
        }
        Ok(Secret::new(format!("token-{given}")))
    }
}

#[tokio::test]
async fn every_part_is_sent_with_the_token_of_the_moment() {
    let (base, seen) = mock(200, None).await;
    let egress = Arc::new(Egress::new(EgressConfig::default()).unwrap());
    let sink = DropboxBackup::new(egress, Rotating::default(), "", base);
    sink.send(doc()).await.unwrap();
    sink.send(doc()).await.unwrap();
    assert_eq!(sink.send(doc()).await, Err(SendError::Rejected(401)));
    let seen = seen.lock().unwrap();
    let tokens: Vec<_> = seen
        .iter()
        .map(|(headers, _)| &headers["authorization"])
        .collect();
    assert_eq!(tokens, ["Bearer token-1", "Bearer token-2"]);
}

#[derive(Default)]
struct Recorder {
    docs: Mutex<Vec<(String, String, Vec<u8>)>>,
    /// Errors to return before accepting.
    script: Mutex<Vec<SendError>>,
}

#[async_trait]
impl DocumentSink for Recorder {
    async fn send(&self, doc: Document) -> Result<(), SendError> {
        let mut script = self.script.lock().unwrap();
        if !script.is_empty() {
            return Err(script.remove(0));
        }
        let bytes = doc.bytes.to_vec();
        let mut docs = self.docs.lock().unwrap();
        docs.push((doc.file_name, doc.caption, bytes));
        Ok(())
    }
}

struct Env {
    dir: PathBuf,
    sink: Arc<Recorder>,
    key: age::x25519::Identity,
    export: EncryptedExport,
}

impl Env {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("bk-ex-{}", kit_db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sink = Arc::new(Recorder::default());
        let key = age::x25519::Identity::generate();
        let export = EncryptedExport::new(sink.clone(), key.to_public())
            .tmp_dir(&dir)
            .part_bytes(10_000)
            .retries(3, Duration::from_millis(1));
        Env {
            dir,
            sink,
            key,
            export,
        }
    }

    fn sent(&self) -> usize {
        self.sink.docs.lock().unwrap().len()
    }

    /// Nothing may be left of any export.
    fn finish(self) {
        assert_eq!(std::fs::read_dir(&self.dir).unwrap().count(), 0);
        std::fs::remove_dir(&self.dir).unwrap();
    }
}

fn noise() -> Vec<u8> {
    let mut x: u32 = 12345;
    let next = |_| {
        x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (x >> 16) as u8
    };
    (0..200_000).map(next).collect()
}

#[tokio::test]
async fn an_export_arrives_in_parts_that_only_the_receiver_can_read() {
    let env = Env::new();
    let data = noise();
    *env.sink.script.lock().unwrap() = vec![SendError::Retryable { after: None }; 2];
    let sent = env.export.send("orders-1.jsonl", Cursor::new(data.clone()));
    let sent = sent.await.unwrap();
    let docs = env.sink.docs.lock().unwrap().clone();
    assert_eq!(docs.len() as u64, sent.parts);
    assert!(sent.parts > 10, "{}", sent.parts);
    for (i, (name, caption, bytes)) in docs.iter().enumerate() {
        assert_eq!(*name, format!("orders-1.jsonl.gz.age.part{:03}", i + 1));
        let expected = format!(
            "orders-1.jsonl\npart {}/{}\nsha256 {}",
            i + 1,
            sent.parts,
            sent.sha256
        );
        assert_eq!(*caption, expected);
        assert!(bytes.len() <= 10_000);
    }
    let whole: Vec<u8> = docs.into_iter().flat_map(|(_, _, bytes)| bytes).collect();
    assert_eq!(whole.len() as u64, sent.size_bytes);
    let decryptor = age::Decryptor::new(&whole[..]).unwrap();
    let key: &dyn age::Identity = &env.key;
    let mut plain = Vec::new();
    flate2::read::GzDecoder::new(decryptor.decrypt(std::iter::once(key)).unwrap())
        .read_to_end(&mut plain)
        .unwrap();
    assert!(plain == data);
    env.finish();
}

/// Gives some data and fails then.
struct Broken(bool);

impl tokio::io::AsyncRead for Broken {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.0 {
            return std::task::Poll::Ready(Err(std::io::Error::other("connection lost")));
        }
        self.0 = true;
        buf.put_slice(b"half");
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn a_source_that_fails_sends_nothing() {
    let env = Env::new();
    let error = env.export.send("a", Broken(false)).await.unwrap_err();
    assert_eq!(error, ExportError::Source);
    let error = env
        .export
        .send("../a", tokio::io::empty())
        .await
        .unwrap_err();
    assert_eq!(error, ExportError::InvalidName);
    assert_eq!(env.sent(), 0);
    env.finish();
}

#[tokio::test]
async fn what_the_destination_says_comes_back() {
    let env = Env::new();
    let send = || env.export.send("a", Cursor::new(b"small"));
    *env.sink.script.lock().unwrap() = vec![SendError::Rejected(507)];
    assert_eq!(send().await, Err(ExportError::Rejected(507)));
    *env.sink.script.lock().unwrap() = vec![SendError::Retryable { after: None }; 3];
    assert_eq!(send().await, Err(ExportError::Unreachable));
    // An empty source is an export too.
    let empty = env.export.send("b", tokio::io::empty()).await.unwrap();
    assert_eq!((empty.parts, env.sent()), (1, 1));
    let nowhere = env.export.clone().tmp_dir(env.dir.join("missing"));
    let error = nowhere.send("c", tokio::io::empty()).await;
    assert_eq!(error, Err(ExportError::Io));
    env.finish();
}

#[tokio::test]
async fn an_export_that_is_dropped_lets_go_of_a_source_that_is_silent() {
    let env = Env::new();
    let (mut writer, reader) = tokio::io::duplex(16);
    let export = env.export.clone();
    let running = tokio::spawn(async move { export.send("a", reader).await });
    writer.write_all(&[7; 64]).await.unwrap();
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());
    // Nothing more is written, and the other end still closes once the blocking task has let go of it.
    let mut end = [0];
    let closed = tokio::time::timeout(Duration::from_secs(10), writer.read(&mut end)).await;
    assert_eq!(closed.expect("the source is still held").unwrap(), 0);
    assert_eq!(env.sent(), 0);
    env.finish();
}
