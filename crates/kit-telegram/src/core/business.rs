//! Telegram Business: a person connects the bot to their own account, and it reads and answers their
//! private chats for them.
//!
//! The messages arrive as `business_message` with [`Message::business_connection_id`](super::types::Message)
//! set; [`Message::is_from_business_owner`](super::types::Message::is_from_business_owner) tells the two
//! sides apart. Answers name the connection, see `SendContext::business`.

use serde::{Deserialize, Serialize};

use super::types::{Chat, User};

/// What the owner lets the bot do. A right that is absent is not given.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
#[non_exhaustive]
pub struct BusinessRights {
    /// Write in private chats where the other person wrote in the last 24 hours.
    pub can_reply: bool,
    /// Mark messages as read.
    pub can_read_messages: bool,
    /// Delete what the bot sent.
    pub can_delete_sent_messages: bool,
    /// Delete any message of the private chats.
    pub can_delete_all_messages: bool,
    /// Post, edit and delete stories.
    pub can_manage_stories: bool,
}

/// The link between the bot and somebody's account. Each change arrives as a new copy with the same `id`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct BusinessConnection {
    /// Names the connection in every message and call.
    pub id: String,
    /// The owner of the account. Anybody may connect a bot, so check who it is.
    pub user: User,
    /// Private chat of the bot with the owner.
    #[serde(default)]
    pub user_chat_id: i64,
    /// When it was made, Unix time in seconds.
    #[serde(default)]
    pub date: i64,
    /// What the bot may do.
    #[serde(default)]
    pub rights: Option<BusinessRights>,
    /// `false` once the owner has disconnected the bot.
    pub is_enabled: bool,
}

impl BusinessConnection {
    /// The rights that hold now: none while the connection is off.
    pub fn active_rights(&self) -> BusinessRights {
        self.rights.filter(|_| self.is_enabled).unwrap_or_default()
    }
}

/// Messages that are gone from one chat of a connected account.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct BusinessMessagesDeleted {
    /// The connection the chat belongs to.
    pub business_connection_id: String,
    /// The chat they were in.
    pub chat: Chat,
    /// Which ones.
    pub message_ids: Vec<i64>,
}

#[cfg(test)]
mod tests {
    use super::super::types::Update;
    use super::*;
    use serde_json::json;

    fn update(v: serde_json::Value) -> Update {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn rights_hold_only_while_the_connection_is_on() {
        let connection = |on: bool| {
            update(json!({"update_id": 1, "business_connection": {
                "id": "c1", "user": {"id": 5, "first_name": "A"}, "user_chat_id": 5, "date": 1,
                "rights": {"can_reply": true, "can_edit_bio": true}, "is_enabled": on
            }}))
            .business_connection
            .unwrap()
        };
        assert!(connection(true).active_rights().can_reply);
        assert!(!connection(true).active_rights().can_manage_stories);
        assert_eq!(connection(false).active_rights(), BusinessRights::default());
    }

    #[test]
    fn the_two_sides_of_a_chat_are_told_apart() {
        let message = |from: i64, connection: Option<&str>| {
            let mut m = json!({"message_id": 1, "date": 1, "text": "x",
                "chat": {"id": 9, "type": "private", "first_name": "B"},
                "from": {"id": from, "first_name": "?"}});
            if let Some(c) = connection {
                m["business_connection_id"] = c.into();
            }
            let u = update(json!({"update_id": 1, "business_message": m}));
            u.business_message.unwrap().is_from_business_owner()
        };
        assert!(message(5, Some("c1")));
        assert!(!message(9, Some("c1")));
        assert!(!message(5, None));
    }

    #[test]
    fn deleted_messages_are_listed() {
        let u = update(json!({"update_id": 1, "deleted_business_messages": {
            "business_connection_id": "c1", "chat": {"id": 9, "type": "private"}, "message_ids": [3, 4]
        }}));
        assert_eq!(u.deleted_business_messages.unwrap().message_ids, [3, 4]);
    }
}
