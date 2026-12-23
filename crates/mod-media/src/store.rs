//! Object storage access: presigned URLs for browsers, and the server's own calls behind a small
//! trait (tests plug in a fake; production signs requests and sends them through kit-egress).
//! Uploads and downloads of users never pass through the server. It reads the first bytes of an
//! upload to check it, and moves whole files only for imports and renditions.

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
    /// Size in bytes.
    pub size: u64,
    /// Stored `Content-Type`; `None` when the store reports none.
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

    /// The first bytes of the object, at most `max`, to check what an upload really is; `None`
    /// when the store cannot tell (the default), which skips the check.
    async fn first_bytes(
        &self,
        _visibility: Visibility,
        _key: &str,
        _max: usize,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(None)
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
        self.presign_with(
            internal,
            method,
            visibility,
            key,
            &[],
            headers,
            expires_secs,
        )
    }

    /// [`MediaConfig::presign`] with extra signed query parameters.
    #[allow(clippy::too_many_arguments, reason = "one argument per query filter")]
    pub(crate) fn presign_with(
        &self,
        internal: bool,
        method: &str,
        visibility: Visibility,
        key: &str,
        query: &[(&str, &str)],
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
                query,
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
    /// A store that signs its own requests from `config`, addressed to
    /// [`MediaConfig::internal_endpoint`], and sends them through `egress`.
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
        // At most `max_bytes`, checked above. Growing step by step would hold up to three times the object.
        let size = resp.content_length().unwrap_or(0);
        let mut out = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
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

    async fn first_bytes(
        &self,
        visibility: Visibility,
        key: &str,
        max: usize,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let url = self.config.presign(true, "GET", visibility, key, &[], 60);
        let range = header::HeaderValue::from_str(&format!("bytes=0-{}", max.saturating_sub(1)))
            .map_err(|_| StoreError("invalid range".into()))?;
        let mut resp = self
            .egress
            .request(Method::GET, &url)
            .map_err(|e| StoreError(e.to_string()))?
            .header(header::RANGE, range)
            .timeout(CALL_TIMEOUT)
            .send()
            .await
            .map_err(|e| StoreError(e.to_string()))?;
        match resp.status().as_u16() {
            // A store that ignores ranges answers 200: read only what is needed.
            200 | 206 => {}
            s => return Err(StoreError(format!("storage GET answered {s}"))),
        }
        let mut out = Vec::with_capacity(max);
        while out.len() < max
            && let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| StoreError(e.without_url().to_string()))?
        {
            out.extend_from_slice(&chunk[..chunk.len().min(max - out.len())]);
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

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )]
    use super::*;

    fn store(base: &str) -> S3Store {
        let config = MediaConfig::from_lookup(
            &|k: &str| {
                Some(match k {
                    "MEDIA_S3_ENDPOINT" => base.to_owned(),
                    "MEDIA_S3_BUCKET_PUBLIC" => "public".into(),
                    "MEDIA_S3_BUCKET_PRIVATE" => "private".into(),
                    "MEDIA_S3_ACCESS_KEY_ID" => "GKexample".into(),
                    "MEDIA_S3_SECRET_KEY" => "shh".into(),
                    "MEDIA_PUBLIC_BASE_URL" => "https://cdn.example.test".into(),
                    _ => return None,
                })
            },
            false,
        )
        .unwrap()
        .unwrap();
        let egress = Egress::new(kit_egress::EgressConfig::default()).unwrap();
        S3Store::new(config, Arc::new(egress))
    }

    /// A store in front of a server that answers one request with `answer` as it stands and closes
    /// the connection. The handle gives the head of the request.
    fn answering(answer: impl Into<Vec<u8>>) -> (S3Store, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};

        let answer = answer.into();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let store = store(&format!("http://{}", listener.local_addr().unwrap()));
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).unwrap() == 1 {
                head.push(byte[0]);
            }
            // The client may hang up as soon as it has seen enough.
            let _ = conn.write_all(&answer);
            String::from_utf8(head).unwrap()
        });
        (store, server)
    }

    fn status(line: &str) -> String {
        format!("HTTP/1.1 {line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    const V: Visibility = Visibility::Private;

    #[tokio::test]
    async fn a_missing_object_is_none_and_deleting_it_succeeds() {
        let (s, _) = answering(status("404 Not Found"));
        assert_eq!(s.head(V, "k").await.unwrap(), None);
        let (s, _) = answering(status("404 Not Found"));
        assert_eq!(s.get(V, "k", 10).await.unwrap(), None);
        let (s, server) = answering(status("404 Not Found"));
        s.delete(V, "k").await.unwrap();
        assert!(server.join().unwrap().starts_with("DELETE /private/k?"));
    }

    #[tokio::test]
    async fn a_refusal_is_an_error_not_a_missing_object() {
        let refused = || answering(status("403 Forbidden")).0;
        assert!(refused().head(V, "k").await.is_err());
        assert!(refused().get(V, "k", 10).await.is_err());
        assert!(refused().first_bytes(V, "k", 10).await.is_err());
        assert!(refused().delete(V, "k").await.is_err());
    }

    #[tokio::test]
    async fn head_needs_the_length() {
        let (s, _) = answering(
            "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nContent-Type: image/png\r\nConnection: close\r\n\r\n",
        );
        let head = s.head(V, "k").await.unwrap().unwrap();
        assert_eq!(
            (head.size, head.content_type.as_deref()),
            (7, Some("image/png"))
        );
        let (s, _) = answering("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
        let e = s.head(V, "k").await.unwrap_err();
        assert!(e.0.contains("content-length"), "{e}");
    }

    #[tokio::test]
    async fn get_stops_at_the_cap_with_and_without_a_length() {
        let sized = "HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n12345678";
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
                       4\r\n1234\r\n4\r\n5678\r\n0\r\n\r\n";
        for answer in [sized, chunked] {
            let (s, _) = answering(answer);
            assert_eq!(s.get(V, "k", 8).await.unwrap().unwrap(), b"12345678");
            let (s, _) = answering(answer);
            let e = s.get(V, "k", 7).await.unwrap_err();
            assert!(e.0.contains("larger than allowed"), "{e}");
        }
    }

    #[tokio::test]
    async fn put_signs_the_type_and_the_length() {
        let (s, server) = answering(status("200 OK"));
        s.put(V, "a/k.png", "image/png", b"12345".to_vec())
            .await
            .unwrap();
        let head = server.join().unwrap().to_ascii_lowercase();
        assert!(head.starts_with("put /private/a/k.png?"), "{head}");
        for line in [
            "x-amz-signedheaders=content-length%3bcontent-type%3bhost",
            "\r\ncontent-type: image/png\r\n",
            "\r\ncontent-length: 5\r\n",
        ] {
            assert!(head.contains(line), "{line}: {head}");
        }
    }

    #[tokio::test]
    async fn first_bytes_asks_for_a_range_and_copes_with_a_store_that_ignores_it() {
        for line in ["206 Partial Content", "200 OK"] {
            let (s, server) = answering(format!(
                "HTTP/1.1 {line}\r\nContent-Length: 8\r\nConnection: close\r\n\r\n12345678"
            ));
            assert_eq!(s.first_bytes(V, "k", 4).await.unwrap().unwrap(), b"1234");
            let head = server.join().unwrap().to_ascii_lowercase();
            assert!(head.contains("\r\nrange: bytes=0-3\r\n"), "{head}");
        }
    }

    /// The URL of every storage call is a working credential for a minute or two: no error may
    /// carry it (errors reach logs and `kit_jobs.jobs.last_error`).
    #[tokio::test]
    async fn errors_never_carry_the_presigned_url() {
        // A port nobody listens on.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let store = store(&format!("http://127.0.0.1:{port}"));
        let v = Visibility::Private;
        let errors = [
            store.head(v, "kyc/secret-key").await.unwrap_err(),
            store.delete(v, "kyc/secret-key").await.unwrap_err(),
            store.get(v, "kyc/secret-key", 10).await.unwrap_err(),
            store
                .first_bytes(v, "kyc/secret-key", 10)
                .await
                .unwrap_err(),
            store
                .put(v, "kyc/secret-key", "image/png", vec![1])
                .await
                .unwrap_err(),
        ];
        for e in errors {
            let text = format!("{e} {e:?}");
            assert!(
                !text.contains("X-Amz") && !text.contains("secret-key"),
                "{text}"
            );
        }
    }
}
