//! The webhook as Telegram has it.

use serde::Deserialize;
use serde_json::json;

use super::{BotClient, TelegramError};

/// Answer of `getWebhookInfo`. Telegram never tells the secret.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct WebhookInfo {
    /// Where it delivers; empty when no webhook is set.
    pub url: String,
    /// The kinds of updates it was set with. Absent: Telegram's own choice, which leaves some kinds out.
    #[serde(default)]
    pub allowed_updates: Option<Vec<String>>,
    /// How many updates wait to be delivered.
    #[serde(default)]
    pub pending_update_count: u64,
    /// When a delivery failed last, Unix time in seconds.
    #[serde(default)]
    pub last_error_date: Option<i64>,
    /// Why it failed.
    #[serde(default)]
    pub last_error_message: Option<String>,
}

crate::core::debug_only! {
    WebhookInfo { allowed_updates, pending_update_count, last_error_date }
}

impl WebhookInfo {
    /// Whether it was set with exactly these kinds, in any order. None at all means Telegram's own choice.
    pub fn asks_for(&self, updates: &[&str]) -> bool {
        let listed = self.allowed_updates.as_deref().unwrap_or_default();
        listed.iter().all(|u| updates.contains(&u.as_str()))
            && updates.iter().all(|u| listed.iter().any(|l| l == u))
    }
}

impl BotClient {
    /// The webhook that is set now, and how its deliveries fare.
    pub async fn get_webhook_info(&self) -> Result<WebhookInfo, TelegramError> {
        self.call("getWebhookInfo", &json!({})).await
    }

    /// Ends the deliveries. Telegram keeps what comes in for up to a day, for the next webhook;
    /// `drop_pending` throws it away.
    pub async fn delete_webhook(&self, drop_pending: bool) -> Result<(), TelegramError> {
        let p = json!({"drop_pending_updates": drop_pending});
        self.call::<bool>("deleteWebhook", &p).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_of_updates_is_compared_as_a_set() {
        let info = |listed: Option<&[&str]>| WebhookInfo {
            url: String::new(),
            allowed_updates: listed.map(|l| l.iter().map(|&s| s.to_owned()).collect()),
            pending_update_count: 0,
            last_error_date: None,
            last_error_message: None,
        };
        assert!(info(Some(&["b", "a"])).asks_for(&["a", "b"]));
        assert!(!info(Some(&["a"])).asks_for(&["a", "b"]));
        assert!(!info(Some(&["a", "b", "c"])).asks_for(&["a", "b"]));
        assert!(!info(None).asks_for(&["a", "b"]));
        assert!(info(None).asks_for(&[]));
        assert!(!info(Some(&["a"])).asks_for(&[]));
    }
}
