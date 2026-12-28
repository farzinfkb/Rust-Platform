//! Where the parts of an encrypted file go, and how they get there.

use std::{fs::File, sync::Arc, time::Duration};

use async_trait::async_trait;

use crate::pipeline::{part_count, read_part};

/// One file to deliver.
pub struct Document {
    /// Name the file gets. It goes unescaped into a multipart header, so it must not contain quotes or
    /// line breaks.
    pub file_name: String,
    /// Message text shown with the file, where the destination has such a thing.
    pub caption: String,
    /// The part. Each attempt gets one read anew from the temp file and nobody else holds it, so a sink
    /// can take it out of the `Arc` without a copy.
    pub bytes: Arc<Vec<u8>>,
}

/// Why a part was not delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// Worth trying again (network, 5xx, 429, a success that is not the destination's answer); `after` is
    /// the wait it asks for when given.
    Retryable {
        /// The wait of a 429 answer; `None` if there was none.
        after: Option<Duration>,
    },
    /// Refused for good (bad token, chat unknown, bot blocked, file too large, no space left).
    ///
    /// Holds the HTTP status, or for Telegram the `error_code` from a 2xx body; 0 if the request could
    /// not be built. [`DropboxBackup`](crate::DropboxBackup) says which ones it has.
    Rejected(u16),
}

/// Where the parts go: [`TelegramBackup`](crate::TelegramBackup), [`DropboxBackup`](crate::DropboxBackup), or
/// one of your own. Tests use a recorder.
#[async_trait]
pub trait DocumentSink: Send + Sync + 'static {
    /// Makes one attempt to deliver `doc`; retrying is the caller's job.
    ///
    /// # Errors
    ///
    /// See [`SendError`].
    async fn send(&self, doc: Document) -> Result<(), SendError>;
}

/// Longest wait between two attempts, whatever the destination asks for.
const MAX_WAIT: Duration = Duration::from_secs(60);

/// Why the parts did not all arrive.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DeliveryError {
    /// The temp file could not be read.
    Io,
    /// A part was still undelivered after all attempts.
    Unreachable,
    Rejected(u16),
}

/// How a file is split and sent.
#[derive(Clone)]
pub(crate) struct Delivery {
    pub sink: Arc<dyn DocumentSink>,
    pub part_bytes: u64,
    /// Sends per part.
    pub attempts: u32,
    pub retry_base: Duration,
}

impl Delivery {
    /// Sends the `size` bytes of `file` in parts and returns their number. `name` gives a part its file name
    /// and caption, from its number (from 1) and how many there are.
    pub(crate) async fn deliver(
        &self,
        file: &Arc<File>,
        size: u64,
        name: impl Fn(u64, u64) -> (String, String) + Send + Sync,
    ) -> Result<u64, DeliveryError> {
        let count = part_count(size, self.part_bytes);
        for index in 0..count {
            let named = name(index + 1, count);
            self.send_part(file, size, index, &named).await?;
        }
        Ok(count)
    }

    /// Tries one part up to `attempts` times; waits as long as the destination asks for (at most
    /// [`MAX_WAIT`]), or an exponential backoff from `retry_base`.
    async fn send_part(
        &self,
        file: &Arc<File>,
        size: u64,
        index: u64,
        (file_name, caption): &(String, String),
    ) -> Result<(), DeliveryError> {
        let attempts = self.attempts.max(1);
        let mut wait = self.retry_base;
        for attempt in 1..=attempts {
            // Read for every attempt: a copy kept for the next one would double the memory of a part.
            let (file, part_bytes) = (file.clone(), self.part_bytes);
            let bytes =
                tokio::task::spawn_blocking(move || read_part(&file, index, part_bytes, size))
                    .await
                    .map_err(|_| DeliveryError::Io)?
                    .map_err(|_| DeliveryError::Io)?;
            let doc = Document {
                file_name: file_name.clone(),
                caption: caption.clone(),
                bytes: Arc::new(bytes),
            };
            match self.sink.send(doc).await {
                Ok(()) => return Ok(()),
                Err(SendError::Rejected(status)) => {
                    tracing::warn!(status, "part of an encrypted file refused");
                    return Err(DeliveryError::Rejected(status));
                }
                Err(SendError::Retryable { .. }) if attempt == attempts => break,
                Err(SendError::Retryable { after }) => {
                    tracing::debug!(attempt, "part of an encrypted file not delivered; retrying");
                    tokio::time::sleep(after.unwrap_or(wait).min(MAX_WAIT)).await;
                    wait = wait.saturating_mul(2);
                }
            }
        }
        Err(DeliveryError::Unreachable)
    }
}
