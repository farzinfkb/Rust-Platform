//! The backup run: record, dump, encrypt, split, send, record the outcome.

use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_jobs::{CancellationToken, JobError};
use tokio::task::JoinHandle;

use crate::dump::DumpError;
use crate::model::BackupRun;
use crate::pipeline::{PipelineError, TempFile, encrypt_dump, part_count, read_part, temp_files};
use crate::telegram::{Document, SendError};
use crate::{Active, Backup};

/// Why a run failed. Codes are stored and shown to staff; they carry no tool output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupError {
    /// `pg_dump` could not be run.
    DumpUnavailable,
    /// `pg_dump` did not succeed, or its output could not be read.
    DumpFailed,
    /// `pg_dump` exceeded its time limit and was killed.
    DumpTimeout,
    /// Compressing, encrypting or finishing the encrypted file failed.
    Encrypt,
    /// Creating, writing or reading the temp file failed, or a blocking task did.
    Io,
    /// The run could not be locked or recorded in the database, or lost its lock on the way.
    Db,
    /// Another run is going, on this server or another one. Nothing was recorded.
    Running,
    /// A part was still undelivered after all attempts.
    TelegramUnreachable,
    /// Telegram refused a part for good.
    TelegramRejected,
}

impl BackupError {
    /// Stable identifier stored in `backup.runs.error_code` (except `backup_running`, which has no
    /// record of its own) and used as the job's error message.
    pub fn code(self) -> &'static str {
        match self {
            Self::DumpUnavailable => "dump_unavailable",
            Self::DumpFailed => "dump_failed",
            Self::DumpTimeout => "dump_timeout",
            Self::Encrypt => "encrypt_failed",
            Self::Io => "io_failed",
            Self::Db => "db_failed",
            Self::Running => "backup_running",
            Self::TelegramUnreachable => "telegram_unreachable",
            Self::TelegramRejected => "telegram_rejected",
        }
    }

    /// A configuration or tooling problem a retry cannot fix, or a database that has outgrown the time
    /// limit: the job dies visibly (dead-job alert) instead of repeating the dump.
    pub fn fatal(self) -> bool {
        matches!(
            self,
            Self::DumpUnavailable | Self::DumpTimeout | Self::Encrypt | Self::TelegramRejected
        )
    }
}

/// Advisory lock key of a running backup (the ASCII bytes of `kitbakup`).
const RUN_LOCK: i64 = 0x6b69_7462_616b_7570;

/// How often a run makes sure that it still holds its lock.
const LOCK_CHECK: Duration = Duration::from_secs(5);

/// How long the database may take to answer that. Together less than the 35 seconds after which the server
/// gives the lock of a holder it cannot reach to somebody else.
const LOCK_ANSWER: Duration = Duration::from_secs(15);

/// Returns once the session that holds the run lock is gone, or does not answer within `answer`.
async fn lock_lost(lock: &mut sqlx::PgConnection, every: Duration, answer: Duration) {
    loop {
        tokio::time::sleep(every).await;
        let ping = kit_db::sqlx::Connection::ping(&mut *lock);
        if !matches!(tokio::time::timeout(answer, ping).await, Ok(Ok(()))) {
            return;
        }
    }
}

/// Stored error code of a run whose process or job ended before it could record an outcome.
const INTERRUPTED: &str = "interrupted";

/// Settles the record of a run that is dropped half-way: nobody else does before the next run, a day
/// later. When the process ends as well, that next run still does.
struct Unsettled {
    pool: sqlx::PgPool,
    id: Uuid,
    armed: bool,
}

impl Drop for Unsettled {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (pool, id) = (self.pool.clone(), self.id);
        runtime.spawn(async move {
            let marked = sqlx::query(
                "UPDATE backup.runs SET status = 'failed', finished_at = now(), error_code = $2
                 WHERE id = $1 AND status = 'running'",
            )
            .bind(id)
            .bind(INTERRUPTED)
            .execute(&pool)
            .await;
            match marked {
                Ok(done) if done.rows_affected() == 0 => {}
                Ok(_) => tracing::warn!("database backup stopped before its end"),
                Err(e) => tracing::warn!(error = %kit_db::Redacted(&e), "stopped backup run could not be marked"),
            }
        });
    }
}

/// What a finished run produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReport {
    /// Id of the row in `backup.runs`.
    pub id: Uuid,
    /// Size of the encrypted file in bytes, before splitting.
    pub size_bytes: u64,
    /// Number of documents sent, at least 1.
    pub parts: u64,
    /// Lowercase hex SHA-256 of the whole encrypted file.
    pub sha256: String,
}

impl Backup {
    /// The scheduled job (`backup.run`). Off: a no-op (`None`). A failed run is recorded and the job
    /// fails (retry with backoff, or dead for a problem a retry cannot fix). While another run is
    /// in progress, on any server, the job fails with a retry too: that run may belong to a server
    /// that died, and then a job that ended well would hide a day without a backup.
    ///
    /// # Errors
    ///
    /// A [`JobError`] whose message is a [`BackupError::code`]; fatal if [`BackupError::fatal`].
    pub async fn run_job(&self) -> Result<Option<RunReport>, JobError> {
        self.run_now().await.map_err(|e| {
            if e.fatal() {
                JobError::fatal(e.code())
            } else {
                JobError::retry(e.code())
            }
        })
    }

    /// One run, now, outside the job queue; `None` when the backup is off. Takes as long as the dump
    /// and the uploads do. Dropping the future stops it and records it as `interrupted`.
    ///
    /// # Errors
    ///
    /// [`BackupError::Running`] at once while another run is in progress, on any server; otherwise
    /// why the run failed.
    pub async fn run_now(&self) -> Result<Option<RunReport>, BackupError> {
        let Some(active) = &self.0.active else {
            tracing::debug!("database backup is off; job skipped");
            return Ok(None);
        };
        // Held by a connection of its own until the run ends, so a crash releases it as well.
        let mut lock = match self.lock_run().await {
            Ok(Some(l)) => l,
            Ok(None) => {
                tracing::info!("another database backup is running");
                return Err(BackupError::Running);
            }
            Err(e) => {
                tracing::warn!(error = %kit_db::Redacted(&e), "backup lock could not be taken");
                return Err(BackupError::Db);
            }
        };
        self.settle_interrupted(active).await;
        let result = self.run_active(active, &mut lock).await;
        let closing = async {
            // The server notices a closed connection only a moment later, and until then the next run is refused.
            sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(RUN_LOCK)
                .execute(&mut lock)
                .await?;
            kit_db::sqlx::Connection::close(lock).await
        };
        if !matches!(tokio::time::timeout(LOCK_ANSWER, closing).await, Ok(Ok(()))) {
            tracing::warn!("backup lock connection not closed cleanly");
        }
        result.map(Some)
    }

    /// The run lock, as the connection that holds it; `None` when another run has it.
    ///
    /// The server notices a holder that vanished without closing the connection only by keepalives, by
    /// default after two hours. These make it about 35 seconds: less than the lease of the holder's
    /// job, and less than the retries of a job that waits for the lock. A Unix socket ignores them.
    async fn lock_run(&self) -> Result<Option<sqlx::PgConnection>, sqlx::Error> {
        let mut conn = self.0.db.pool().acquire().await?.detach();
        sqlx::query(
            "SELECT set_config('tcp_keepalives_idle', '15', false),
                    set_config('tcp_keepalives_interval', '5', false),
                    set_config('tcp_keepalives_count', '4', false),
                    set_config('idle_session_timeout', '0', false)",
        )
        .execute(&mut conn)
        .await?;
        let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(RUN_LOCK)
            .fetch_one(&mut conn)
            .await?;
        Ok(free.then_some(conn))
    }

    /// Cleans up after runs that were cut off. Call it with the run lock held: no run is alive then,
    /// so a `running` row is stale. Problems are logged and do not stop the new run.
    async fn settle_interrupted(&self, a: &Active) {
        let pool = self.0.db.pool();
        let marked = sqlx::query(
            "UPDATE backup.runs SET status = 'failed', finished_at = now(), error_code = $1
             WHERE status = 'running'",
        )
        .bind(INTERRUPTED)
        .execute(pool)
        .await;
        match marked {
            Ok(r) if r.rows_affected() > 0 => {
                tracing::warn!(
                    runs = r.rows_affected(),
                    "interrupted backup runs marked failed"
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %kit_db::Redacted(&e), "interrupted backup runs could not be marked")
            }
        }
        let dir = a.tmp_dir.clone();
        let files = match tokio::task::spawn_blocking(move || temp_files(&dir)).await {
            Ok(Ok(files)) if files.is_empty() => return,
            Ok(Ok(files)) => files,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "backup temp directory could not be read");
                return;
            }
            Err(_) => return,
        };
        // The directory may be shared with an instance on another database, whose run may be going:
        // only files of runs recorded here are ours to delete.
        let ids: Vec<Uuid> = files.iter().map(|(id, _)| *id).collect();
        let ours: Vec<Uuid> = match sqlx::query_scalar(
            "SELECT id FROM backup.runs WHERE id = ANY($1) AND status <> 'running'",
        )
        .bind(&ids)
        .fetch_all(pool)
        .await
        {
            Ok(ours) => ours,
            Err(e) => {
                tracing::warn!(error = %kit_db::Redacted(&e), "old backup temp files could not be looked up");
                return;
            }
        };
        let removed = tokio::task::spawn_blocking(move || {
            for (_, path) in files.into_iter().filter(|(id, _)| ours.contains(id)) {
                match std::fs::remove_file(&path) {
                    Ok(()) => tracing::info!("temp file of an interrupted backup deleted"),
                    Err(e) => {
                        tracing::warn!(error = %e, "old backup temp file could not be deleted");
                    }
                }
            }
        });
        if removed.await.is_err() {
            tracing::warn!("old backup temp files could not be deleted");
        }
    }

    async fn run_active(
        &self,
        a: &Active,
        lock: &mut sqlx::PgConnection,
    ) -> Result<RunReport, BackupError> {
        let pool = self.0.db.pool();
        let id = kit_db::new_id();
        let started = Utc::now();
        let mut unsettled = Unsettled {
            pool: pool.clone(),
            id,
            armed: true,
        };
        sqlx::query("INSERT INTO backup.runs (id, started_at, status) VALUES ($1, $2, 'running')")
            .bind(id)
            .bind(started)
            .execute(pool)
            .await
            .map_err(|_| BackupError::Db)?;
        // Without the lock another server may start a dump and take this run for a dead one: stop.
        // Dropping the run kills the dump and deletes the temp file.
        let outcome = tokio::select! {
            done = execute(a, id, started) => done,
            () = lock_lost(lock, LOCK_CHECK, LOCK_ANSWER) => {
                tracing::warn!("backup lock lost; the run stops");
                Err(BackupError::Db)
            }
        };
        let recorded =
            match &outcome {
                Ok(r) => sqlx::query(
                    "UPDATE backup.runs SET status = 'ok', finished_at = now(), size_bytes = $2,
                            parts = $3, sha256 = $4 WHERE id = $1 AND status = 'running'",
                )
                .bind(id)
                .bind(i64::try_from(r.size_bytes).unwrap_or(i64::MAX))
                .bind(i32::try_from(r.parts).unwrap_or(i32::MAX))
                .bind(&r.sha256)
                .execute(pool)
                .await,
                Err(e) => sqlx::query(
                    "UPDATE backup.runs SET status = 'failed', finished_at = now(), error_code = $2
                     WHERE id = $1 AND status = 'running'",
                )
                .bind(id)
                .bind(e.code())
                .execute(pool)
                .await,
            };
        unsettled.armed = false;
        match recorded {
            Ok(r) if r.rows_affected() == 0 => {
                tracing::warn!("another backup run has already settled the record of this one");
            }
            Ok(_) => {}
            Err(_) => tracing::error!("backup run record could not be updated"),
        }
        match &outcome {
            Ok(r) => tracing::info!(
                size_bytes = r.size_bytes,
                parts = r.parts,
                "database backup sent"
            ),
            Err(e) => tracing::warn!(code = e.code(), "database backup failed"),
        }
        outcome
    }

    /// Most recent runs, newest first.
    ///
    /// # Errors
    ///
    /// If the query fails, which includes a negative `limit`.
    pub async fn list_runs(&self, limit: i64) -> Result<Vec<BackupRun>, sqlx::Error> {
        sqlx::query_as::<_, BackupRun>(
            "SELECT id, started_at, finished_at, status, size_bytes, parts, sha256, error_code
             FROM backup.runs ORDER BY started_at DESC, id DESC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(self.0.db.pool())
        .await
    }
}

async fn execute(a: &Active, id: Uuid, started: DateTime<Utc>) -> Result<RunReport, BackupError> {
    let dir = a.tmp_dir.clone();
    let (tmp, file) =
        tokio::task::spawn_blocking(move || TempFile::create(&dir, &id.simple().to_string()))
            .await
            .map_err(|_| BackupError::Io)?
            .map_err(|_| BackupError::Io)?;
    let result = dump_and_send(a, id, started, tmp.path(), file).await;
    // Deleting a file of gigabytes takes a good part of a second. A run that is dropped does it on the
    // spot, because the process may be about to end.
    if tokio::task::spawn_blocking(move || drop(tmp))
        .await
        .is_err()
    {
        tracing::warn!("backup temp file could not be removed");
    }
    result
}

async fn dump_and_send(
    a: &Active,
    id: Uuid,
    started: DateTime<Utc>,
    path: &Path,
    file: File,
) -> Result<RunReport, BackupError> {
    let (size, sha256) = {
        let (dumper, recipient) = (a.dumper.clone(), a.recipient.clone());
        // A blocking task outlives an aborted job, which also frees the run lock: the guard stops
        // the dump when this future is dropped.
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || {
            encrypt_dump(dumper.as_ref(), &recipient, file, &cancel)
        })
        .await
        .map_err(|_| BackupError::Io)?
        .map_err(run_error)?
    };
    let n = part_count(size, a.part_bytes);
    let stamp = started.format("%Y%m%dT%H%MZ");
    let date = started.format("%Y-%m-%d");
    for i in 0..n {
        // Read for every attempt: a copy kept for the next one would double the memory of a part.
        let read = || {
            let (path, part_bytes) = (path.to_owned(), a.part_bytes);
            tokio::task::spawn_blocking(move || read_part(&path, i, part_bytes, size))
        };
        let doc = |bytes| Document {
            file_name: format!("db-{}-{stamp}.dump.gz.age.part{:03}", a.instance, i + 1),
            // Date, part and the checksum of the whole encrypted file: nothing else.
            caption: format!(
                "db backup {} {date}\npart {}/{n}\nsha256 {sha256}",
                a.instance,
                i + 1
            ),
            bytes: Arc::new(bytes),
        };
        send_with_retries(a, read, doc).await?;
    }
    Ok(RunReport {
        id,
        size_bytes: size,
        parts: n,
        sha256,
    })
}

fn run_error(e: PipelineError) -> BackupError {
    match e {
        PipelineError::Dump(DumpError::Spawn) => BackupError::DumpUnavailable,
        PipelineError::Dump(DumpError::Timeout) => BackupError::DumpTimeout,
        PipelineError::Dump(DumpError::Failed(exit_code)) => {
            // The code is all there is: the tool's own output may hold data.
            tracing::warn!(?exit_code, "database dump failed");
            BackupError::DumpFailed
        }
        PipelineError::Encrypt => BackupError::Encrypt,
        PipelineError::Dump(DumpError::Write) | PipelineError::Io => BackupError::Io,
    }
}

/// Tries one part up to `attempts` times; waits Telegram's `retry_after` (at most 60 s) or an
/// exponential backoff from `retry_base`.
async fn send_with_retries(
    a: &Active,
    read: impl Fn() -> JoinHandle<std::io::Result<Vec<u8>>>,
    doc: impl Fn(Vec<u8>) -> Document,
) -> Result<(), BackupError> {
    let mut wait = a.retry_base;
    for attempt in 1..=a.attempts.max(1) {
        let bytes = read()
            .await
            .map_err(|_| BackupError::Io)?
            .map_err(|_| BackupError::Io)?;
        match a.sink.send(doc(bytes)).await {
            Ok(()) => return Ok(()),
            Err(SendError::Rejected(status)) => {
                tracing::warn!(status, "backup part refused by Telegram");
                return Err(BackupError::TelegramRejected);
            }
            Err(SendError::Retryable { after }) => {
                if attempt == a.attempts.max(1) {
                    break;
                }
                let pause = after.unwrap_or(wait).min(Duration::from_secs(60));
                tracing::debug!(attempt, "backup part not delivered; retrying");
                tokio::time::sleep(pause).await;
                wait = wait.saturating_mul(2);
            }
        }
    }
    Err(BackupError::TelegramUnreachable)
}

pub(crate) fn tmp_dir(configured: Option<&str>) -> PathBuf {
    configured.map_or_else(std::env::temp_dir, PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit_db::testing::TestDb;

    #[tokio::test]
    async fn the_server_soon_notices_a_lock_holder_that_vanished() {
        let t = TestDb::new(&[&crate::MIGRATIONS]).await;
        let backup = Backup::new(t.db().clone());
        let mut lock = backup.lock_run().await.unwrap().unwrap();
        let (tcp, idle, interval, count): (bool, String, String, String) = sqlx::query_as(
            "SELECT inet_client_addr() IS NOT NULL, current_setting('tcp_keepalives_idle'),
                    current_setting('tcp_keepalives_interval'),
                    current_setting('tcp_keepalives_count')",
        )
        .fetch_one(&mut lock)
        .await
        .unwrap();
        if tcp {
            assert_eq!([idle, interval, count], ["15", "5", "4"]);
        }
        assert!(backup.lock_run().await.unwrap().is_none());
        // Gone with its connection.
        kit_db::sqlx::Connection::close(lock).await.unwrap();
        assert!(backup.lock_run().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_lock_connection_that_goes_silent_counts_as_lost() {
        let t = TestDb::new(&[]).await;
        let proxy = kit_db::testing::SilentProxy::start(&t.connect_options()).await;
        let through = proxy.route(t.connect_options());
        let mut lock = <sqlx::PgConnection as kit_db::sqlx::Connection>::connect_with(&through)
            .await
            .unwrap();
        let (every, answer) = (Duration::from_millis(50), Duration::from_millis(500));
        let lost = lock_lost(&mut lock, every, answer);
        tokio::pin!(lost);
        let early = tokio::time::timeout(Duration::from_secs(1), &mut lost).await;
        assert!(early.is_err(), "it answers");
        proxy.silence();
        tokio::time::timeout(Duration::from_secs(5), lost)
            .await
            .expect("noticed");
        t.cleanup().await;
    }
}
