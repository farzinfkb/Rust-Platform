//! Telegram Bot API `sendMessage` (staff alerts). Plain text only (no parse mode), so
//! nothing in a message can be read as markup.

use std::{sync::Arc, time::Duration};

use kit_egress::{Egress, ResponseExt as _, Secret};
use serde_json::{Value, json};

use crate::NotifyError;

/// Production origin of the Telegram Bot API.
pub const DEFAULT_TELEGRAM_BASE_URL: &str = "https://api.telegram.org";
/// Used when Telegram answers 429 without a usable `retry_after`.
const DEFAULT_RETRY_AFTER_SECS: u64 = 30;
/// Telegram refuses longer texts; messages are cut here instead. Counted in UTF-16 units, as its
/// entity offsets are: an emoji is two.
const MAX_TEXT_UNITS: usize = 4096;
/// Largest answer read from the API.
const MAX_ANSWER: usize = 64 * 1024;

/// The start of `text` that fits into one message.
fn cut(text: &str) -> &str {
    let mut units = 0;
    let end = text.char_indices().find(|(_, c)| {
        units += c.len_utf16();
        units > MAX_TEXT_UNITS
    });
    end.map_or(text, |(at, _)| &text[..at])
}

/// Settings of the Telegram adapter.
#[derive(Clone)]
pub struct TelegramConfig {
    /// Bot token. It is part of the request path, so request URLs are secret too.
    pub bot_token: Secret,
    /// Overridable for tests.
    pub base_url: String,
}

/// Sends messages as a Telegram bot.
#[derive(Clone)]
pub struct Telegram {
    cfg: TelegramConfig,
    egress: Arc<Egress>,
}

impl Telegram {
    /// An adapter that sends its requests through `egress`.
    pub fn new(cfg: TelegramConfig, egress: Arc<Egress>) -> Self {
        Telegram { cfg, egress }
    }

    /// Sends `text` to `chat_id` (a numeric id or `@channel`). Link previews are off.
    ///
    /// # Errors
    ///
    /// * [`NotifyError::BadRecipient`]: an empty chat id or text.
    /// * [`NotifyError::RateLimited`]: with the wait Telegram asked for.
    /// * [`NotifyError::Unreachable`]: no answer, a 5xx, or an answer over 64 KB.
    /// * [`NotifyError::Provider`]: any other HTTP status, for example 403 when the bot is blocked.
    /// * [`NotifyError::BadResponse`]: a 2xx that does not say `ok`.
    pub async fn send_message(&self, chat_id: &str, text: &str) -> Result<(), NotifyError> {
        if chat_id.trim().is_empty() || text.trim().is_empty() {
            return Err(NotifyError::BadRecipient);
        }
        let text = cut(text);
        let body = serde_json::to_vec(&json!({
            "chat_id": chat_id,
            "text": text,
            "disable_web_page_preview": true,
        }))
        .map_err(|_| NotifyError::BadResponse)?;
        // The token is part of the path; never log this URL or errors that may contain it.
        let url = format!(
            "{}/bot{}/sendMessage",
            self.cfg.base_url.trim_end_matches('/'),
            self.cfg.bot_token.expose()
        );
        let resp = self
            .egress
            .post(&url)
            .map_err(|_| NotifyError::Unreachable)?
            .header(
                kit_egress::header::CONTENT_TYPE,
                kit_egress::header::HeaderValue::from_static("application/json"),
            )
            .body(body)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|_| NotifyError::Unreachable)?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes_capped(MAX_ANSWER)
            .await
            .map_err(|_| NotifyError::Unreachable)?;
        let v: Option<Value> = serde_json::from_slice(&bytes).ok();
        match status {
            429 => Err(NotifyError::RateLimited {
                retry_after_secs: v
                    .as_ref()
                    .and_then(|v| v.pointer("/parameters/retry_after"))
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_RETRY_AFTER_SECS),
            }),
            500..=599 => Err(NotifyError::Unreachable),
            200..=299 => match v
                .as_ref()
                .and_then(|v| v.get("ok"))
                .and_then(Value::as_bool)
            {
                Some(true) => {
                    tracing::info!("telegram message sent");
                    Ok(())
                }
                _ => Err(NotifyError::BadResponse),
            },
            other => Err(NotifyError::Provider(i64::from(other))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_text_is_cut_by_utf16_units() {
        assert_eq!(cut(&"a".repeat(4096)).len(), 4096);
        assert_eq!(cut(&"a".repeat(4097)).len(), 4096);
        assert_eq!(cut(&"😀".repeat(3000)).chars().count(), 2048);
        assert_eq!(
            cut(&format!("a{}", "😀".repeat(3000))).chars().count(),
            2048
        );
        assert_eq!(cut("سلام"), "سلام");
    }
}
