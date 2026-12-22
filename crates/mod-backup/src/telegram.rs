//! `sendDocument` to the backup chat, through kit-egress (Telegram needs a relay from Iran).

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use kit_egress::{Egress, Secret, header};

pub const TELEGRAM_BASE_URL: &str = "https://api.telegram.org";
/// Bot API upload of a large part over a relay can be slow.
const SEND_TIMEOUT: Duration = Duration::from_secs(300);

/// One file to deliver.
pub struct Document {
    pub file_name: String,
    pub caption: String,
    /// Shared, so a retry does not copy a 20 MB part again.
    pub bytes: Arc<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// Worth trying again (network, 5xx, 429); `after` is Telegram's own wait when given.
    Retryable { after: Option<Duration> },
    /// Telegram refused for good (bad token, chat unknown, bot blocked, file too large).
    Rejected(u16),
}

/// Where the parts go. Production is [`TelegramBackup`]; tests use a recorder.
#[async_trait]
pub trait DocumentSink: Send + Sync + 'static {
    async fn send(&self, doc: Document) -> Result<(), SendError>;
}

pub struct TelegramBackup {
    egress: Arc<Egress>,
    token: Secret,
    chat_id: String,
    base_url: String,
}

impl TelegramBackup {
    /// `base_url` is overridable for tests (a mock server).
    pub fn new(
        egress: Arc<Egress>,
        token: Secret,
        chat_id: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        TelegramBackup {
            egress,
            token,
            chat_id: chat_id.into(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }
}

/// A `multipart/form-data` body with text fields and one file.
pub(crate) fn multipart(
    boundary: &str,
    fields: &[(&str, &str)],
    file_field: &str,
    file_name: &str,
    bytes: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 1024);
    for (name, value) in fields {
        out.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; \
             filename=\"{file_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(bytes);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

/// 429 and 5xx are retryable (with Telegram's `retry_after` seconds when the body has them),
/// any other non-2xx is final.
pub(crate) fn classify(status: u16, body: &[u8]) -> Result<(), SendError> {
    match status {
        // A relay may answer 200 with Telegram's refusal in the body.
        200..=299 => match serde_json::from_slice::<serde_json::Value>(body) {
            Ok(v) if v["ok"] == false => {
                let code = v["error_code"].as_u64().and_then(|c| u16::try_from(c).ok());
                match code {
                    Some(c) if !(200..300).contains(&c) => classify(c, body),
                    _ => Err(SendError::Rejected(status)),
                }
            }
            _ => Ok(()),
        },
        429 => {
            let after = serde_json::from_slice::<serde_json::Value>(body)
                .ok()
                .and_then(|v| v["parameters"]["retry_after"].as_u64())
                .map(Duration::from_secs);
            Err(SendError::Retryable { after })
        }
        500..=599 => Err(SendError::Retryable { after: None }),
        s => Err(SendError::Rejected(s)),
    }
}

#[async_trait]
impl DocumentSink for TelegramBackup {
    async fn send(&self, doc: Document) -> Result<(), SendError> {
        let boundary = format!("----bk{}", kit_db::new_id().simple());
        let body = multipart(
            &boundary,
            &[
                ("chat_id", &self.chat_id),
                ("caption", &doc.caption),
                ("disable_content_type_detection", "true"),
            ],
            "document",
            &doc.file_name,
            &doc.bytes,
        );
        // The token only appears in the request path, never in a log or an error.
        let url = format!("{}/bot{}/sendDocument", self.base_url, self.token.expose());
        let content_type =
            header::HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
                .map_err(|_| SendError::Rejected(0))?;
        let resp = self
            .egress
            .post(&url)
            .map_err(|_| SendError::Retryable { after: None })?
            .header(header::CONTENT_TYPE, content_type)
            .body(body)
            .timeout(SEND_TIMEOUT)
            .retryable(true)
            .send()
            .await
            .map_err(|_| SendError::Retryable { after: None })?;
        let status = resp.status().as_u16();
        let body = resp.bytes().await.unwrap_or_default();
        classify(status, &body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_has_fields_and_a_binary_safe_file() {
        let bytes = [0u8, 255, 13, 10, 45, 45];
        let body = multipart(
            "B",
            &[("chat_id", "-1"), ("caption", "c")],
            "document",
            "f.age",
            &bytes,
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("name=\"chat_id\"\r\n\r\n-1\r\n"));
        assert!(text.contains("name=\"document\"; filename=\"f.age\""));
        assert!(body.windows(bytes.len()).any(|w| w == bytes));
        assert!(body.ends_with(b"\r\n--B--\r\n"));
    }

    #[test]
    fn classification() {
        assert_eq!(classify(200, b"{}"), Ok(()));
        assert_eq!(classify(200, br#"{"ok":true}"#), Ok(()));
        assert_eq!(
            classify(200, br#"{"ok":false}"#),
            Err(SendError::Rejected(200))
        );
        assert_eq!(
            classify(200, br#"{"ok":false,"error_code":403}"#),
            Err(SendError::Rejected(403))
        );
        assert_eq!(
            classify(200, br#"{"ok":false,"error_code":500}"#),
            Err(SendError::Retryable { after: None })
        );
        assert_eq!(
            classify(429, br#"{"parameters":{"retry_after":7}}"#),
            Err(SendError::Retryable {
                after: Some(Duration::from_secs(7))
            })
        );
        assert_eq!(
            classify(429, b"x"),
            Err(SendError::Retryable { after: None })
        );
        assert_eq!(
            classify(502, b""),
            Err(SendError::Retryable { after: None })
        );
        assert_eq!(classify(401, b""), Err(SendError::Rejected(401)));
        assert_eq!(classify(413, b""), Err(SendError::Rejected(413)));
    }
}
