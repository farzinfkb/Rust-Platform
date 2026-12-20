//! Telegram Bot API `sendMessage` (staff alerts, NOT-08/09). Plain text only (no parse mode), so
//! nothing in a message can be read as markup.

use std::{sync::Arc, time::Duration};

use kit_egress::{Egress, Secret};
use serde_json::{Value, json};

use crate::NotifyError;

pub const DEFAULT_TELEGRAM_BASE_URL: &str = "https://api.telegram.org";
/// Used when Telegram answers 429 without a usable `retry_after`.
const DEFAULT_RETRY_AFTER_SECS: u64 = 30;
/// Telegram refuses longer texts; messages are cut here instead.
const MAX_TEXT_CHARS: usize = 4000;

#[derive(Clone)]
pub struct TelegramConfig {
    pub bot_token: Secret,
    /// Overridable for tests.
    pub base_url: String,
}

#[derive(Clone)]
pub struct Telegram {
    cfg: TelegramConfig,
    egress: Arc<Egress>,
}

impl Telegram {
    pub fn new(cfg: TelegramConfig, egress: Arc<Egress>) -> Self {
        Telegram { cfg, egress }
    }

    /// Sends `text` to `chat_id` (a numeric id or `@channel`). Link previews are off.
    pub async fn send_message(&self, chat_id: &str, text: &str) -> Result<(), NotifyError> {
        if chat_id.trim().is_empty() || text.trim().is_empty() {
            return Err(NotifyError::BadRecipient);
        }
        let text: String = text.chars().take(MAX_TEXT_CHARS).collect();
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
        let bytes = resp.bytes().await.map_err(|_| NotifyError::Unreachable)?;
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
