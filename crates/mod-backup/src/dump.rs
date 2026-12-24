//! The dump step behind a trait (tests need no `pg_dump` binary) and the process runner.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    io::{Read, Write},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use kit_jobs::CancellationToken;
use sqlx::postgres::PgConnectOptions;

use crate::target::DbTarget;

/// How soon a cancelled dump is noticed.
const CANCEL_POLL: Duration = Duration::from_millis(100);
/// How every custom-format dump begins.
const MAGIC: &[u8] = b"PGDMP";

/// Why a dump could not be produced.
#[derive(Debug, PartialEq, Eq)]
pub enum DumpError {
    /// The binary could not be started (missing, not executable).
    Spawn,
    /// Non-zero exit (`None` when killed by a signal, or when its output could not be read), or exit
    /// 0 with an output that is no dump.
    Failed(Option<i32>),
    /// The dump ran past its time limit and was killed.
    Timeout,
    /// Writing the output failed (disk full, ...).
    Write,
}

/// Produces the plain dump bytes into `sink`. Blocking: the pipeline runs it on a blocking
/// thread. `pg_dump` is the production implementation.
pub trait Dumper: Send + Sync + 'static {
    /// Writes the complete dump to `sink`; on `Err` whatever was written must be discarded.
    ///
    /// # Errors
    ///
    /// See [`DumpError`].
    fn dump(&self, sink: &mut dyn Write) -> Result<(), DumpError>;

    /// [`Dumper::dump`] that also stops soon after `cancel`, with any error. The default only
    /// notices at its next write, which then fails; a dumper that can be silent for long, or that
    /// owns a process, implements this one.
    ///
    /// # Errors
    ///
    /// See [`DumpError`].
    fn dump_until(
        &self,
        sink: &mut dyn Write,
        cancel: &CancellationToken,
    ) -> Result<(), DumpError> {
        let _ = cancel;
        self.dump(sink)
    }
}

/// `pg_dump --format=custom --compress=0` as a child process. The connection comes from the
/// `PG*` environment (password in `PGPASSWORD`, never an argument), a hard timeout or a
/// cancellation kills the child, and its stderr is discarded (only the exit code is reported).
/// `BACKUP_PG_DUMP` must name `pg_dump` itself or a wrapper that `exec`s it: the kill reaches the
/// direct child only. Its output must be a custom-format dump from the first byte on; anything else,
/// also nothing at all, is a failed dump even if the exit code is 0.
///
/// Its major version must be that of the server or newer: an older one refuses with exit code 1, and every
/// run ends with `dump_failed`.
///
/// What `DATABASE_URL` leaves open comes from the same `PG*` variables the app's own connection
/// reads, `PGPASSFILE` and `~/.pgpass` included. Every other `PG*` variable (`PGSERVICE`,
/// `PGTARGETSESSIONATTRS`, `PGCONNECT_TIMEOUT`, ...) is withheld from `pg_dump`: the app does not
/// follow it, and some would lead the dump to another server.
pub struct PgDump {
    binary: String,
    target: DbTarget,
    timeout: Duration,
}

impl PgDump {
    /// `binary` is a path or a name looked up on `PATH`; `timeout` bounds the dump as a whole.
    pub fn new(binary: impl Into<String>, target: DbTarget, timeout: Duration) -> Self {
        PgDump {
            binary: binary.into(),
            target,
            timeout,
        }
    }
}

/// Variables the child inherits: finding and running the binary, locale, and the `PG*` variables
/// that sqlx reads as well.
fn inherited(name: &str) -> bool {
    matches!(
        name,
        "PATH"
            | "HOME"
            | "USER"
            | "TZ"
            | "TMPDIR"
            | "LANG"
            | "LD_LIBRARY_PATH"
            | "PGHOST"
            | "PGHOSTADDR"
            | "PGPORT"
            | "PGUSER"
            | "PGPASSWORD"
            | "PGPASSFILE"
            | "PGDATABASE"
            | "PGSSLMODE"
            | "PGSSLROOTCERT"
            | "PGSSLCERT"
            | "PGSSLKEY"
            | "PGAPPNAME"
            | "PGOPTIONS"
    ) || name.starts_with("LC_")
}

/// The child's whole environment: the inherited part of `vars`, then what `target` sets.
/// `default_host` is where sqlx connects when the URL names no host.
fn child_env(
    vars: impl Iterator<Item = (OsString, OsString)>,
    target: &DbTarget,
    default_host: &str,
) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<OsString, OsString> = vars
        .filter(|(k, _)| k.to_str().is_some_and(inherited))
        .collect();
    let options = env.remove(OsStr::new("PGOPTIONS"));
    // libpq has a default of its own, which can be another server on the same machine.
    env.insert("PGHOST".into(), default_host.into());
    for (k, v) in target.env() {
        env.insert(k.into(), v.into());
    }
    // libpq would prefer the address; sqlx prefers the socket.
    if env
        .get(OsStr::new("PGHOST"))
        .is_some_and(|h| h.as_encoded_bytes().starts_with(b"/"))
    {
        env.remove(OsStr::new("PGHOSTADDR"));
    }
    // sqlx adds the URL's options to the inherited ones.
    if let Some(mut all) = options {
        if let Some(own) = env.get(OsStr::new("PGOPTIONS")) {
            all.push(" ");
            all.push(own);
        }
        env.insert("PGOPTIONS".into(), all);
    }
    env
}

impl Dumper for PgDump {
    fn dump(&self, sink: &mut dyn Write) -> Result<(), DumpError> {
        self.dump_until(sink, &CancellationToken::new())
    }

    fn dump_until(
        &self,
        sink: &mut dyn Write,
        cancel: &CancellationToken,
    ) -> Result<(), DumpError> {
        // The blocking thread may start after the job is gone.
        if cancel.is_cancelled() {
            return Err(DumpError::Failed(None));
        }
        let mut cmd = Command::new(&self.binary);
        // Compression happens once, in the pipeline (gzip), not twice.
        // An UNLOGGED table holds what may be lost: Postgres itself empties it after a crash.
        cmd.args(["--format=custom", "--compress=0", "--no-password"])
            .arg("--no-unlogged-table-data")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            // The server's environment holds every other secret of the app: the child gets only
            // what `pg_dump` needs.
            .env_clear()
            .envs(child_env(
                std::env::vars_os(),
                &self.target,
                PgConnectOptions::new_without_pgpass().get_host(),
            ));
        let spawned = Instant::now();
        let mut child = cmd.spawn().map_err(|_| DumpError::Spawn)?;
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(DumpError::Spawn);
        };
        let child = Arc::new(Mutex::new(child));
        let timed_out = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let watchdog = {
            let (child, timed_out, timeout) = (child.clone(), timed_out.clone(), self.timeout);
            let cancel = cancel.clone();
            let started = Instant::now();
            std::thread::spawn(move || {
                loop {
                    let left = timeout.saturating_sub(started.elapsed());
                    // `Err(Timeout)` = not done yet; a sender dropped or a message = done.
                    if done_rx.recv_timeout(left.min(CANCEL_POLL))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        return;
                    }
                    let late = started.elapsed() >= timeout;
                    if late || cancel.is_cancelled() {
                        timed_out.store(late, Ordering::SeqCst);
                        if let Ok(mut c) = child.lock() {
                            let _ = c.kill();
                        }
                        return;
                    }
                }
            })
        };
        let mut buf = vec![0u8; 64 * 1024];
        let mut write_failed = false;
        let mut read_failed = false;
        let mut head = Vec::with_capacity(MAGIC.len());
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => {
                    // Not an end of file: what arrived so far is no complete dump.
                    read_failed = true;
                    if let Ok(mut c) = child.lock() {
                        let _ = c.kill();
                    }
                    break;
                }
                Ok(n) => {
                    let missing = MAGIC.len() - head.len();
                    head.extend_from_slice(&buf[..n.min(missing)]);
                    if sink.write_all(&buf[..n]).is_err() {
                        write_failed = true;
                        if let Ok(mut c) = child.lock() {
                            let _ = c.kill();
                        }
                        break;
                    }
                }
            }
        }
        // The end of the output is not the end of the process. Asking instead of waiting leaves the child
        // to the watchdog between two looks.
        let status = loop {
            let ended = child
                .lock()
                .map_err(|_| DumpError::Spawn)?
                .try_wait()
                .map_err(|_| DumpError::Spawn)?;
            if let Some(status) = ended {
                break status;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let _ = done_tx.send(());
        let _ = watchdog.join();
        if timed_out.load(Ordering::SeqCst) {
            return Err(DumpError::Timeout);
        }
        if write_failed {
            return Err(DumpError::Write);
        }
        if status.success() && !read_failed && head == MAGIC {
            let took = spawned.elapsed();
            if took > self.timeout / 2 {
                tracing::warn!(
                    seconds = took.as_secs(),
                    limit = self.timeout.as_secs(),
                    "database dump took more than half of its time limit; raise it before a run fails"
                );
            }
            Ok(())
        } else {
            Err(DumpError::Failed(status.code()))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )]
    use super::*;

    fn script(body: &str) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("bk-fake-{}", kit_db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pg_dump");
        // Written by a process of its own. A child that another test starts at this moment would inherit
        // our handle, and Linux runs no file that is open for writing.
        let written = Command::new("sh")
            .args([
                "-c",
                r#"printf '#!/bin/sh\n%s\n' "$2" > "$1" && chmod 755 "$1""#,
                "sh",
            ])
            .arg(&path)
            .arg(body)
            .status();
        assert!(written.unwrap().success());
        let s = path.to_string_lossy().into_owned();
        (dir, s)
    }

    fn target() -> DbTarget {
        DbTarget::from_url("postgres://app:s3cret@127.0.0.1:25432/appdb").unwrap()
    }

    fn cleanup(dir: &std::path::Path) {
        let _ = std::fs::remove_file(dir.join("pg_dump"));
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn password_goes_by_environment_never_by_argument() {
        // Prints its arguments, then the password it received from the environment.
        let (dir, bin) =
            script("echo \"PGDMP ARGS:$*\"; echo \"PW:$PGPASSWORD DB:$PGDATABASE PORT:$PGPORT\"");
        let mut out = Vec::new();
        PgDump::new(bin, target(), Duration::from_secs(10))
            .dump(&mut out)
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        let args = text.lines().next().unwrap();
        assert!(args.contains("--format=custom") && args.contains("--compress=0"));
        assert!(args.contains("--no-unlogged-table-data"));
        assert!(!args.contains("s3cret") && !args.contains("appdb"));
        assert!(text.contains("PW:s3cret DB:appdb PORT:25432"));
        cleanup(&dir);
    }

    #[test]
    fn the_child_does_not_inherit_the_servers_environment() {
        // cargo sets CARGO_* for every test process: a stand-in for the app's own secrets.
        assert!(std::env::vars().any(|(k, _)| k.starts_with("CARGO")));
        let (dir, bin) = script("echo PGDMP; env");
        let mut out = Vec::new();
        PgDump::new(bin, target(), Duration::from_secs(10))
            .dump(&mut out)
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("PGPASSWORD=s3cret") && text.contains("PATH="));
        assert!(!text.contains("CARGO"), "{text}");
        cleanup(&dir);
    }

    #[test]
    fn a_cancelled_dump_kills_the_child_at_once() {
        // Silent, so no write can notice the cancellation.
        let (dir, bin) = script("exec sleep 30");
        let dump = PgDump::new(bin, target(), Duration::from_secs(60));
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            stop.cancel();
        });
        let started = Instant::now();
        let r = dump.dump_until(&mut Vec::new(), &cancel);
        assert_eq!(r, Err(DumpError::Failed(None)));
        assert!(started.elapsed() < Duration::from_secs(10));
        stopper.join().unwrap();
        // Cancelled before it began: nothing is started.
        let missing = PgDump::new("/nonexistent/pg_dump", target(), Duration::from_secs(1));
        assert_eq!(
            missing.dump_until(&mut Vec::new(), &cancel),
            Err(DumpError::Failed(None))
        );
        cleanup(&dir);
    }

    #[test]
    fn only_a_custom_format_dump_counts() {
        for (body, want) in [
            ("exit 0", Err(DumpError::Failed(Some(0)))),
            ("printf PGDM", Err(DumpError::Failed(Some(0)))),
            ("echo 'usage: PGDMP'", Err(DumpError::Failed(Some(0)))),
            ("printf PGDMP; exit 2", Err(DumpError::Failed(Some(2)))),
            // In two pieces, as a pipe may deliver it.
            ("printf PG; sleep 0.2; printf 'DMP and the rest'", Ok(())),
        ] {
            let (dir, bin) = script(body);
            let r = PgDump::new(bin, target(), Duration::from_secs(10)).dump(&mut Vec::new());
            assert_eq!(r, want, "{body}");
            cleanup(&dir);
        }
    }

    /// The `PG*` part of the child's environment as `NAME=value`, sorted.
    fn pg_env(url: &str, inherited: &[(&str, &str)], default_host: &str) -> Vec<String> {
        let vars = inherited.iter().map(|(k, v)| (k.into(), v.into()));
        child_env(vars, &DbTarget::from_url(url).unwrap(), default_host)
            .into_iter()
            .map(|(k, v)| format!("{}={}", k.to_str().unwrap(), v.to_str().unwrap()))
            .filter(|v| v.starts_with("PG"))
            .collect()
    }

    #[test]
    fn variables_the_app_does_not_follow_are_withheld() {
        let foreign = [
            "PGSERVICE",
            "PGSERVICEFILE",
            "PGSYSCONFDIR",
            "PGCLUSTER",
            "PGTARGETSESSIONATTRS",
            "PGLOADBALANCEHOSTS",
            "PGCONNECT_TIMEOUT",
            "PGREQUIREAUTH",
            "PGCHANNELBINDING",
            "PGGSSENCMODE",
            "PGCLIENTENCODING",
            "PGTZ",
        ]
        .map(|k| (k, "x"));
        assert_eq!(
            pg_env("postgres://h/db", &foreign, "h"),
            ["PGDATABASE=db", "PGHOST=h"]
        );
        // What the URL leaves open is read by both; what it says wins.
        let shared = [
            ("PGPORT", "1"),
            ("PGUSER", "u"),
            ("PGPASSFILE", "/p"),
            ("PGHOST", "elsewhere"),
            ("PGHOSTADDR", "10.0.0.1"),
            ("PGDATABASE", "other"),
        ];
        assert_eq!(
            pg_env("postgres://h:5433/db", &shared, "elsewhere"),
            [
                "PGDATABASE=db",
                "PGHOST=h",
                "PGHOSTADDR=10.0.0.1",
                "PGPASSFILE=/p",
                "PGPORT=5433",
                "PGUSER=u"
            ]
        );
    }

    #[test]
    fn an_inherited_address_does_not_replace_a_socket() {
        let addr = [("PGHOSTADDR", "10.0.0.1")];
        let socket = ["PGDATABASE=db", "PGHOST=/run/pg"];
        assert_eq!(
            pg_env("postgres://%2Frun%2Fpg/db", &addr, "localhost"),
            socket
        );
        // The socket sqlx finds by itself when the URL has no host.
        assert_eq!(pg_env("postgres:///db", &addr, "/run/pg"), socket);
    }

    #[test]
    fn inherited_server_options_are_kept_beside_those_of_the_url() {
        let own = [("PGOPTIONS", "-c geqo=off")];
        assert_eq!(
            pg_env("postgres://h/db?options[search_path]=a", &own, "h"),
            [
                "PGDATABASE=db",
                "PGHOST=h",
                "PGOPTIONS=-c geqo=off -c search_path=a"
            ]
        );
        assert_eq!(
            pg_env("postgres://h/db", &own, "h"),
            ["PGDATABASE=db", "PGHOST=h", "PGOPTIONS=-c geqo=off"]
        );
    }

    #[test]
    fn exit_code_timeout_and_missing_binary_are_distinguished() {
        let (dir, bin) = script("exit 3");
        let r = PgDump::new(bin, target(), Duration::from_secs(10)).dump(&mut Vec::new());
        assert_eq!(r, Err(DumpError::Failed(Some(3))));
        cleanup(&dir);

        let (dir, bin) = script("exec sleep 30");
        let started = std::time::Instant::now();
        let r = PgDump::new(bin, target(), Duration::from_millis(300)).dump(&mut Vec::new());
        assert_eq!(r, Err(DumpError::Timeout));
        assert!(started.elapsed() < Duration::from_secs(10));
        cleanup(&dir);

        let r = PgDump::new("/nonexistent/pg_dump", target(), Duration::from_secs(1))
            .dump(&mut Vec::new());
        assert_eq!(r, Err(DumpError::Spawn));
    }

    #[test]
    fn a_child_that_closes_its_output_and_stays_is_timed_out() {
        let (dir, bin) = script("echo PGDMP; exec sleep 30 >&-");
        let started = Instant::now();
        let r = PgDump::new(bin, target(), Duration::from_millis(500)).dump(&mut Vec::new());
        assert_eq!(r, Err(DumpError::Timeout));
        assert!(started.elapsed() < Duration::from_secs(10));
        cleanup(&dir);
    }
}
