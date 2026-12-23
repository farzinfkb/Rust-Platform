//! `sendDocument` to the backup chat, through kit-egress (Telegram needs a relay from Iran).

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use kit_egress::{Egress, ResponseExt as _, Secret, header};

/// Public Bot API endpoint.
pub const TELEGRAM_BASE_URL: &str = "https://api.telegram.org";
/// Largest answer read from Telegram.
const MAX_ANSWER: usize = 64 * 1024;
/// Bot API upload of a large part over a relay can be slow.
const SEND_TIMEOUT: Duration = Duration::from_secs(300);

/// One file to deliver.
pub struct Document {
    /// Name the file gets in the chat. It goes unescaped into a multipart header, so it must not
    /// contain quotes or line breaks.
    pub file_name: String,
    /// Message text shown with the file.
    pub caption: String,
    /// The part. Each attempt gets one read anew from the temp file and nobody else holds it, so a sink
    /// can take it out of the `Arc` without a copy.
    pub bytes: Arc<Vec<u8>>,
}

/// Why a part was not delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// Worth trying again (network, 5xx, 429, a success that is not Telegram's answer); `after` is
    /// Telegram's own wait when given.
    Retryable {
        /// `retry_after` of a 429 answer; `None` if there was none.
        after: Option<Duration>,
    },
    /// Telegram refused for good (bad token, chat unknown, bot blocked, file too large).
    ///
    /// Holds the HTTP status, or Telegram's `error_code` from a 2xx body; 0 if the request could
    /// not be built.
    Rejected(u16),
}

/// Where the parts go. Production is [`TelegramBackup`]; tests use a recorder.
#[async_trait]
pub trait DocumentSink: Send + Sync + 'static {
    /// Makes one attempt to deliver `doc`; retrying is the caller's job.
    ///
    /// # Errors
    ///
    /// See [`SendError`].
    async fn send(&self, doc: Document) -> Result<(), SendError>;
}

/// [`DocumentSink`] that uploads to one chat with `sendDocument`.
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

/// Room a part is read with, so that the text around it in the request fits without a new allocation.
pub(crate) const MULTIPART_ROOM: usize = 2048;

/// A `multipart/form-data` body with text fields and one file. Built around `bytes` where they are: a
/// second copy of a part would double the memory of a backup.
pub(crate) fn multipart(
    boundary: &str,
    fields: &[(&str, &str)],
    file_field: &str,
    file_name: &str,
    mut bytes: Vec<u8>,
) -> Vec<u8> {
    let mut head = Vec::new();
    for (name, value) in fields {
        head.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    head.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; \
             filename=\"{file_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    let tail = format!("\r\n--{boundary}--\r\n");
    bytes.reserve_exact(head.len() + tail.len());
    bytes.splice(0..0, head);
    bytes.extend_from_slice(tail.as_bytes());
    bytes
}

/// Delivered only when the body says `"ok": true`. 429 and 5xx are retryable (with Telegram's
/// `retry_after` seconds when the body has them), any other non-2xx is final.
pub(crate) fn classify(status: u16, body: &[u8]) -> Result<(), SendError> {
    match status {
        // A relay may answer 200 with Telegram's refusal in the body, and a proxy or a block page
        // answers 200 with a page of its own: nothing was delivered then.
        200..=299 => match serde_json::from_slice::<serde_json::Value>(body) {
            Ok(v) if v["ok"] == true => Ok(()),
            Ok(v) if v["ok"] == false => {
                let code = v["error_code"].as_u64().and_then(|c| u16::try_from(c).ok());
                match code {
                    Some(c) if !(200..300).contains(&c) => classify(c, body),
                    _ => Err(SendError::Rejected(status)),
                }
            }
            _ => Err(SendError::Retryable { after: None }),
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
            Arc::unwrap_or_clone(doc.bytes),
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
        // Without the answer it is not known whether the part arrived: a second copy does no harm, a
        // missing one does.
        let body = resp
            .bytes_capped(MAX_ANSWER)
            .await
            .map_err(|_| SendError::Retryable { after: None })?;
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
            bytes.to_vec(),
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("name=\"chat_id\"\r\n\r\n-1\r\n"));
        assert!(text.contains("name=\"document\"; filename=\"f.age\""));
        assert!(body.windows(bytes.len()).any(|w| w == bytes));
        assert!(body.ends_with(b"\r\n--B--\r\n"));
    }

    #[test]
    fn the_request_is_built_around_the_part_without_a_copy() {
        let mut part = Vec::with_capacity(1_000_000 + MULTIPART_ROOM);
        part.resize(1_000_000, 7);
        let at = part.as_ptr();
        // The longest caption and file name a run makes: a label has at most 20 characters.
        let caption = format!(
            "db backup {} 2026-12-23\npart 999/999\nsha256 {}",
            "x".repeat(20),
            "f".repeat(64)
        );
        let body = multipart(
            &format!("----bk{}", kit_db::new_id().simple()),
            &[
                ("chat_id", &"9".repeat(65)),
                ("caption", &caption),
                ("disable_content_type_detection", "true"),
            ],
            "document",
            &"n".repeat(80),
            part,
        );
        assert_eq!(body.as_ptr(), at);
        assert_eq!(body.iter().filter(|b| **b == 7).count(), 1_000_000);
    }

    #[test]
    fn classification() {
        assert_eq!(classify(200, br#"{"ok":true}"#), Ok(()));
        for foreign in [
            "{}",
            "",
            "<!DOCTYPE html><html><body>Access denied</body></html>",
            r#"{"ok":"true"}"#,
            r#"{"ok":null}"#,
            r#"[true]"#,
            r#"{"ok":tr"#,
        ] {
            assert_eq!(
                classify(200, foreign.as_bytes()),
                Err(SendError::Retryable { after: None }),
                "{foreign}"
            );
        }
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
