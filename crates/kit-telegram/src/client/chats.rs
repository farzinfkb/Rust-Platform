//! What the bot can learn about itself, chats and people.

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{BotClient, TelegramError};
use crate::core::groups::BotIdentity;
use crate::core::types::{Chat, PhotoSize};

/// Names a chat in a call.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum ChatRef {
    /// Its number.
    Id(i64),
    /// `@username` of a public group or channel.
    Username(String),
}

impl std::fmt::Debug for ChatRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Id(id) => write!(f, "Id({id})"),
            Self::Username(_) => f.write_str("Username"),
        }
    }
}

impl From<i64> for ChatRef {
    fn from(id: i64) -> Self {
        Self::Id(id)
    }
}

impl ChatRef {
    /// A public group or channel by its username, with or without `@`.
    pub fn username(username: &str) -> Self {
        Self::Username(format!("@{}", username.trim_start_matches('@')))
    }
}

/// The bot itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct BotInfo {
    /// Its number, also the part of the token before the colon.
    pub id: i64,
    /// Its name.
    #[serde(default)]
    pub first_name: String,
    /// Without `@`.
    #[serde(default)]
    pub username: Option<String>,
    /// Whether it may be added to groups.
    #[serde(default)]
    pub can_join_groups: bool,
    /// Whether it is given every message of a group. `false` while its privacy mode is on; as an admin it is given
    /// them all the same.
    #[serde(default)]
    pub can_read_all_group_messages: bool,
    /// Whether people may connect it to their own account.
    #[serde(default)]
    pub can_connect_to_business: bool,
}

impl BotInfo {
    /// What messages of a group are checked against.
    pub fn identity(&self) -> BotIdentity {
        BotIdentity::new(self.id, self.username.as_deref())
    }
}

#[derive(Deserialize)]
struct ProfilePhotos {
    #[serde(default)]
    photos: Vec<Vec<PhotoSize>>,
}

impl BotClient {
    /// The bot the token belongs to; the usual way to check a token (`Unauthorized`).
    pub async fn get_me(&self) -> Result<BotInfo, TelegramError> {
        self.call("getMe", &json!({})).await
    }

    /// A chat the bot is in, or a public group or channel.
    pub async fn get_chat(&self, chat: impl Into<ChatRef>) -> Result<Chat, TelegramError> {
        self.call("getChat", &json!({"chat_id": chat.into()})).await
    }

    /// The sizes of a person's current picture, smallest first. Empty when they have none or hide it from bots.
    pub async fn get_profile_photo(&self, user_id: i64) -> Result<Vec<PhotoSize>, TelegramError> {
        let p = json!({"user_id": user_id, "limit": 1});
        let found: ProfilePhotos = self.call("getUserProfilePhotos", &p).await?;
        Ok(found.photos.into_iter().next().unwrap_or_default())
    }
}
