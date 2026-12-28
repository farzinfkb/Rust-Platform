//! Backup runs with a fake dump and Telegram, and the staff list.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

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
    Backup, BackupError, BackupSettings, DbTarget, Document, DocumentSink, DumpError, Dumper,
    PgDump, SendError, TelegramBackup,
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
        file_name: "db-staging-20261214T010000Z.dump.gz.age.part001".into(),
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
    assert!(text.contains("filename=\"db-staging-20261214T010000Z.dump.gz.age.part001\""));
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
        let stamp = name.strip_prefix("db-staging-").unwrap();
        let (stamp, rest) = stamp.split_once('.').unwrap();
        // With the seconds: a second run in the same minute has other names.
        assert!(
            chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%SZ").is_ok()
                && stamp.len() == "20261214T010000Z".len(),
            "{stamp}"
        );
        assert_eq!(rest, format!("dump.gz.age.part{:03}", i + 1));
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
        JobError::Fatal(ref m) if m == "dump_timeout"
    ));
}

#[tokio::test]
async fn a_second_run_fails_with_a_retry_while_one_is_going() {
    /// Tells when it started and waits to be let go.
    struct SlowDump(
        std::sync::mpsc::SyncSender<()>,
        Mutex<std::sync::mpsc::Receiver<()>>,
    );
    impl Dumper for SlowDump {
        fn dump(&self, sink: &mut dyn Write) -> Result<(), DumpError> {
            // Nobody listens any more in the last run.
            let _ = self.0.send(());
            self.1.lock().unwrap().recv().unwrap();
            sink.write_all(b"dump").map_err(|_| DumpError::Write)
        }
    }
    let (started, on_start) = std::sync::mpsc::sync_channel(2);
    let (go, gate) = std::sync::mpsc::channel();
    let env = Env::new(Arc::new(SlowDump(started, Mutex::new(gate))), 10_000).await;
    let first = tokio::spawn({
        let backup = env.backup.clone();
        async move { backup.run_job().await }
    });
    tokio::task::spawn_blocking(move || on_start.recv().unwrap())
        .await
        .unwrap();
    // Not a success: the lock may belong to a server that died.
    let e = env.backup.run_job().await.unwrap_err();
    assert!(matches!(e, JobError::Retry(ref m) if m == "backup_running"));
    let e = env.backup.run_now().await.unwrap_err();
    assert_eq!(e, BackupError::Running);
    assert_eq!(env.rows().await.len(), 1, "only the first run is recorded");
    go.send(()).unwrap();
    assert!(first.await.unwrap().unwrap().is_some());
    // The lock is free again.
    go.send(()).unwrap();
    assert!(env.backup.run_job().await.unwrap().is_some());
}

/// Whether a process with this id exists.
#[cfg(unix)]
fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[cfg(unix)]
async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

/// A `pg_dump` in `bin_dir` that writes nothing for a minute, and the file it puts its process id in.
#[cfg(unix)]
fn silent_dump(bin_dir: &std::path::Path) -> (PgDump, PathBuf) {
    let (bin, pid_file) = (bin_dir.join("pg_dump"), bin_dir.join("pid"));
    // Stays silent, like a dump that waits for a lock.
    let script = format!(
        "#!/bin/sh\necho $$ > '{0}.new'; mv '{0}.new' '{0}'\nexec sleep 60\n",
        pid_file.display()
    );
    // By a process of its own: a child started elsewhere at this moment would inherit our handle, and
    // Linux runs no file that is open for writing.
    let written = std::process::Command::new("sh")
        .args(["-c", r#"printf %s "$2" > "$1" && chmod 755 "$1""#, "sh"])
        .arg(&bin)
        .arg(script)
        .status();
    assert!(written.unwrap().success());
    let target = DbTarget::from_url("postgres://127.0.0.1/none").unwrap();
    let dump = PgDump::new(bin.to_str().unwrap(), target, Duration::from_secs(120));
    (dump, pid_file)
}

#[cfg(unix)]
#[tokio::test]
async fn a_run_that_loses_its_lock_stops() {
    let bin_dir = tmp_dir();
    let (dump, pid_file) = silent_dump(&bin_dir);
    let env = Env::new(Arc::new(dump), 10_000).await;
    let run = tokio::spawn({
        let backup = env.backup.clone();
        async move { backup.run_now().await }
    });
    wait_for("the dump to start", || pid_file.exists()).await;
    let ended: i64 = kit_db::sqlx::query_scalar(
        "SELECT count(*) FROM (
             SELECT pg_terminate_backend(l.pid) FROM pg_locks l JOIN pg_database d ON d.oid = l.database
              WHERE l.locktype = 'advisory' AND d.datname = current_database()) ended",
    )
    .fetch_one(env.t.db().pool())
    .await
    .unwrap();
    assert_eq!(ended, 1);
    assert_eq!(run.await.unwrap().unwrap_err(), BackupError::Db);
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    wait_for("the dump to be killed", || !alive(pid.trim())).await;
    assert_eq!(env.leftovers(), 0);
    let row = env.rows().await.remove(0);
    assert_eq!(
        (row.0.as_str(), row.3.as_deref()),
        ("failed", Some("db_failed"))
    );
    std::fs::remove_dir_all(bin_dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn an_aborted_job_kills_the_dump_and_is_recorded_as_interrupted() {
    let bin_dir = tmp_dir();
    let (dump, pid_file) = silent_dump(&bin_dir);
    let env = Env::new(Arc::new(dump), 10_000).await;

    let job = tokio::spawn({
        let backup = env.backup.clone();
        async move { backup.run_job().await }
    });
    wait_for("the dump to start", || pid_file.exists()).await;
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .to_owned();
    assert!(alive(&pid));
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
    wait_for("the dump to be killed", || !alive(&pid)).await;
    assert_eq!(env.leftovers(), 0);
    // Without waiting for the next run, which may be a day away.
    let mut row = env.rows().await.remove(0);
    for _ in 0..100 {
        if row.0 != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        row = env.rows().await.remove(0);
    }
    assert_eq!(
        (row.0.as_str(), row.3.as_deref()),
        ("failed", Some("interrupted"))
    );

    let again = Backup::new(env.t.db().clone()).with_parts(
        Arc::new(FakeDump(b"dump".to_vec())),
        env.rec.clone(),
        env.id.to_public(),
        "staging",
        env.dir.clone(),
        2,
    );
    // The aborted run's lock goes with its connection, a moment later.
    let mut report = None;
    for _ in 0..100 {
        match again.run_now().await {
            Err(BackupError::Running) => {}
            r => {
                report = r.unwrap();
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(report.is_some());
    let rows = env.rows().await;
    assert_eq!(
        (rows[0].0.as_str(), rows[0].3.as_deref()),
        ("failed", Some("interrupted"))
    );
    assert_eq!(rows[1].0, "ok");
    std::fs::remove_dir_all(bin_dir).unwrap();
}

#[tokio::test]
async fn leftovers_of_a_crash_are_settled_and_nothing_else_is_touched() {
    let env = Env::new(Arc::new(FakeDump(b"dump".to_vec())), 10_000).await;
    let crashed = kit_db::new_id();
    kit_db::sqlx::query(
        "INSERT INTO backup.runs (id, started_at, status)
         VALUES ($1, now() - interval '1 day', 'running')",
    )
    .bind(crashed)
    .execute(env.t.db().pool())
    .await
    .unwrap();
    let own = env.dir.join(format!("backup-{}.age", crashed.simple()));
    // A run of an instance on another database, a similar name, and a directory.
    let foreign = env
        .dir
        .join(format!("backup-{}.age", kit_db::new_id().simple()));
    let similar = env.dir.join(format!("backup-{}.age.bak", crashed.simple()));
    for f in [&own, &foreign, &similar] {
        std::fs::write(f, b"x").unwrap();
    }
    env.backup.run_job().await.unwrap().unwrap();
    assert!(!own.exists());
    assert!(foreign.exists() && similar.exists());
    let rows = env.rows().await;
    assert_eq!(
        (rows[0].0.as_str(), rows[0].3.as_deref()),
        ("failed", Some("interrupted"))
    );
    assert_eq!(rows[1].0, "ok");
}

/// Collects the fields of every event as text.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<String>>);

impl tracing::field::Visit for Log {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        let _ = write!(self.0.lock().unwrap(), "{field}={value:?} ");
    }
}

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn the_exit_code_of_a_failed_dump_is_logged() {
    let env = Env::new(Arc::new(BrokenDump(DumpError::Failed(Some(1)))), 1_000).await;
    let log = Log::default();
    // With one subscriber alive, a line first reached by another test's thread is switched off for all.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let guard = tracing::subscriber::set_default(log.clone());
    env.backup.run_job().await.unwrap_err();
    drop(guard);
    let text = log.0.lock().unwrap().clone();
    assert!(text.contains("exit_code=Some(1)"), "{text}");
}

// ---- The restore procedure of README.md -----------------------------------------------------

#[cfg(unix)]
fn sh(dir: &std::path::Path, vars: &[(&str, &str)], script: &str) {
    let out = std::process::Command::new("sh")
        .args(["-eu", "-c", script])
        .current_dir(dir)
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{script}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Major version of a Postgres client program on `PATH`; `None` if it cannot be run.
#[cfg(unix)]
fn tool_major(tool: &str) -> Option<i32> {
    let out = std::process::Command::new(tool)
        .arg("--version")
        .output()
        .ok()?;
    // `pg_dump (PostgreSQL) 18.7 (Homebrew)`
    let text = String::from_utf8(out.stdout).ok()?;
    let version = text.split(')').nth(1)?.trim_start();
    let digits = version.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok()
}

/// Why the restore test cannot run here; `None` when every program has the server's major version. A
/// newer `pg_restore` can send settings that an older server refuses.
#[cfg(unix)]
async fn missing_tools(db: &kit_db::Db) -> Option<String> {
    let server: i32 =
        kit_db::sqlx::query_scalar("SELECT current_setting('server_version_num')::int / 10000")
            .fetch_one(db.pool())
            .await
            .unwrap();
    ["pg_dump", "pg_restore", "createdb", "dropdb"]
        .into_iter()
        .find_map(|tool| match tool_major(tool) {
            Some(v) if v == server => None,
            Some(v) => Some(format!("{tool} is version {v}, the server {server}")),
            None => Some(format!("{tool} is not on PATH (server version {server})")),
        })
}

/// Steps 1 to 4 with the shell commands of the README; only `age --decrypt` is done by the library.
/// Returns the path of the plain dump.
#[cfg(unix)]
fn unpack(env: &Env, dir: &std::path::Path) -> PathBuf {
    let docs = env.rec.docs.lock().unwrap().clone();
    for (name, _, bytes) in &docs {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    let name = docs[0].0.strip_suffix(".part001").unwrap();
    let sha256 = docs[0].1.rsplit_once("sha256 ").unwrap().1;
    let vars = [("name", name), ("sha256", sha256)];
    sh(
        dir,
        &vars,
        r#"cat "$name".part* > "$name"
           echo "$sha256  $name" | sha256sum -c -"#,
    );
    let file = std::fs::File::open(dir.join(name)).unwrap();
    let mut plain = age::Decryptor::new(std::io::BufReader::new(file))
        .unwrap()
        .decrypt(std::iter::once(&env.id as &dyn age::Identity))
        .unwrap();
    let gz = dir.join(name.strip_suffix(".age").unwrap());
    std::io::copy(&mut plain, &mut std::fs::File::create(gz).unwrap()).unwrap();
    sh(dir, &vars, r#"gunzip "${name%.age}""#);
    dir.join(name.strip_suffix(".gz.age").unwrap())
}

#[cfg(unix)]
#[tokio::test]
async fn the_parts_unpack_with_the_documented_commands() {
    let data = plain();
    // More than nine parts, so the order of the names matters.
    let env = Env::new(Arc::new(FakeDump(data.clone())), 3_000).await;
    assert!(env.backup.run_job().await.unwrap().unwrap().parts > 9);
    let dir = tmp_dir();
    let dump = unpack(&env, &dir);
    assert_eq!(std::fs::read(dump).unwrap(), data);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_real_dump_restores_into_a_scratch_database() {
    let raw =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| kit_db::DEFAULT_DATABASE_URL.to_owned());
    let url_of = |db: &str| {
        let mut url = url::Url::parse(&raw).unwrap();
        url.set_path(db);
        url.to_string()
    };
    let source = TestDb::new(&[&mod_backup::MIGRATIONS]).await;
    if let Some(why) = missing_tools(source.db()).await {
        let required = std::env::var("REQUIRE_PG_TOOLS").is_ok_and(|v| v == "1");
        assert!(!required, "REQUIRE_PG_TOOLS=1, but {why}");
        // Not `eprintln!`: the harness hides that for a test that passes.
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED: a real dump was NOT restored: {why}"
        );
        return;
    }
    kit_db::sqlx::query(
        "INSERT INTO backup.runs (id, status, error_code)
         SELECT gen_random_uuid(), 'failed', 'row ' || i FROM generate_series(1, 5000) i",
    )
    .execute(source.db().pool())
    .await
    .unwrap();
    let from = DbTarget::from_url(&url_of(source.name())).unwrap();
    let dump = PgDump::new("pg_dump", from, Duration::from_secs(60));
    let env = Env::new(Arc::new(dump), 20_000).await;
    env.backup.run_job().await.unwrap().unwrap();

    let dir = tmp_dir();
    let file = unpack(&env, &dir);
    let restored = TestDb::new(&[]).await;
    // Dropped and created anew: the harness database is not empty.
    let name = restored.name().to_owned();
    let to = DbTarget::from_url(&url_of(&name)).unwrap().env();
    let mut vars: Vec<(&str, &str)> = to.iter().map(|(k, v)| (*k, v.as_str())).collect();
    vars.extend([("file", file.to_str().unwrap()), ("db", name.as_str())]);
    restored.db().close().await;
    sh(
        &dir,
        &vars,
        r#"dropdb --force "$db"
           createdb "$db"
           pg_restore --exit-on-error --no-owner --no-privileges --dbname="$db" "$file""#,
    );
    let sum = "SELECT count(*), md5(string_agg(r::text, ',' ORDER BY id)) FROM backup.runs r";
    let want: (i64, String) = kit_db::sqlx::query_as(sum)
        .fetch_one(source.db().pool())
        .await
        .unwrap();
    let db = kit_db::Db::connect(&url_of(&name), 1).await.unwrap();
    let got: (i64, String) = kit_db::sqlx::query_as(sum)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(got.0, 5000);
    assert_eq!(got, want);
    db.close().await;
    std::fs::remove_dir_all(dir).unwrap();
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
async fn settings_turn_the_backup_on_or_say_what_the_url_has_wrong() {
    let t = TestDb::new(&[&mod_backup::MIGRATIONS]).await;
    let egress = Arc::new(Egress::new(EgressConfig::default()).unwrap());
    let from = |url: &str| {
        let settings = BackupSettings {
            bot_token: Secret::new("1:abc"),
            chat_id: "-1001".into(),
            recipient: age::x25519::Identity::generate().to_public(),
            hour_utc: 5,
            timeout_secs: 60,
            part_bytes: 1_000_000,
            pg_dump: "pg_dump".into(),
            tmp_dir: None,
            instance: "staging".into(),
        };
        Backup::from_settings(t.db().clone(), Some(settings), url, egress.clone())
    };
    let on = from("postgres://app:pw@127.0.0.1/app").unwrap();
    assert!(on.enabled());
    assert_eq!(on.cron().as_deref(), Some("0 5 * * *"));
    for query in [
        "no_such_parameter=1",
        "sslrootcert=-----BEGIN%20CERTIFICATE-----",
    ] {
        let url = format!("postgres://app:pw@127.0.0.1/app?{query}");
        let e = from(&url).err().expect(query);
        assert!(!e.contains("pw"), "{e}");
    }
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

#[test]
fn every_documented_example_fits_its_schema() {
    Api::<Backup>::new()
        .module(mod_backup::routes())
        .validate_examples(&kit_api::ApiInfo {
            title: "t",
            version: "1",
            description: "",
        })
        .expect("examples");
}
