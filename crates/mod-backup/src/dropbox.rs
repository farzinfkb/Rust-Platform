//! `files/upload` into a folder of a Dropbox account, through kit-egress.

use std::fmt::Write as _;
use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use kit_egress::{Egress, ResponseExt as _, Secret, header};
use serde_json::{Value, json};

use crate::sink::{Document, DocumentSink, SendError};

/// Dropbox's endpoint for content.
pub const DROPBOX_BASE_URL: &str = "https://content.dropboxapi.com";
/// Largest answer read from Dropbox.
const MAX_ANSWER: usize = 64 * 1024;
/// A large part over a relay can be slow.
const SEND_TIMEOUT: Duration = Duration::from_secs(300);
/// What an account without room is refused with: Dropbox itself has no status for it.
const NO_SPACE: u16 = 507;

/// Where a sink gets the access token from. It is asked before every attempt to send a part.
///
/// Dropbox's tokens last about four hours, and a [`Backup`](crate::Backup) as long as the server. So the application keeps
/// the refresh token and gives out an access token here that is good for a few more minutes. A [`Secret`] is its own source,
/// for a token that lasts until everything is sent.
#[async_trait]
pub trait AccessToken: Send + Sync + 'static {
    /// The token to send the next part with.
    ///
    /// # Errors
    ///
    /// [`SendError::Retryable`] when there may be one later, and [`SendError::Rejected`] with 401 when the owner of the
    /// account has to connect it again.
    async fn access_token(&self) -> Result<Secret, SendError>;
}

#[async_trait]
impl AccessToken for Secret {
    async fn access_token(&self) -> Result<Secret, SendError> {
        Ok(self.clone())
    }
}

/// [`DocumentSink`] that uploads into one folder of a Dropbox account.
///
/// - The access token needs the scope `files.content.write`.
/// - A file that is there is never overwritten. The same part sent twice, because the answer was lost, stays one file; a
///   name that something else has is refused.
/// - Dropbox has no captions, so the checksum and the number of parts are in the records of the application only. `age`
///   itself refuses a file with a missing or changed part.
/// - [`SendError::Rejected`] has 401 for a token that is not valid (any more), 507 for an account without space, 409 for
///   every other refusal of the file, such as a name that is taken, and otherwise Dropbox's own status.
pub struct DropboxBackup {
    egress: Arc<Egress>,
    token: Arc<dyn AccessToken>,
    folder: String,
    base_url: String,
}

impl DropboxBackup {
    /// `folder` is a path such as `/Backups/daily`, made when it is missing. An empty one is the root: of the account,
    /// or of the app's own folder when the app has access to that only. `base_url` is usually [`DROPBOX_BASE_URL`].
    pub fn new(
        egress: Arc<Egress>,
        token: impl AccessToken,
        folder: impl AsRef<str>,
        base_url: impl Into<String>,
    ) -> Self {
        let folder = folder.as_ref().trim().trim_matches('/');
        DropboxBackup {
            egress,
            token: Arc::new(token),
            folder: if folder.is_empty() {
                String::new()
            } else {
                format!("/{folder}")
            },
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }
}

/// JSON for a header: everything outside printable ASCII is escaped.
fn header_json(value: &Value) -> String {
    let mut out = String::new();
    for c in value.to_string().chars() {
        if c.is_ascii() && !c.is_ascii_control() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// `asked` is the `Retry-After` header in seconds. Delivered only when the answer describes a file as long as the part.
fn classify(
    status: u16,
    asked: Option<Duration>,
    body: &[u8],
    length: usize,
) -> Result<(), SendError> {
    let answer = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
    match status {
        // A proxy or a block page answers 200 with a page of its own.
        200..=299 => {
            let there = answer["id"].is_string() && answer["size"].as_u64() == Some(length as u64);
            there
                .then_some(())
                .ok_or(SendError::Retryable { after: None })
        }
        409 => {
            let reason = answer["error"]["reason"][".tag"].as_str().unwrap_or("");
            if reason == "too_many_write_operations" {
                Err(SendError::Retryable { after: asked })
            } else if reason.ends_with("insufficient_space") {
                Err(SendError::Rejected(NO_SPACE))
            } else {
                Err(SendError::Rejected(status))
            }
        }
        429 => {
            let told = || {
                answer["error"]["retry_after"]
                    .as_u64()
                    .map(Duration::from_secs)
            };
            Err(SendError::Retryable {
                after: asked.or_else(told),
            })
        }
        500..=599 => Err(SendError::Retryable { after: asked }),
        _ => Err(SendError::Rejected(status)),
    }
}

#[async_trait]
impl DocumentSink for DropboxBackup {
    async fn send(&self, doc: Document) -> Result<(), SendError> {
        let token = self.token.access_token().await?;
        let arg = header_json(&json!({
            "path": format!("{}/{}", self.folder, doc.file_name),
            "mode": "add",
            "autorename": false,
            "mute": true,
        }));
        let value =
            |text: &str| header::HeaderValue::from_str(text).map_err(|_| SendError::Rejected(0));
        let length = doc.bytes.len();
        let resp = self
            .egress
            .post(&format!("{}/2/files/upload", self.base_url))
            .map_err(|_| SendError::Retryable { after: None })?
            .header(
                header::AUTHORIZATION,
                value(&format!("Bearer {}", token.expose()))?,
            )
            .header(
                header::HeaderName::from_static("dropbox-api-arg"),
                value(&arg)?,
            )
            .header(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/octet-stream"),
            )
            .body(Arc::unwrap_or_clone(doc.bytes))
            .timeout(SEND_TIMEOUT)
            // The same bytes under the same name stay one file.
            .retryable(true)
            .send()
            .await
            .map_err(|_| SendError::Retryable { after: None })?;
        let status = resp.status().as_u16();
        let asked = resp
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|seconds| seconds.to_str().ok()?.trim().parse().ok())
            .map(Duration::from_secs);
        let body = resp
            .bytes_capped(MAX_ANSWER)
            .await
            .map_err(|_| SendError::Retryable { after: None })?;
        classify(status, asked, &body, length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_has_printable_ascii_only() {
        let value = json!({ "path": "/پوشه/😀\n\u{7f}.age" });
        let text = header_json(&value);
        assert!(text.bytes().all(|b| (0x20..0x7f).contains(&b)), "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), value);
    }

    #[test]
    fn only_a_file_of_the_right_length_is_delivered() {
        assert_eq!(classify(200, None, br#"{"id":"id:a","size":3}"#, 3), Ok(()));
        let again = Err(SendError::Retryable { after: None });
        for foreign in [
            r#"{"id":"id:a","size":2}"#,
            r#"{"size":3}"#,
            "{}",
            "",
            "<html>Access denied</html>",
        ] {
            assert_eq!(
                classify(200, None, foreign.as_bytes(), 3),
                again,
                "{foreign}"
            );
        }
    }

    #[test]
    fn a_refusal_says_what_the_owner_of_the_account_can_do() {
        let refused = |reason: &str| {
            let body = json!({
                "error_summary": format!("path/{reason}/.."),
                "error": { ".tag": "path", "reason": { ".tag": reason }, "upload_session_id": "x" },
            });
            classify(409, None, body.to_string().as_bytes(), 3)
        };
        for full in [
            "insufficient_space",
            "team_folder_insufficient_space",
            "member_folder_insufficient_space",
        ] {
            assert_eq!(refused(full), Err(SendError::Rejected(507)), "{full}");
        }
        for reason in ["conflict", "no_write_permission", "malformed_path"] {
            assert_eq!(refused(reason), Err(SendError::Rejected(409)), "{reason}");
        }
        assert_eq!(
            refused("too_many_write_operations"),
            Err(SendError::Retryable { after: None })
        );
        assert_eq!(classify(409, None, b"x", 3), Err(SendError::Rejected(409)));
        for status in [400, 401, 403] {
            assert_eq!(
                classify(status, None, b"", 3),
                Err(SendError::Rejected(status))
            );
        }
    }

    #[test]
    fn a_busy_server_says_how_long_to_wait() {
        let after = |seconds| {
            Err(SendError::Retryable {
                after: Some(Duration::from_secs(seconds)),
            })
        };
        let body = br#"{"error":{"reason":{".tag":"too_many_requests"},"retry_after":7}}"#;
        assert_eq!(classify(429, None, body, 3), after(7));
        assert_eq!(
            classify(429, Some(Duration::from_secs(4)), body, 3),
            after(4)
        );
        assert_eq!(
            classify(429, None, b"", 3),
            Err(SendError::Retryable { after: None })
        );
        assert_eq!(
            classify(503, Some(Duration::from_secs(9)), b"", 3),
            after(9)
        );
    }
}
