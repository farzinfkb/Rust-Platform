//! What messages of a group mean for the bot: whether they speak to it, and what changed in the group.

use super::types::{ChatKind, Message, MessageEntity, User};

/// The bot itself, to recognise it in messages. `getMe` gives both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotIdentity {
    /// The bot's own number.
    pub id: i64,
    /// `@` and the username in lower case.
    handle: Option<String>,
}

/// A change of a group that a service message tells of.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub enum GroupChange {
    /// The group became a supergroup and has a new id. Telegram says so in the old and in the new chat, and
    /// both give the same value here.
    Moved {
        /// The id until now.
        from: i64,
        /// The id from now on.
        to: i64,
    },
    /// It has another name.
    Renamed(String),
    /// The bot is new in the group.
    BotAdded,
    /// Others were added or joined.
    MembersAdded(Vec<User>),
    /// The bot was removed or left.
    BotLeft,
    /// Somebody else left or was removed.
    MemberLeft(User),
}

impl std::fmt::Debug for GroupChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Moved { from, to } => write!(f, "Moved({from} to {to})"),
            // A name says who meets there.
            Self::Renamed(_) => f.write_str("Renamed(..)"),
            Self::BotAdded => f.write_str("BotAdded"),
            Self::MembersAdded(users) => f.debug_tuple("MembersAdded").field(users).finish(),
            Self::BotLeft => f.write_str("BotLeft"),
            Self::MemberLeft(user) => f.debug_tuple("MemberLeft").field(user).finish(),
        }
    }
}

/// The message `m` answers. Telegram names the first message of a topic there when none is answered.
fn answered(m: &Message) -> Option<&Message> {
    m.reply_to_message
        .as_deref()
        .filter(|r| !(m.is_topic_message && m.message_thread_id == Some(r.message_id)))
}

impl BotIdentity {
    /// `username` with or without `@`.
    pub fn new(id: i64, username: Option<&str>) -> Self {
        let handle =
            username.map(|u| format!("@{}", u.trim_start_matches('@').to_ascii_lowercase()));
        Self { id, handle }
    }

    /// The change a service message tells of; `None` for a message somebody wrote.
    pub fn group_change(&self, m: &Message) -> Option<GroupChange> {
        if let Some(to) = m.migrate_to_chat_id {
            return Some(GroupChange::Moved {
                from: m.chat.id,
                to,
            });
        }
        if let Some(from) = m.migrate_from_chat_id {
            return Some(GroupChange::Moved {
                from,
                to: m.chat.id,
            });
        }
        if let Some(title) = &m.new_chat_title {
            return Some(GroupChange::Renamed(title.clone()));
        }
        if let Some(user) = &m.left_chat_member {
            return Some(if user.id == self.id {
                GroupChange::BotLeft
            } else {
                GroupChange::MemberLeft(User::clone(user))
            });
        }
        if m.group_chat_created || m.new_chat_members.iter().any(|u| u.id == self.id) {
            return Some(GroupChange::BotAdded);
        }
        (!m.new_chat_members.is_empty())
            .then(|| GroupChange::MembersAdded(m.new_chat_members.clone()))
    }

    /// Whether the message speaks to the bot: it answers one of its messages, mentions it, or holds a command
    /// with its name (`/help@this_bot`).
    pub fn is_addressed_by(&self, m: &Message) -> bool {
        let author = answered(m).and_then(|r| r.from.as_ref());
        if author.is_some_and(|u| u.id == self.id) {
            return true;
        }
        let (text, entities) = match &m.text {
            Some(text) => (text.as_str(), &m.entities),
            None => (
                m.caption.as_deref().unwrap_or_default(),
                &m.caption_entities,
            ),
        };
        entities.iter().any(|e| self.is_named_by(e, text))
    }

    fn is_named_by(&self, entity: &MessageEntity, text: &str) -> bool {
        if entity.kind == "text_mention" {
            return entity.user.as_ref().is_some_and(|u| u.id == self.id);
        }
        let (Some(handle), Some(part)) = (&self.handle, entity.slice(text)) else {
            return false;
        };
        let part = part.to_ascii_lowercase();
        match entity.kind.as_str() {
            "mention" => part == *handle,
            "bot_command" => part.ends_with(handle.as_str()),
            _ => false,
        }
    }

    /// Whether the message of a group shows that the bot is given every message there: it is an admin, or its
    /// privacy mode was off when it joined. Otherwise Telegram keeps back what is not addressed to the bot,
    /// and a message like this one would not have come. `false` proves nothing.
    ///
    /// An answer proves nothing either: Telegram also passes on answers to what was addressed to the bot.
    pub fn shows_full_access(&self, m: &Message) -> bool {
        let written = m.text_or_caption().is_some() || m.attachment().is_some();
        let via_us = m.via_bot.as_ref().is_some_and(|b| b.id == self.id);
        let command = m
            .text_or_caption()
            .is_some_and(|t| t.trim_start().starts_with('/'));
        // A post of a channel the bot is in reaches it in any mode.
        let person = m.sender_chat.is_none() && m.from.as_ref().is_some_and(|u| !u.is_bot);
        // In a topic the bot opened, any message may count as an answer to it.
        let by_us = |r: &Message| r.from.as_ref().is_some_and(|u| u.id == self.id);
        let answers = answered(m).is_some() || m.reply_to_message.as_deref().is_some_and(by_us);
        let group = matches!(m.chat.kind, ChatKind::Group | ChatKind::Supergroup);
        group && written && person && !via_us && !command && !answers && !self.is_addressed_by(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn message(content: Value) -> Message {
        let mut m = json!({"message_id": 1, "from": {"id": 5},
            "chat": {"id": -7, "type": "supergroup", "title": "G", "is_forum": true}});
        for (k, v) in content.as_object().unwrap() {
            m[k] = v.clone();
        }
        serde_json::from_value(m).unwrap()
    }

    fn bot() -> BotIdentity {
        BotIdentity::new(99, Some("@Example_Bot"))
    }

    #[test]
    fn service_messages_tell_what_changed() {
        let change = |v| bot().group_change(&message(v));
        assert_eq!(
            change(json!({"migrate_to_chat_id": -100})),
            Some(GroupChange::Moved { from: -7, to: -100 })
        );
        assert_eq!(
            change(json!({"migrate_from_chat_id": -3})),
            Some(GroupChange::Moved { from: -3, to: -7 })
        );
        assert_eq!(
            change(json!({"new_chat_title": "N"})),
            Some(GroupChange::Renamed("N".into()))
        );
        assert_eq!(
            change(json!({"left_chat_member": {"id": 99}})),
            Some(GroupChange::BotLeft)
        );
        assert!(matches!(
            change(json!({"left_chat_member": {"id": 5}})),
            Some(GroupChange::MemberLeft(u)) if u.id == 5
        ));
        assert_eq!(
            change(json!({"group_chat_created": true})),
            Some(GroupChange::BotAdded)
        );
        assert_eq!(
            change(json!({"new_chat_members": [{"id": 5}, {"id": 99}]})),
            Some(GroupChange::BotAdded)
        );
        assert!(matches!(
            change(json!({"new_chat_members": [{"id": 5}]})),
            Some(GroupChange::MembersAdded(u)) if u.len() == 1
        ));
        assert_eq!(change(json!({"text": "hello"})), None);
    }

    #[test]
    fn a_message_speaks_to_the_bot_by_mention_answer_or_command() {
        let spoken = |v| bot().is_addressed_by(&message(v));
        let entity = |kind: &str, offset: u32, length: u32| json!([{"type": kind, "offset": offset, "length": length}]);
        // The offset counts UTF-16 units, two for the emoji.
        assert!(spoken(
            json!({"text": "🙂 @example_BOT hi", "entities": entity("mention", 3, 12)})
        ));
        assert!(spoken(
            json!({"caption": "@example_bot", "caption_entities": entity("mention", 0, 12)})
        ));
        assert!(spoken(
            json!({"text": "/help@example_bot", "entities": entity("bot_command", 0, 17)})
        ));
        assert!(spoken(json!({"text": "you", "entities":
            [{"type": "text_mention", "offset": 0, "length": 3, "user": {"id": 99}}]})));
        assert!(spoken(json!({"text": "x", "reply_to_message":
            {"message_id": 0, "chat": {"id": -7, "type": "supergroup"}, "from": {"id": 99}}})));

        assert!(!spoken(
            json!({"text": "@example_bot2", "entities": entity("mention", 0, 13)})
        ));
        assert!(!spoken(
            json!({"text": "/help@other_bot", "entities": entity("bot_command", 0, 15)})
        ));
        assert!(!spoken(
            json!({"text": "/help", "entities": entity("bot_command", 0, 5)})
        ));
        assert!(!spoken(
            json!({"text": "x", "entities": entity("mention", 5, 4_000_000_000)})
        ));
        let nameless = BotIdentity::new(99, None);
        assert!(!nameless.is_addressed_by(&message(
            json!({"text": "@example_bot", "entities": entity("mention", 0, 12)})
        )));
    }

    #[test]
    fn full_access_is_shown_only_by_what_privacy_mode_keeps_back() {
        let shown = |v| bot().shows_full_access(&message(v));
        assert!(shown(json!({"text": "hello all"})));
        assert!(!shown(json!({"text": "/help"})));
        assert!(!shown(json!({"text": "x", "via_bot": {"id": 99}})));
        assert!(!shown(
            json!({"text": "x", "sender_chat": {"id": -9, "type": "channel"}})
        ));
        assert!(!shown(json!({"new_chat_title": "N"})));
        assert!(!shown(
            json!({"text": "x", "chat": {"id": 5, "type": "private"}})
        ));
        let to = |id: i64| json!({"message_id": id, "chat": {"id": -7, "type": "supergroup"}, "from": {"id": 5}});
        assert!(!shown(json!({"text": "x", "reply_to_message": to(3)})));
        assert!(shown(
            json!({"text": "x", "reply_to_message": to(3), "message_thread_id": 3, "is_topic_message": true})
        ));
    }

    #[test]
    fn a_topic_the_bot_opened_is_not_a_question_to_it() {
        let first =
            json!({"message_id": 3, "chat": {"id": -7, "type": "supergroup"}, "from": {"id": 99}});
        let spoken = |topic: bool, thread: i64| {
            bot().is_addressed_by(&message(json!({"text": "x", "reply_to_message": first,
                "message_thread_id": thread, "is_topic_message": topic})))
        };
        assert!(!spoken(true, 3));
        let written = message(json!({"text": "x", "reply_to_message": first,
            "message_thread_id": 3, "is_topic_message": true}));
        assert!(!bot().shows_full_access(&written));
        assert!(spoken(true, 2));
        // Outside of topics the thread is named after the answered message.
        assert!(spoken(false, 3));
    }

    #[test]
    fn debug_of_a_change_shows_no_name() {
        let change = bot().group_change(&message(json!({"new_chat_title": "Zed"})));
        assert_eq!(format!("{change:?}"), "Some(Renamed(..))");
    }
}
