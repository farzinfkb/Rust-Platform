//! The dump step behind a trait (tests need no `pg_dump` binary) and the process runner.

use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use crate::config::DbTarget;

#[derive(Debug, PartialEq, Eq)]
pub enum DumpError {
    /// The binary could not be started (missing, not executable).
    Spawn,
    /// Non-zero exit (`None` when killed by a signal).
    Failed(Option<i32>),
    Timeout,
    /// Writing the output failed (disk full, ...).
    Write,
}

/// Produces the plain dump bytes into `sink`. Blocking: the pipeline runs it on a blocking
/// thread. `pg_dump` is the production implementation.
pub trait Dumper: Send + Sync + 'static {
    fn dump(&self, sink: &mut dyn Write) -> Result<(), DumpError>;
}

/// `pg_dump --format=custom --compress=0` as a child process. The connection comes from the
/// `PG*` environment (password in `PGPASSWORD`, never an argument), a hard timeout kills the
/// child, and its stderr is discarded (only the exit code is reported). `BACKUP_PG_DUMP` must
/// name `pg_dump` itself or a wrapper that `exec`s it: the kill reaches the direct child only.
pub struct PgDump {
    binary: String,
    target: DbTarget,
    timeout: Duration,
}

impl PgDump {
    pub fn new(binary: impl Into<String>, target: DbTarget, timeout: Duration) -> Self {
        PgDump {
            binary: binary.into(),
            target,
            timeout,
        }
    }
}

/// Variables the child inherits: finding and running the binary, locale, and libpq's own settings
/// (`PGPASSFILE`, `PGSSLROOTCERT`, ...).
fn inherited(name: &str) -> bool {
    matches!(
        name,
        "PATH" | "HOME" | "USER" | "TZ" | "TMPDIR" | "LANG" | "LD_LIBRARY_PATH"
    ) || name.starts_with("LC_")
        || name.starts_with("PG")
}

impl Dumper for PgDump {
    fn dump(&self, sink: &mut dyn Write) -> Result<(), DumpError> {
        let mut cmd = Command::new(&self.binary);
        // Compression happens once, in the pipeline (gzip), not twice.
        cmd.args(["--format=custom", "--compress=0", "--no-password"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            // The server's environment holds every other secret of the app: the child gets only
            // what `pg_dump` needs.
            .env_clear()
            .envs(std::env::vars_os().filter(|(k, _)| k.to_str().is_some_and(inherited)));
        for (k, v) in self.target.env() {
            cmd.env(k, v);
        }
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
            std::thread::spawn(move || {
                // `Err(Timeout)` = nobody said done in time; a sender dropped or a message = done.
                if done_rx.recv_timeout(timeout) == Err(mpsc::RecvTimeoutError::Timeout) {
                    timed_out.store(true, Ordering::SeqCst);
                    if let Ok(mut c) = child.lock() {
                        let _ = c.kill();
                    }
                }
            })
        };
        let mut buf = vec![0u8; 64 * 1024];
        let mut write_failed = false;
        let mut read_failed = false;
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
        let _ = done_tx.send(());
        let _ = watchdog.join();
        let status = child
            .lock()
            .map_err(|_| DumpError::Spawn)?
            .wait()
            .map_err(|_| DumpError::Spawn)?;
        if timed_out.load(Ordering::SeqCst) {
            return Err(DumpError::Timeout);
        }
        if write_failed {
            return Err(DumpError::Write);
        }
        if status.success() && !read_failed {
            Ok(())
        } else {
            Err(DumpError::Failed(status.code()))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn script(body: &str) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("bk-fake-{}", kit_db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pg_dump");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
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
            script("echo \"ARGS:$*\"; echo \"PW:$PGPASSWORD DB:$PGDATABASE PORT:$PGPORT\"");
        let mut out = Vec::new();
        PgDump::new(bin, target(), Duration::from_secs(10))
            .dump(&mut out)
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        let args = text.lines().next().unwrap();
        assert!(args.contains("--format=custom") && args.contains("--compress=0"));
        assert!(!args.contains("s3cret") && !args.contains("appdb"));
        assert!(text.contains("PW:s3cret DB:appdb PORT:25432"));
        cleanup(&dir);
    }

    #[test]
    fn the_child_does_not_inherit_the_servers_environment() {
        // cargo sets CARGO_* for every test process: a stand-in for the app's own secrets.
        assert!(std::env::vars().any(|(k, _)| k.starts_with("CARGO")));
        let (dir, bin) = script("env");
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
}
