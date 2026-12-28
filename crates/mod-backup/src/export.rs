//! Data of the application's choice, encrypted and sent like a backup.

use std::{fs::File, io::Write, path::PathBuf, sync::Arc, time::Duration};

use kit_jobs::CancellationToken;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::runtime::Handle;

use crate::dump::DumpError;
use crate::pipeline::{self, PipelineError, TempFile, encrypt};
use crate::sink::{Delivery, DeliveryError, DocumentSink};
use crate::{MAX_PART_BYTES, SEND_ATTEMPTS, SEND_RETRY_BASE};

/// Longest name of an export.
pub const MAX_EXPORT_NAME: usize = 100;

/// How much is read from the source at once.
const BLOCK: usize = 64 * 1024;

/// Why an export did not arrive as a whole. Parts that did stay at the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExportError {
    /// The name is empty, longer than [`MAX_EXPORT_NAME`], begins with a dot, or has something else than ASCII letters,
    /// digits, `-`, `_` and `.` in it.
    InvalidName,
    /// The source failed. Nothing was sent.
    Source,
    /// Compressing or encrypting failed. Nothing was sent.
    Encrypt,
    /// The temp file could not be written or read, such as on a full disk. Also when the source panics.
    Io,
    /// A part was still undelivered after all attempts.
    Unreachable,
    /// The destination refused a part for good, with the status of
    /// [`SendError::Rejected`](crate::SendError::Rejected).
    Rejected(u16),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName => f.write_str("the name of the export is not valid"),
            Self::Source => f.write_str("the data of the export could not be read"),
            Self::Encrypt => f.write_str("the export could not be encrypted"),
            Self::Io => f.write_str("the temp file of the export could not be written or read"),
            Self::Unreachable => f.write_str("the destination of the export cannot be reached"),
            Self::Rejected(status) => {
                write!(f, "the destination refused the export with status {status}")
            }
        }
    }
}

impl std::error::Error for ExportError {}

/// What was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExportReport {
    /// Size of the encrypted file in bytes, before splitting.
    pub size_bytes: u64,
    /// Number of files sent, at least 1.
    pub parts: u64,
    /// Lowercase hex SHA-256 of the whole encrypted file. Keep it: not every destination shows it.
    pub sha256: String,
}

/// Compresses, encrypts, splits and sends what the application reads, such as the rows of one customer to that customer's
/// own storage. The steps are those of a [`Backup`](crate::Backup), and so is getting the data back: see the crate's
/// `README.md`.
///
/// It keeps no records and takes no lock. Which data belongs in an export, when it runs, and the token and key of the
/// receiver are the application's.
///
/// ```no_run
/// # async fn example(
/// #     egress: std::sync::Arc<kit_egress::Egress>, token: kit_egress::Secret, key: age::x25519::Recipient,
/// #     rows: tokio::fs::File,
/// # ) -> Result<(), mod_backup::ExportError> {
/// // A token that lasts for the whole export; otherwise an `AccessToken` of your own.
/// use mod_backup::{DROPBOX_BASE_URL, DropboxBackup, EncryptedExport};
///
/// let sink = DropboxBackup::new(egress, token, "/Exports", DROPBOX_BASE_URL);
/// let export = EncryptedExport::new(std::sync::Arc::new(sink), key);
/// let sent = export.send("orders-20261229T010000Z.jsonl", rows).await?;
/// println!("{} parts, sha256 {}", sent.parts, sent.sha256);
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
#[must_use = "nothing is sent before `send`"]
pub struct EncryptedExport {
    delivery: Delivery,
    recipient: age::x25519::Recipient,
    tmp_dir: PathBuf,
}

impl EncryptedExport {
    /// Only the owner of the private key that belongs to `recipient` can read what is sent.
    pub fn new(sink: Arc<dyn DocumentSink>, recipient: age::x25519::Recipient) -> Self {
        EncryptedExport {
            delivery: Delivery {
                sink,
                part_bytes: pipeline::DEFAULT_PART_BYTES,
                attempts: SEND_ATTEMPTS,
                retry_base: SEND_RETRY_BASE,
            },
            recipient,
            tmp_dir: std::env::temp_dir(),
        }
    }

    /// Where the encrypted file lies until it is sent. It needs room for the whole file. Default: the system's directory
    /// for temp files.
    pub fn tmp_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.tmp_dir = dir.into();
        self
    }

    /// Largest part, at most [`MAX_PART_BYTES`]. One part at a time is in memory. Default 20 MB.
    pub fn part_bytes(mut self, bytes: u64) -> Self {
        self.delivery.part_bytes = bytes.clamp(1, MAX_PART_BYTES);
        self
    }

    /// How often a part is sent before the export fails, and the wait before the second time, which doubles. Default 4
    /// and 3 seconds.
    pub fn retries(mut self, attempts: u32, wait: Duration) -> Self {
        self.delivery.attempts = attempts;
        self.delivery.retry_base = wait;
        self
    }

    /// Reads `source` to its end and sends it as `<name>.gz.age.part001` and so on. Nothing leaves before all of it is
    /// read and encrypted, so a source that fails sends nothing.
    ///
    /// Each export needs a name of its own, also one that is tried again: the same data is another file each time it is
    /// encrypted. Dropping the future stops it.
    ///
    /// # Errors
    ///
    /// See [`ExportError`].
    pub async fn send(
        &self,
        name: &str,
        source: impl AsyncRead + Send + Unpin + 'static,
    ) -> Result<ExportReport, ExportError> {
        if !is_name(name) {
            return Err(ExportError::InvalidName);
        }
        let (dir, recipient) = (self.tmp_dir.clone(), self.recipient.clone());
        let runtime = Handle::current();
        // A blocking task outlives a future that is dropped: the guard stops it.
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let encrypted = tokio::task::spawn_blocking(move || {
            let id = kit_db::new_id().simple().to_string();
            let (tmp, file) = TempFile::create(&dir, &id).map_err(|_| ExportError::Io)?;
            // Without a name the file goes with its last handle, also when the process is killed: there is no record by
            // which a later run could find it. Elsewhere an open file keeps its name.
            let tmp = if cfg!(unix) {
                drop(tmp);
                None
            } else {
                Some(tmp)
            };
            let done = encrypt(
                |sink| copy(&runtime, source, sink, &cancel),
                &recipient,
                &file,
                &cancel,
            );
            let (size, sha256) = done.map_err(export_error)?;
            Ok::<_, ExportError>((Arc::new(file), tmp, size, sha256))
        });
        let (file, tmp, size, sha256) = encrypted.await.map_err(|_| ExportError::Io)??;
        let named = |part, count| {
            (
                format!("{name}.gz.age.part{part:03}"),
                format!("{name}\npart {part}/{count}\nsha256 {sha256}"),
            )
        };
        let sent = self.delivery.deliver(&file, size, named).await;
        // To give back the space of a large file takes a moment.
        let closed = tokio::task::spawn_blocking(move || close(file, tmp));
        if closed.await.is_err() {
            tracing::warn!("temp file of an export could not be removed");
        }
        let parts = sent.map_err(|error| match error {
            DeliveryError::Io => ExportError::Io,
            DeliveryError::Unreachable => ExportError::Unreachable,
            DeliveryError::Rejected(status) => ExportError::Rejected(status),
        })?;
        tracing::info!(size_bytes = size, parts, "encrypted export sent");
        Ok(ExportReport {
            size_bytes: size,
            parts,
            sha256,
        })
    }
}

/// The handle goes first: not every system removes a file that is open.
fn close(file: Arc<File>, tmp: Option<TempFile>) {
    drop(file);
    drop(tmp);
}

/// A name safe in a path, in a header and in a shell.
fn is_name(name: &str) -> bool {
    (1..=MAX_EXPORT_NAME).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Reads an async source on a blocking thread, until its end or until `cancel`.
fn copy(
    runtime: &Handle,
    mut source: impl AsyncRead + Unpin,
    sink: &mut dyn Write,
    cancel: &CancellationToken,
) -> Result<(), DumpError> {
    let mut block = vec![0; BLOCK];
    loop {
        let read = runtime.block_on(async {
            tokio::select! {
                () = cancel.cancelled() => Err(DumpError::Failed(None)),
                read = source.read(&mut block) => read.map_err(|error| {
                    // Its text may hold data.
                    tracing::warn!(kind = ?error.kind(), "the source of an export failed");
                    DumpError::Failed(None)
                }),
            }
        })?;
        if read == 0 {
            return Ok(());
        }
        sink.write_all(&block[..read])
            .map_err(|_| DumpError::Write)?;
    }
}

fn export_error(error: PipelineError) -> ExportError {
    match error {
        PipelineError::Dump(DumpError::Write) | PipelineError::Io => ExportError::Io,
        PipelineError::Dump(_) => ExportError::Source,
        PipelineError::Encrypt => ExportError::Encrypt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_safe_in_a_path_and_a_header() {
        for good in [
            "a",
            "orders-20261229T010000Z.jsonl",
            "A_1",
            &"n".repeat(100),
        ] {
            assert!(is_name(good), "{good}");
        }
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "a/b",
            "a\\b",
            "a b",
            "a\"b",
            "a\r\nb",
            "سفارش",
            &"n".repeat(101),
        ] {
            assert!(!is_name(bad), "{bad}");
        }
    }
}
