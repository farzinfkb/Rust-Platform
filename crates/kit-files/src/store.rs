use std::io;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt, stream};

use crate::key::FileKey;
use crate::range::ByteRange;

/// The bytes of a file as they come. An error ends it.
pub type ByteStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

/// A [`ByteStream`] of bytes that are in memory already.
pub fn body_of(bytes: impl Into<Bytes>) -> ByteStream {
    let bytes = bytes.into();
    Box::pin(stream::once(async move { Ok(bytes) }))
}

/// What a store knows of a file it has just taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stored {
    /// Its size in bytes.
    pub size: u64,
    /// The SHA-256 of its bytes.
    pub sha256: [u8; 32],
}

impl Stored {
    /// For stores of your own.
    pub fn new(size: u64, sha256: [u8; 32]) -> Self {
        Self { size, sha256 }
    }
}

/// A file, or a part of one, that is being read.
#[non_exhaustive]
pub struct FileBody {
    /// Size of the whole file in bytes, also if only a part is read.
    pub size: u64,
    /// The bytes asked for.
    pub stream: ByteStream,
}

impl FileBody {
    /// For stores of your own.
    pub fn new(size: u64, stream: ByteStream) -> Self {
        Self { size, stream }
    }

    /// Reads all of it into memory.
    ///
    /// # Errors
    /// [`StoreError::TooLarge`] if there are more than `max_bytes`, or the store failed while reading.
    pub async fn read(mut self, max_bytes: usize) -> Result<Bytes, StoreError> {
        let mut all = BytesMut::new();
        while let Some(chunk) = self.stream.next().await {
            let chunk = chunk.map_err(StoreError::Backend)?;
            if chunk.len() > max_bytes - all.len() {
                return Err(StoreError::TooLarge);
            }
            all.extend_from_slice(&chunk);
        }
        Ok(all.freeze())
    }
}

/// Why a store did not do what it was asked for. No message has a key in it.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// The file has more bytes than allowed.
    #[error("the file is larger than allowed")]
    TooLarge,
    /// There is a file with this key already.
    #[error("a file with this key exists already")]
    Exists,
    /// The part asked for is not in the file.
    #[error("the file has no such part")]
    NoSuchPart,
    /// The stream that was to be stored broke off, for instance because the person who uploads has gone.
    #[error("the source of the file failed")]
    Source(#[source] io::Error),
    /// The disk or the service behind the store failed.
    #[error("the file store failed")]
    Backend(#[source] io::Error),
}

/// Keeps files under keys. All stores behave the same; the tests of this crate say how.
///
/// Do not give a key to another file after its deletion: a download that is continued would mix the two.
#[async_trait]
pub trait FileStore: Send + Sync {
    /// Stores `body` as a new file and returns its size and hash. It is there whole or not at all: if the source fails, has
    /// more than `max_bytes`, or the future is dropped, nothing is left. A future dropped at the very end may still store it.
    /// A key that is taken is refused before anything is read, if it was taken by then.
    ///
    /// It waits for the source as long as that takes. A source that others control needs a time limit of its own.
    ///
    /// # Errors
    /// [`StoreError::TooLarge`], [`StoreError::Exists`], [`StoreError::Source`] or [`StoreError::Backend`]. After the last
    /// one ask for the size, or use a new key: a store that is far away may have the file and not have been able to say so.
    async fn put(
        &self,
        key: &FileKey,
        body: ByteStream,
        max_bytes: u64,
    ) -> Result<Stored, StoreError>;

    /// The file, or the part `range` of it, whose end is cut to the size of the file; `None` if there is no such file.
    ///
    /// # Errors
    /// [`StoreError::NoSuchPart`] or [`StoreError::Backend`].
    async fn get(
        &self,
        key: &FileKey,
        range: Option<ByteRange>,
    ) -> Result<Option<FileBody>, StoreError>;

    /// Size in bytes without reading it; `None` if there is no such file.
    ///
    /// # Errors
    /// [`StoreError::Backend`].
    async fn size(&self, key: &FileKey) -> Result<Option<u64>, StoreError>;

    /// Removes the file. One that is not there counts as removed.
    ///
    /// # Errors
    /// [`StoreError::Backend`]: the file may still be there.
    async fn delete(&self, key: &FileKey) -> Result<(), StoreError>;

    /// Removes what is left of files whose process died while they arrived, if their last bytes came more than `older_than`
    /// ago, and returns their number. For a clean-up now and then. The default is for stores where nothing can be left.
    ///
    /// # Errors
    /// [`StoreError::Backend`].
    async fn remove_leftovers(&self, older_than: Duration) -> Result<u64, StoreError> {
        let _ = older_than;
        Ok(0)
    }
}
