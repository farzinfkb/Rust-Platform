#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    io::{Read, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    extract::{Path, Request},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::post,
};
use http_body_util::BodyExt;
use kit_api::{Api, Principal};
use kit_db::testing::TestDb;
use kit_egress::{Egress, EgressConfig, Secret};
use kit_jobs::JobError;
use mod_backup::{
    Backup, BackupError, Document, DocumentSink, DumpError, Dumper, SendError, TelegramBackup,
};
use serde_json::Value;
use tower::ServiceExt;

// ---- Telegram against a mock ------------------------------------------------------------

type Seen = Arc<Mutex<Vec<(String, Vec<u8>, Option<String>)>>>;

/// Mock Bot API answering every sendDocument with `status`; records (token path, body, content type).
async fn mock(status: u16, body: &'static str) -> (String, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    let handler =
        move |Path(bot): Path<String>, headers: HeaderMap, body_bytes: axum::body::Bytes| {
            let s = s.clone();
            async move {
                s.lock().unwrap().push((
                    bot,
                    body_bytes.to_vec(),
                    headers
                        .get("content-type")
                        .map(|v| v.to_str().unwrap().to_owned()),
                ));
                (StatusCode::from_u16(status).unwrap(), body)
            }
        };
    let app = Router::new().route("/{bot}/sendDocument", post(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

fn telegram(base: String) -> TelegramBackup {
    TelegramBackup::new(
        Arc::new(Egress::new(EgressConfig::default()).unwrap()),
        Secret::new("123456:SECRET-token"),
        "-1001234567",
        base,
    )
}

fn doc() -> Document {
    Document {
        file_name: "db-staging-20261214T0100Z.dump.gz.age.part001".into(),
        caption: "db backup staging 2026-12-14\npart 1/1\nsha256 abc".into(),
        bytes: Arc::new(vec![0, 1, 2, 255, 13, 10, 45, 45, 7]),
    }
}

#[tokio::test]
async fn telegram_send_document_goes_to_the_bot_with_chat_caption_and_file() {
    let (base, seen) = mock(200, r#"{"ok":true}"#).await;
    telegram(base).send(doc()).await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "bot123456:SECRET-token");
    let ct = seen[0].2.as_deref().unwrap();
    assert!(ct.starts_with("multipart/form-data; boundary="));
    let body = &seen[0].1;
    let text = String::from_utf8_lossy(body);
    assert!(text.contains("name=\"chat_id\"\r\n\r\n-1001234567\r\n"));
    assert!(text.contains(
        "name=\"caption\"\r\n\r\ndb backup staging 2026-12-14\npart 1/1\nsha256 abc\r\n"
    ));
    assert!(text.contains("filename=\"db-staging-20261214T0100Z.dump.gz.age.part001\""));
    let file = doc().bytes;
    assert!(body.windows(file.len()).any(|w| w == file.as_slice()));
    // The token travels in the path only.
    assert!(!text.contains("SECRET-token"));
}

#[tokio::test]
async fn telegram_errors_are_classified_and_never_echo_the_token() {
    let (base, _) = mock(429, r#"{"ok":false,"parameters":{"retry_after":4}}"#).await;
    let e = telegram(base).send(doc()).await.unwrap_err();
    assert_eq!(
        e,
        SendError::Retryable {
            after: Some(Duration::from_secs(4))
        }
    );
    let (base, _) = mock(502, "").await;
    assert!(matches!(
        telegram(base).send(doc()).await.unwrap_err(),
        SendError::Retryable { after: None }
    ));
    let (base, _) = mock(401, r#"{"ok":false}"#).await;
    let e = telegram(base).send(doc()).await.unwrap_err();
    assert_eq!(e, SendError::Rejected(401));
    assert!(!format!("{e:?}").contains("SECRET"));
    // Nothing listens there: unreachable, retryable.
    let e = telegram("http://127.0.0.1:1".into())
        .send(doc())
        .await
        .unwrap_err();
    assert!(matches!(e, SendError::Retryable { .. }));
}

// ---- The whole run with a fake dump ---------------------------------------------------------

struct FakeDump(Vec<u8>);
impl Dumper for FakeDump {
    fn dump(&self, sink: &mut dyn Write) -> Result<(), DumpError> {
        sink.write_all(&self.0).map_err(|_| DumpError::Write)
    }
}

struct BrokenDump(DumpError);
impl Dumper for BrokenDump {
    fn dump(&self, sink: &mut dyn Write) -> Result<(), DumpError> {
        let _ = sink.write_all(b"partial");
        Err(match self.0 {
            DumpError::Spawn => DumpError::Spawn,
            DumpError::Timeout => DumpError::Timeout,
            _ => DumpError::Failed(Some(1)),
        })
    }
}

#[derive(Default)]
struct Recorder {
    docs: Mutex<Vec<(String, String, Vec<u8>)>>,
    /// Errors to return before accepting.
    script: Mutex<Vec<SendError>>,
    attempts: Mutex<u32>,
}

#[async_trait]
impl DocumentSink for Recorder {
    async fn send(&self, doc: Document) -> Result<(), SendError> {
        *self.attempts.lock().unwrap() += 1;
        {
            let mut script = self.script.lock().unwrap();
            if !script.is_empty() {
                return Err(script.remove(0));
            }
        }
        self.docs
            .lock()
            .unwrap()
            .push((doc.file_name, doc.caption, doc.bytes.to_vec()));
        Ok(())
    }
}

fn tmp_dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("bk-it-{}", kit_db::new_id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct Env {
    t: TestDb,
    dir: PathBuf,
    rec: Arc<Recorder>,
    id: age::x25519::Identity,
    backup: Backup,
}

impl Env {
    async fn new(dumper: Arc<dyn Dumper>, part_bytes: u64) -> Env {
        let t = TestDb::new(&[&mod_backup::MIGRATIONS]).await;
        let dir = tmp_dir();
        let rec = Arc::new(Recorder::default());
        let id = age::x25519::Identity::generate();
        let backup = Backup::new(t.db().clone())
            .with_parts(
                dumper,
                rec.clone(),
                id.to_public(),
                "staging",
                dir.clone(),
                2,
            )
            .with_limits(part_bytes, 3, Duration::from_millis(1));
        Env {
            t,
            dir,
            rec,
            id,
            backup,
        }
    }

    fn leftovers(&self) -> usize {
        std::fs::read_dir(&self.dir).unwrap().count()
    }

    async fn rows(&self) -> Vec<(String, Option<i32>, Option<String>, Option<String>)> {
        kit_db::sqlx::query_as(
            "SELECT status, parts, sha256, error_code FROM backup.runs ORDER BY started_at",
        )
        .fetch_all(self.t.db().pool())
        .await
        .unwrap()
    }
}

fn plain() -> Vec<u8> {
    // Not trivially compressible, so the encrypted file spans several small parts.
    let mut x: u32 = 12345;
    (0..40_000)
        .map(|_| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (x >> 16) as u8
        })
        .collect()
}

fn decrypt_parts(id: &age::x25519::Identity, parts: &[Vec<u8>]) -> Vec<u8> {
    let joined: Vec<u8> = parts.concat();
    let d = age::Decryptor::new(std::io::Cursor::new(joined)).unwrap();
    let mut r = d
        .decrypt(std::iter::once(id as &dyn age::Identity))
        .unwrap();
    let mut gz = Vec::new();
    r.read_to_end(&mut gz).unwrap();
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(&gz[..])
        .read_to_end(&mut out)
        .unwrap();
    out
}

#[tokio::test]
async fn a_run_splits_encrypts_sends_every_part_and_records_it() {
    let data = plain();
    let env = Env::new(Arc::new(FakeDump(data.clone())), 10_000).await;
    let report = env.backup.run_job().await.unwrap().unwrap();
    assert!(report.parts >= 4, "{} parts", report.parts);

    let docs = env.rec.docs.lock().unwrap().clone();
    assert_eq!(docs.len() as u64, report.parts);
    let n = docs.len();
    for (i, (name, caption, bytes)) in docs.iter().enumerate() {
        assert!(bytes.len() <= 10_000);
        assert!(name.starts_with("db-staging-") && name.ends_with(&format!(".part{:03}", i + 1)));
        assert!(caption.contains(&format!("part {}/{n}", i + 1)));
        assert!(caption.contains(&format!("sha256 {}", report.sha256)));
        assert!(caption.contains("staging"));
    }
    // cat of the parts is the age file: decrypt, gunzip, same dump.
    let parts: Vec<Vec<u8>> = docs.iter().map(|d| d.2.clone()).collect();
    assert_eq!(decrypt_parts(&env.id, &parts), data);
    // The checksum is of the whole encrypted file.
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(parts.concat());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, report.sha256);
    assert_eq!(report.size_bytes as usize, parts.concat().len());

    let rows = env.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "ok");
    assert_eq!(rows[0].1, Some(i32::try_from(n).unwrap()));
    assert_eq!(rows[0].2.as_deref(), Some(report.sha256.as_str()));
    assert_eq!(env.leftovers(), 0, "the temp file is deleted");
}

#[tokio::test]
async fn a_part_is_retried_and_a_transient_failure_does_not_fail_the_run() {
    let env = Env::new(Arc::new(FakeDump(b"small".to_vec())), 1_000_000).await;
    *env.rec.script.lock().unwrap() = vec![
        SendError::Retryable { after: None },
        SendError::Retryable {
            after: Some(Duration::from_millis(1)),
        },
    ];
    let r = env.backup.run_job().await.unwrap().unwrap();
    assert_eq!(r.parts, 1);
    assert_eq!(*env.rec.attempts.lock().unwrap(), 3);
    assert_eq!(env.rows().await[0].0, "ok");
}

#[tokio::test]
async fn exhausted_retries_fail_the_run_with_a_code_and_retry_the_job() {
    let env = Env::new(Arc::new(FakeDump(b"small".to_vec())), 1_000_000).await;
    *env.rec.script.lock().unwrap() = vec![SendError::Retryable { after: None }; 5];
    let e = env.backup.run_job().await.unwrap_err();
    assert!(matches!(e, JobError::Retry(ref m) if m == BackupError::TelegramUnreachable.code()));
    assert_eq!(*env.rec.attempts.lock().unwrap(), 3);
    let rows = env.rows().await;
    assert_eq!(
        (rows[0].0.as_str(), rows[0].3.as_deref()),
        ("failed", Some("telegram_unreachable"))
    );
    assert_eq!(env.leftovers(), 0);
}

#[tokio::test]
async fn a_refusal_is_fatal_and_not_retried() {
    let env = Env::new(Arc::new(FakeDump(b"small".to_vec())), 1_000_000).await;
    *env.rec.script.lock().unwrap() = vec![SendError::Rejected(401)];
    let e = env.backup.run_job().await.unwrap_err();
    assert!(matches!(e, JobError::Fatal(_)));
    assert_eq!(*env.rec.attempts.lock().unwrap(), 1);
    assert_eq!(env.rows().await[0].3.as_deref(), Some("telegram_rejected"));
}

#[tokio::test]
async fn a_failed_dump_sends_nothing_and_leaves_no_file() {
    let env = Env::new(Arc::new(BrokenDump(DumpError::Failed(Some(1)))), 1_000).await;
    let e = env.backup.run_job().await.unwrap_err();
    assert!(matches!(e, JobError::Retry(ref m) if m == "dump_failed"));
    assert!(env.rec.docs.lock().unwrap().is_empty());
    assert_eq!(env.rows().await[0].3.as_deref(), Some("dump_failed"));
    assert_eq!(env.leftovers(), 0);

    let env = Env::new(Arc::new(BrokenDump(DumpError::Spawn)), 1_000).await;
    assert!(matches!(
        env.backup.run_job().await.unwrap_err(),
        JobError::Fatal(_)
    ));
    let env = Env::new(Arc::new(BrokenDump(DumpError::Timeout)), 1_000).await;
    assert!(matches!(
        env.backup.run_job().await.unwrap_err(),
        JobError::Retry(ref m) if m == "dump_timeout"
    ));
}

#[tokio::test]
async fn off_mode_is_a_no_op() {
    let t = TestDb::new(&[&mod_backup::MIGRATIONS]).await;
    let backup = Backup::new(t.db().clone());
    assert!(!backup.enabled());
    assert!(backup.cron().is_none());
    assert!(backup.run_job().await.unwrap().is_none());
    let n: i64 = kit_db::sqlx::query_scalar("SELECT count(*) FROM backup.runs")
        .fetch_one(t.db().pool())
        .await
        .unwrap();
    assert_eq!(n, 0);
    // Wiring from absent settings is the same off state, and needs no usable DATABASE_URL.
    let egress = Arc::new(Egress::new(EgressConfig::default()).unwrap());
    let off = Backup::from_settings(t.db().clone(), None, "not a url", egress).unwrap();
    assert!(!off.enabled());
}

#[tokio::test]
async fn the_daily_cron_follows_the_configured_hour() {
    let env = Env::new(Arc::new(FakeDump(vec![])), 1_000).await;
    assert_eq!(env.backup.cron().as_deref(), Some("0 2 * * *"));
}

// ---- The staff endpoint -----------------------------------------------------------------

fn router(backup: &Backup, perms: &[&str]) -> Router {
    let principal = Principal {
        user_id: Some(kit_db::Uuid::from_u128(100).to_string()),
        permissions: perms.iter().map(|s| (*s).to_owned()).collect(),
        ..Default::default()
    };
    Api::<Backup>::new()
        .module(mod_backup::routes())
        .router()
        .layer(middleware::from_fn(move |mut req: Request, next: Next| {
            let p = principal.clone();
            async move {
                req.extensions_mut().insert(p);
                Ok::<Response, std::convert::Infallible>(next.run(req).await)
            }
        }))
        .layer(middleware::from_fn(kit_http::i18n::localize))
        .with_state(backup.clone())
}

async fn get(app: &Router) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::get("/api/v1/admin/backups")
                .header(header::ACCEPT, "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn staff_list_needs_settings_manage_and_shows_the_runs() {
    let env = Env::new(Arc::new(FakeDump(plain())), 10_000).await;
    env.backup.run_job().await.unwrap();
    *env.rec.script.lock().unwrap() = vec![SendError::Rejected(400)];
    env.backup.run_job().await.unwrap_err();

    let (status, _) = get(&router(&env.backup, &["settings.view"])).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body) = get(&router(&env.backup, &["settings.manage"])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], true);
    assert_eq!(body["hour_utc"], 2);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    // Newest first: the failed run, then the good one.
    assert_eq!(items[0]["status"], "failed");
    assert_eq!(items[0]["error_code"], "telegram_rejected");
    assert_eq!(items[1]["status"], "ok");
    assert!(items[1]["parts"].as_i64().unwrap() >= 2);
    assert_eq!(items[1]["sha256"].as_str().unwrap().len(), 64);
    // No secret-looking field exists in the view.
    let text = body.to_string();
    assert!(!text.contains("token") && !text.contains("chat"));

    // Off: enabled false, empty list.
    let off = Backup::new(env.t.db().clone());
    let off_body = get(&router(&off, &["settings.manage"])).await.1;
    assert_eq!(off_body["enabled"], false);
    assert!(off_body["hour_utc"].is_null());
}
