//! The backup run: record, dump, encrypt, split, send, record the outcome.

use std::{path::PathBuf, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use kit_db::Uuid;
use kit_jobs::JobError;

use crate::dump::DumpError;
use crate::model::BackupRun;
use crate::pipeline::{PipelineError, TempFile, encrypt_dump, part_count, read_part, sha256_file};
use crate::telegram::{Document, SendError};
use crate::{Active, Backup};

/// Why a run failed. Codes are stored and shown to staff; they carry no tool output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupError {
    DumpUnavailable,
    DumpFailed,
    DumpTimeout,
    Encrypt,
    Io,
    Db,
    TelegramUnreachable,
    TelegramRejected,
}

impl BackupError {
    pub fn code(self) -> &'static str {
        match self {
            Self::DumpUnavailable => "dump_unavailable",
            Self::DumpFailed => "dump_failed",
            Self::DumpTimeout => "dump_timeout",
            Self::Encrypt => "encrypt_failed",
            Self::Io => "io_failed",
            Self::Db => "db_failed",
            Self::TelegramUnreachable => "telegram_unreachable",
            Self::TelegramRejected => "telegram_rejected",
        }
    }

    /// A configuration or tooling problem a retry cannot fix: the job dies visibly (dead-job
    /// alert) instead of repeating the dump.
    pub fn fatal(self) -> bool {
        matches!(
            self,
            Self::DumpUnavailable | Self::Encrypt | Self::TelegramRejected
        )
    }
}

/// What a finished run produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReport {
    pub id: Uuid,
    pub size_bytes: u64,
    pub parts: u64,
    pub sha256: String,
}

impl Backup {
    /// The scheduled job (`backup.run`). Off: a no-op. A failed run is recorded and the job
    /// fails (retry with backoff, or dead for a problem a retry cannot fix).
    pub async fn run_job(&self) -> Result<Option<RunReport>, JobError> {
        let Some(active) = &self.0.active else {
            tracing::debug!("database backup is off; job skipped");
            return Ok(None);
        };
        match self.run_active(active).await {
            Ok(report) => Ok(Some(report)),
            Err(e) if e.fatal() => Err(JobError::fatal(e.code())),
            Err(e) => Err(JobError::retry(e.code())),
        }
    }

    pub(crate) async fn run_active(&self, a: &Active) -> Result<RunReport, BackupError> {
        let pool = self.0.db.pool();
        let id = kit_db::new_id();
        let started = Utc::now();
        sqlx::query("INSERT INTO backup.runs (id, started_at, status) VALUES ($1, $2, 'running')")
            .bind(id)
            .bind(started)
            .execute(pool)
            .await
            .map_err(|_| BackupError::Db)?;
        let outcome = execute(a, id, started).await;
        let recorded =
            match &outcome {
                Ok(r) => sqlx::query(
                    "UPDATE backup.runs SET status = 'ok', finished_at = now(), size_bytes = $2,
                            parts = $3, sha256 = $4 WHERE id = $1",
                )
                .bind(id)
                .bind(i64::try_from(r.size_bytes).unwrap_or(i64::MAX))
                .bind(i32::try_from(r.parts).unwrap_or(i32::MAX))
                .bind(&r.sha256)
                .execute(pool)
                .await,
                Err(e) => sqlx::query(
                    "UPDATE backup.runs SET status = 'failed', finished_at = now(), error_code = $2
                     WHERE id = $1",
                )
                .bind(id)
                .bind(e.code())
                .execute(pool)
                .await,
            };
        if recorded.is_err() {
            tracing::error!("backup run record could not be updated");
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
    let (tmp, file) =
        TempFile::create(&a.tmp_dir, &id.simple().to_string()).map_err(|_| BackupError::Io)?;
    let size = {
        let (dumper, recipient) = (a.dumper.clone(), a.recipient.clone());
        tokio::task::spawn_blocking(move || encrypt_dump(dumper.as_ref(), &recipient, file))
            .await
            .map_err(|_| BackupError::Io)?
            .map_err(|e| match e {
                PipelineError::Dump(DumpError::Spawn) => BackupError::DumpUnavailable,
                PipelineError::Dump(DumpError::Timeout) => BackupError::DumpTimeout,
                PipelineError::Dump(DumpError::Failed(_)) => BackupError::DumpFailed,
                PipelineError::Dump(DumpError::Write) => BackupError::Io,
                PipelineError::Encrypt => BackupError::Encrypt,
            })?
    };
    let path = tmp.path().to_owned();
    let sha256 = {
        let path = path.clone();
        tokio::task::spawn_blocking(move || sha256_file(&path))
            .await
            .map_err(|_| BackupError::Io)?
            .map_err(|_| BackupError::Io)?
    };
    let n = part_count(size, a.part_bytes);
    let stamp = started.format("%Y%m%dT%H%MZ");
    let date = started.format("%Y-%m-%d");
    for i in 0..n {
        let bytes = Arc::new({
            let (path, part_bytes) = (path.clone(), a.part_bytes);
            tokio::task::spawn_blocking(move || read_part(&path, i, part_bytes, size))
                .await
                .map_err(|_| BackupError::Io)?
                .map_err(|_| BackupError::Io)?
        });
        let doc = || Document {
            file_name: format!("db-{}-{stamp}.dump.gz.age.part{:03}", a.instance, i + 1),
            // Date, part and the checksum of the whole encrypted file: nothing else.
            caption: format!(
                "db backup {} {date}\npart {}/{n}\nsha256 {sha256}",
                a.instance,
                i + 1
            ),
            bytes: bytes.clone(),
        };
        send_with_retries(a, doc).await?;
    }
    drop(tmp);
    Ok(RunReport {
        id,
        size_bytes: size,
        parts: n,
        sha256,
    })
}

/// Tries one part up to `attempts` times; waits Telegram's `retry_after` (at most 60 s) or an
/// exponential backoff from `retry_base`.
async fn send_with_retries(a: &Active, doc: impl Fn() -> Document) -> Result<(), BackupError> {
    let mut wait = a.retry_base;
    for attempt in 1..=a.attempts.max(1) {
        match a.sink.send(doc()).await {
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
