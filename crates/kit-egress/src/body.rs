//! Reading a response body with a size cap, chunk by chunk, so an oversized or endless answer
//! is refused without buffering it.

use reqwest::Response;

/// Why a capped body could not be read.
#[derive(Debug, thiserror::Error)]
pub enum BodyError {
    /// The body is (or announced it would be) larger than the cap.
    #[error("response body larger than {max} bytes")]
    TooLarge {
        /// The cap that was passed in, in bytes.
        max: usize,
    },
    /// The connection failed while reading the body.
    #[error("reading the response body failed")]
    Read(#[source] reqwest::Error),
}

/// Reads at most `max` bytes of a response body.
pub trait ResponseExt {
    /// The whole body if it is at most `max` bytes. A `Content-Length` above `max` is refused
    /// before reading; otherwise the body is read chunk by chunk and dropped as soon as it
    /// passes `max` (the connection is closed, not drained).
    fn bytes_capped(
        self,
        max: usize,
    ) -> impl std::future::Future<Output = Result<bytes::Bytes, BodyError>> + Send;
}

impl ResponseExt for Response {
    async fn bytes_capped(mut self, max: usize) -> Result<bytes::Bytes, BodyError> {
        if self
            .content_length()
            .is_some_and(|n| n > u64::try_from(max).unwrap_or(u64::MAX))
        {
            return Err(BodyError::TooLarge { max });
        }
        let mut buf = bytes::BytesMut::new();
        while let Some(chunk) = self.chunk().await.map_err(BodyError::Read)? {
            if buf.len() + chunk.len() > max {
                return Err(BodyError::TooLarge { max });
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf.freeze())
    }
}
