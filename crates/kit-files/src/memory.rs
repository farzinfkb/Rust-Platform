use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};

use crate::key::FileKey;
use crate::range::ByteRange;
use crate::store::{ByteStream, FileBody, FileStore, StoreError, Stored, body_of};

/// Keeps files in the memory of this process: for tests.
#[derive(Debug, Default)]
pub struct MemoryStore {
    files: Mutex<HashMap<FileKey, Bytes>>,
}

impl MemoryStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of files in it.
    pub fn count(&self) -> usize {
        self.with(|files| files.len())
    }

    fn with<T>(&self, work: impl FnOnce(&mut HashMap<FileKey, Bytes>) -> T) -> T {
        work(&mut self.files.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[async_trait]
impl FileStore for MemoryStore {
    async fn put(
        &self,
        key: &FileKey,
        mut body: ByteStream,
        max_bytes: u64,
    ) -> Result<Stored, StoreError> {
        if self.with(|files| files.contains_key(key)) {
            return Err(StoreError::Exists);
        }
        let mut all = BytesMut::new();
        while let Some(chunk) = body.next().await {
            all.extend_from_slice(&chunk.map_err(StoreError::Source)?);
            if all.len() as u64 > max_bytes {
                return Err(StoreError::TooLarge);
            }
        }
        let stored = Stored::new(all.len() as u64, Sha256::digest(&all).into());
        self.with(|files| {
            if files.contains_key(key) {
                return Err(StoreError::Exists);
            }
            files.insert(key.clone(), all.freeze());
            Ok(stored)
        })
    }

    async fn get(
        &self,
        key: &FileKey,
        range: Option<ByteRange>,
    ) -> Result<Option<FileBody>, StoreError> {
        let Some(file) = self.with(|files| files.get(key).cloned()) else {
            return Ok(None);
        };
        let size = file.len() as u64;
        let part = match range {
            None => file,
            Some(range) => {
                let range = range.within(size).ok_or(StoreError::NoSuchPart)?;
                let from = usize::try_from(range.start).map_err(|_| StoreError::NoSuchPart)?;
                let len = usize::try_from(range.len()).map_err(|_| StoreError::NoSuchPart)?;
                file.slice(from..from + len)
            }
        };
        Ok(Some(FileBody::new(size, body_of(part))))
    }

    async fn size(&self, key: &FileKey) -> Result<Option<u64>, StoreError> {
        Ok(self.with(|files| files.get(key).map(|f| f.len() as u64)))
    }

    async fn delete(&self, key: &FileKey) -> Result<(), StoreError> {
        self.with(|files| files.remove(key));
        Ok(())
    }
}
