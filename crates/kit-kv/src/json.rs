use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{KeyValue, Result};

/// JSON helpers on every [`KeyValue`].
#[async_trait]
pub trait KeyValueJson: KeyValue {
    /// Reads a live entry as JSON.
    ///
    /// # Errors
    /// [`crate::KvError::Json`] if the stored value is not JSON of type `T` (for a cache,
    /// usually worth treating as a miss); otherwise as [`KeyValue::get`].
    async fn get_json<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        match self.get(key).await? {
            Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Stores a value as JSON, to expire after `ttl`.
    ///
    /// # Errors
    /// [`crate::KvError::Json`] if `value` cannot be serialized; otherwise as
    /// [`KeyValue::set_for`].
    async fn set_json_for<T: Serialize + Sync>(
        &self,
        key: &str,
        value: &T,
        ttl: Duration,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        self.set_for(key, &bytes, ttl).await
    }
}

impl<K: KeyValue + ?Sized> KeyValueJson for K {}
