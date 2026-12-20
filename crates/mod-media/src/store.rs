//! Object storage access: presigned URLs for browsers, and the server's own HEAD/DELETE calls
//! behind a small trait (tests plug in a fake; production signs requests and sends them through
//! kit-egress). The API server never carries file bytes.

use std::{fmt, sync::Arc, time::Duration};

use async_trait::async_trait;
use chrono::Utc;
use kit_egress::{Egress, Method, Url, header};

use crate::config::MediaConfig;
use crate::purpose::Visibility;
use crate::sigv4::{self, Credentials, Presign};

/// What the storage reports about an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectHead {
    pub size: u64,
    pub content_type: Option<String>,
}

/// A storage failure (unreachable, refused, unexpected status). Carries no URL or key.
#[derive(Debug)]
pub struct StoreError(pub String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

/// The calls the server makes to storage itself.
#[async_trait]
pub trait ObjectStore: Send + Sync {
    /// Size and content type of the object; `None` when it does not exist.
    async fn head(
        &self,
        visibility: Visibility,
        key: &str,
    ) -> Result<Option<ObjectHead>, StoreError>;

    /// Removes the object; a missing object is success.
    async fn delete(&self, visibility: Visibility, key: &str) -> Result<(), StoreError>;

    /// The object's bytes, at most `max_bytes` (a bigger object is an error: the caller already
    /// knows how large the upload may be); `None` when it does not exist. Used by the image
    /// variant job. The default is "not supported" so stores that only serve uploads keep
    /// working.
    async fn get(
        &self,
        _visibility: Visibility,
        _key: &str,
        _max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        Err(StoreError("storage reads are not supported".into()))
    }

    /// Stores `body` under `key` with `content_type` (replacing any object there).
    async fn put(
        &self,
        _visibility: Visibility,
        _key: &str,
        _content_type: &str,
        _body: Vec<u8>,
    ) -> Result<(), StoreError> {
        Err(StoreError("storage writes are not supported".into()))
    }
}

fn host_of(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    }
}

impl MediaConfig {
    pub(crate) fn bucket(&self, visibility: Visibility) -> &str {
        match visibility {
            Visibility::Public => &self.bucket_public,
            Visibility::Private => &self.bucket_private,
        }
    }

    /// A presigned URL on the browser-facing endpoint (`internal: false`) or on the server's own.
    pub(crate) fn presign(
        &self,
        internal: bool,
        method: &str,
        visibility: Visibility,
        key: &str,
        headers: &[(&str, &str)],
        expires_secs: u32,
    ) -> String {
        let endpoint = if internal {
            &self.internal_endpoint
        } else {
            &self.endpoint
        };
        let path = format!("/{}/{key}", self.bucket(visibility));
        sigv4::presign(
            &Credentials {
                access_key_id: &self.access_key_id,
                secret_key: self.secret_key.expose(),
                region: &self.region,
            },
            &Presign {
                method,
                scheme: endpoint.scheme(),
                host: &host_of(endpoint),
                path: &path,
                query: &[],
                headers,
                expires_secs,
                now: Utc::now(),
            },
        )
    }
}

/// Garage (or any S3-compatible store), path-style addressing.
pub struct S3Store {
    config: MediaConfig,
    egress: Arc<Egress>,
}

const CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// Whole-object transfers (variant job) get longer than a HEAD.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);

impl S3Store {
    pub fn new(config: MediaConfig, egress: Arc<Egress>) -> Self {
        Self { config, egress }
    }

    async fn call(
        &self,
        method: Method,
        visibility: Visibility,
        key: &str,
    ) -> Result<kit_egress::Response, StoreError> {
        let url = self
            .config
            .presign(true, method.as_str(), visibility, key, &[], 60);
        self.egress
            .request(method, &url)
            .map_err(|e| StoreError(e.to_string()))?
            .timeout(CALL_TIMEOUT)
            .send()
            .await
            .map_err(|e| StoreError(e.to_string()))
    }
}

#[async_trait]
impl ObjectStore for S3Store {
    async fn head(
        &self,
        visibility: Visibility,
        key: &str,
    ) -> Result<Option<ObjectHead>, StoreError> {
        let resp = self.call(Method::HEAD, visibility, key).await?;
        match resp.status().as_u16() {
            200 => {
                let size = resp
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| StoreError("storage HEAD without content-length".into()))?;
                let content_type = resp
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                Ok(Some(ObjectHead { size, content_type }))
            }
            404 => Ok(None),
            s => Err(StoreError(format!("storage HEAD answered {s}"))),
        }
    }

    async fn delete(&self, visibility: Visibility, key: &str) -> Result<(), StoreError> {
        let resp = self.call(Method::DELETE, visibility, key).await?;
        match resp.status().as_u16() {
            200 | 204 | 404 => Ok(()),
            s => Err(StoreError(format!("storage DELETE answered {s}"))),
        }
    }

    async fn get(
        &self,
        visibility: Visibility,
        key: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let url = self.config.presign(true, "GET", visibility, key, &[], 120);
        let mut resp = self
            .egress
            .request(Method::GET, &url)
            .map_err(|e| StoreError(e.to_string()))?
            .timeout(TRANSFER_TIMEOUT)
            .send()
            .await
            .map_err(|e| StoreError(e.to_string()))?;
        match resp.status().as_u16() {
            200 => {}
            404 => return Ok(None),
            s => return Err(StoreError(format!("storage GET answered {s}"))),
        }
        let too_big = || StoreError("storage object is larger than allowed".into());
        if resp.content_length().is_some_and(|n| n > max_bytes) {
            return Err(too_big());
        }
        let mut out = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| StoreError(e.without_url().to_string()))?
        {
            if out.len() as u64 + chunk.len() as u64 > max_bytes {
                return Err(too_big());
            }
            out.extend_from_slice(&chunk);
        }
        Ok(Some(out))
    }

    async fn put(
        &self,
        visibility: Visibility,
        key: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<(), StoreError> {
        let len = body.len().to_string();
        let url = self.config.presign(
            true,
            "PUT",
            visibility,
            key,
            &[("content-type", content_type), ("content-length", &len)],
            120,
        );
        let ct = header::HeaderValue::from_str(content_type)
            .map_err(|_| StoreError("invalid content type".into()))?;
        let resp = self
            .egress
            .request(Method::PUT, &url)
            .map_err(|e| StoreError(e.to_string()))?
            .header(header::CONTENT_TYPE, ct)
            .body(body)
            .timeout(TRANSFER_TIMEOUT)
            .send()
            .await
            .map_err(|e| StoreError(e.to_string()))?;
        match resp.status().as_u16() {
            200 | 201 | 204 => Ok(()),
            s => Err(StoreError(format!("storage PUT answered {s}"))),
        }
    }
}
