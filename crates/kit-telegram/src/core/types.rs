//! Bot API types we use. Unknown fields are ignored on input.

use serde::{Deserialize, Serialize};

use super::debug_only;

debug_only! {
    User { id, is_bot }
    PhotoSize { width, height, file_size }
    Document { file_size }
    Voice { duration, file_size }
    MessageEntity { kind, offset, length }
    CallbackQuery { from, message }
    CopyText {}
    DisabledButton {}
    InlineKeyboardButton { style, disabled }
    KeyboardButton { style }
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Message")
            .field("message_id", &self.message_id)
            .field("chat", &self.chat)
            .field("from", &self.from)
            .field("kind", &self.kind())
            .finish_non_exhaustive()
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One webhook delivery. At most one of the optional parts is set; other update kinds arrive with
/// all of them absent.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Update {
    /// Grows with every update of the bot; the key to tell a repeated delivery.
    pub update_id: i64,
    /// A new message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    /// A press on an inline button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_query: Option<CallbackQuery>,
    /// The bot's own membership in a chat changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub my_chat_member: Option<ChatMemberUpdated>,
}

/// A Telegram account. `id` is the stable identity; names and `username` are user-chosen and may
/// change.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct User {
    /// The person's number; also the id of their private chat.
    pub id: i64,
    /// Whether it is a bot.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_bot: bool,
    /// As the person wrote it.
    #[serde(default)]
    pub first_name: String,
    /// As the person wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_name: Option<String>,
    /// Without `@`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Language of the person's app, such as `fa` or `en-US`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_code: Option<String>,
}

impl User {
    /// A person with nothing but a first name, for tests and made-up data.
    pub fn new(id: i64, first_name: impl Into<String>) -> Self {
        Self {
            id,
            is_bot: false,
            first_name: first_name.into(),
            last_name: None,
            username: None,
            language_code: None,
        }
    }
}

/// Kind of a chat; kinds added by Telegram later decode as `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatKind {
    /// One person and the bot.
    Private,
    /// A small group.
    Group,
    /// A group with more features, or one that grew.
    Supergroup,
    /// A channel.
    Channel,
    /// A kind this kit does not know.
    #[serde(other)]
    Other,
}

/// The chat a message belongs to. For a private chat `id` equals the user's id; groups and channels
/// have negative ids.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Chat {
    /// Its number; that of a group changes when it becomes a supergroup.
    pub id: i64,
    /// What kind of chat it is.
    #[serde(rename = "type")]
    pub kind: ChatKind,
}

/// One resolution of a photo.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct PhotoSize {
    /// Handle for re-sending or downloading; differs per bot.
    pub file_id: String,
    /// Same for the same file across messages and bots; cannot be used to download.
    pub file_unique_id: String,
    /// In pixels.
    pub width: u32,
    /// In pixels.
    pub height: u32,
    /// In bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
}

/// A file sent as an attachment. `file_name` and `mime_type` are whatever the sender's client
/// claimed.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Document {
    /// Handle for re-sending or downloading; differs per bot.
    pub file_id: String,
    /// Same for the same file across messages and bots; cannot be used to download.
    pub file_unique_id: String,
    /// The name on the sender's device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// Media type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// In bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
}

/// A voice note; `duration` is in seconds.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Voice {
    /// Handle for re-sending or downloading; differs per bot.
    pub file_id: String,
    /// Same for the same file across messages and bots; cannot be used to download.
    pub file_unique_id: String,
    /// In seconds.
    pub duration: u32,
    /// Media type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// In bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
}

/// A marked span of a message text (command, link, mention). `offset` and `length` count UTF-16
/// code units, not bytes or chars.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct MessageEntity {
    /// Such as `bot_command`, `url`, `mention` or `custom_emoji`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Where it starts.
    pub offset: u32,
    /// How long it is.
    pub length: u32,
    /// The address behind a `text_link`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Which emoji a `custom_emoji` is; the text holds an ordinary one in its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_emoji_id: Option<String>,
}

/// Content that is there but not read; its fields (a phone number, a place) are not kept.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
pub struct Present {}

/// An incoming or sent message, reduced to the parts the bot reads.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Message {
    /// Unique in its chat only.
    pub message_id: i64,
    /// Who sent it; absent in channels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<User>,
    /// Where it was sent.
    pub chat: Chat,
    /// Unix time in seconds.
    #[serde(default)]
    pub date: i64,
    /// The text of a text message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Marked spans of `text`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entities: Vec<MessageEntity>,
    /// The text under a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    /// Marked spans of `caption`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caption_entities: Vec<MessageEntity>,
    /// The photo in several sizes; see [`Message::largest_photo`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<Vec<PhotoSize>>,
    /// A file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<Document>,
    /// A voice note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<Voice>,
    /// Content of the kinds no bot here reads, kept only so it can be told apart from a service
    /// message (see [`Message::has_unread_content`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<Present>,
    /// A round video.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_note: Option<Present>,
    /// A GIF or a silent video.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation: Option<Present>,
    /// A music file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<Present>,
    /// A sticker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticker: Option<Present>,
    /// A shared phone number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact: Option<Present>,
    /// A shared place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Present>,
}

impl Message {
    /// What the message is, for `Debug`.
    fn kind(&self) -> &'static str {
        if self.photo.is_some() {
            "photo"
        } else if self.document.is_some() {
            "document"
        } else if self.voice.is_some() {
            "voice"
        } else if self.text.is_some() {
            "text"
        } else if self.has_unread_content() {
            "other content"
        } else {
            "service"
        }
    }

    /// Whether the message carries something a person sent that is not text, a photo, a
    /// document or a voice note.
    pub fn has_unread_content(&self) -> bool {
        [
            &self.video,
            &self.video_note,
            &self.animation,
            &self.audio,
            &self.sticker,
            &self.contact,
            &self.location,
        ]
        .iter()
        .any(|c| c.is_some())
    }

    /// The largest photo size (Telegram sends several), if the message has a photo.
    pub fn largest_photo(&self) -> Option<&PhotoSize> {
        self.photo
            .as_deref()?
            .iter()
            .max_by_key(|p| u64::from(p.width) * u64::from(p.height))
    }
}

/// A press on an inline button. `id` must be answered or the client keeps spinning; `message` is
/// absent for very old messages.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct CallbackQuery {
    /// For [`BotClient::answer_callback_query`](crate::BotClient::answer_callback_query).
    pub id: String,
    /// Who pressed.
    pub from: User,
    /// The message with the button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    /// The button's `callback_data`, as the client sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

/// A user's role in a chat, including the bot's own (`kicked` in a private chat means the user
/// blocked it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatMemberStatus {
    /// Owns the chat.
    Creator,
    /// Has extra rights.
    Administrator,
    /// Is in the chat.
    Member,
    /// Has fewer rights, and may be in the chat or not.
    Restricted,
    /// Is not in the chat and may join.
    Left,
    /// Is banned; in a private chat, the person blocked the bot.
    Kicked,
    /// A role this kit does not know.
    #[serde(other)]
    Unknown,
}

/// A user together with their role in one chat.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct ChatMember {
    /// The role.
    pub status: ChatMemberStatus,
    /// Whose role it is.
    pub user: User,
    /// Only sent for `restricted`: whether the user is currently in the chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_member: Option<bool>,
}

impl ChatMember {
    /// Whether the user is currently in the chat (creator, administrator, member, or a
    /// restricted user who is still a member).
    pub fn is_present(&self) -> bool {
        match self.status {
            ChatMemberStatus::Creator
            | ChatMemberStatus::Administrator
            | ChatMemberStatus::Member => true,
            ChatMemberStatus::Restricted => self.is_member.unwrap_or(false),
            ChatMemberStatus::Left | ChatMemberStatus::Kicked | ChatMemberStatus::Unknown => false,
        }
    }
}

/// A change of someone's membership; `old` and `new` give the transition.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct ChatMemberUpdated {
    /// Where it changed.
    pub chat: Chat,
    /// Who changed it.
    pub from: User,
    /// Unix time in seconds.
    pub date: i64,
    /// The role before.
    pub old_chat_member: ChatMember,
    /// The role now.
    pub new_chat_member: ChatMember,
}

/// Button colour; absent means the client's default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ButtonStyle {
    /// The accent colour.
    Primary,
    /// Green.
    Success,
    /// Red.
    Danger,
}

/// Text a button puts on the clipboard when pressed.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct CopyText {
    /// What is copied.
    pub text: String,
}

/// What makes a button do nothing. Telegram has given it no content so far.
#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct DisabledButton {}

/// A button under a message. It needs exactly one of `callback_data`, `url`, `copy_text` and `disabled`
/// unless the constructor left it to be checked by
/// [`Keyboard::build`](super::keyboard::Keyboard::build).
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct InlineKeyboardButton {
    /// The label.
    pub text: String,
    /// Sent back to the bot, 1 to 64 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_data: Option<String>,
    /// Opened by the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Copied by the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_text: Option<CopyText>,
    /// The colour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<ButtonStyle>,
    /// Greyed out and without an action; see [`disabled`](Self::disabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<DisabledButton>,
    /// Id of a custom emoji shown before the label. Telegram shows it only for some bots; see
    /// [`icon`](Self::icon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_custom_emoji_id: Option<String>,
}

impl InlineKeyboardButton {
    fn base(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            callback_data: None,
            url: None,
            copy_text: None,
            style: None,
            disabled: None,
            icon_custom_emoji_id: None,
        }
    }

    /// A button that sends `data` back as a callback query (at most 64 bytes).
    pub fn callback(text: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            callback_data: Some(data.into()),
            ..Self::base(text)
        }
    }

    /// A button that opens `url`.
    pub fn url(text: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            url: Some(url.into()),
            ..Self::base(text)
        }
    }

    /// A button that copies `copy` to the clipboard without contacting the bot.
    pub fn copy_text(text: impl Into<String>, copy: impl Into<String>) -> Self {
        Self {
            copy_text: Some(CopyText { text: copy.into() }),
            ..Self::base(text)
        }
    }

    /// Sets the colour.
    #[must_use]
    pub fn style(mut self, style: ButtonStyle) -> Self {
        self.style = Some(style);
        self
    }

    /// Shows the button greyed out; pressing it does nothing (used for sold-out plans). It takes the place
    /// of the button's action: with both, Telegram shows an ordinary button.
    #[must_use]
    pub fn disabled(mut self) -> Self {
        self.callback_data = None;
        self.url = None;
        self.copy_text = None;
        self.disabled = Some(DisabledButton {});
        self
    }

    /// Puts the custom emoji `custom_emoji_id` before the label. It works for a bot that bought additional
    /// usernames on Fragment, and for one whose owner has Telegram Premium in the messages that the bot
    /// itself sends to private chats, groups and supergroups.
    #[must_use]
    pub fn icon(mut self, custom_emoji_id: impl Into<String>) -> Self {
        self.icon_custom_emoji_id = Some(custom_emoji_id.into());
        self
    }
}

/// The buttons under one message, row by row.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
pub struct InlineKeyboardMarkup {
    /// The rows, from top to bottom.
    pub inline_keyboard: Vec<Vec<InlineKeyboardButton>>,
}

/// A key of the reply keyboard: pressing it sends `text` as an ordinary message, so the bot
/// recognises it by its label.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct KeyboardButton {
    /// The label, and what is sent.
    pub text: String,
    /// The colour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<ButtonStyle>,
    /// Id of a custom emoji shown before the label. Telegram shows it only for some bots; see
    /// [`icon`](Self::icon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_custom_emoji_id: Option<String>,
}

impl KeyboardButton {
    /// A key without a colour.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: None,
            icon_custom_emoji_id: None,
        }
    }

    /// Sets the colour.
    #[must_use]
    pub fn style(mut self, style: ButtonStyle) -> Self {
        self.style = Some(style);
        self
    }

    /// Puts the custom emoji `custom_emoji_id` before the label. It works for a bot that bought additional
    /// usernames on Fragment, and for one whose owner has Telegram Premium in the messages that the bot
    /// itself sends to private chats, groups and supergroups.
    #[must_use]
    pub fn icon(mut self, custom_emoji_id: impl Into<String>) -> Self {
        self.icon_custom_emoji_id = Some(custom_emoji_id.into());
        self
    }
}

/// The persistent reply keyboard (`is_persistent`, `resize_keyboard`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReplyKeyboardMarkup {
    /// The rows, from top to bottom.
    pub keyboard: Vec<Vec<KeyboardButton>>,
    /// Whether it stays when the person opens the letter keyboard.
    pub is_persistent: bool,
    /// Whether it is only as high as its keys.
    pub resize_keyboard: bool,
}

impl ReplyKeyboardMarkup {
    /// A keyboard that stays visible and is sized to its keys, as the bot's main menu is.
    pub fn persistent(rows: Vec<Vec<KeyboardButton>>) -> Self {
        Self {
            keyboard: rows,
            is_persistent: true,
            resize_keyboard: true,
        }
    }
}

/// A command shown in Telegram's command menu; `command` has no leading `/`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct BotCommand {
    /// 1 to 32 characters: `a` to `z`, digits and `_`.
    pub command: String,
    /// At most 256 characters.
    pub description: String,
}

/// Any `reply_markup` a send method accepts.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ReplyMarkup {
    /// Buttons under the message.
    Inline(InlineKeyboardMarkup),
    /// Keys in place of the letter keyboard.
    Reply(ReplyKeyboardMarkup),
    /// Takes the reply keyboard away.
    Remove {
        /// Always `true`.
        remove_keyboard: bool,
    },
}

/// How Telegram interprets markup in a text; absent means plain text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum ParseMode {
    /// Telegram's subset of HTML.
    #[serde(rename = "HTML")]
    Html,
    /// Telegram's Markdown, second version.
    #[serde(rename = "MarkdownV2")]
    MarkdownV2,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn update_parses_and_ignores_unknown_fields() {
        let u: Update = serde_json::from_value(json!({
            "update_id": 7, "future_field": {"x": 1},
            "message": {
                "message_id": 1, "date": 5, "new_unknown": true,
                "chat": {"id": 42, "type": "private", "first_name": "x"},
                "from": {"id": 42, "is_bot": false, "first_name": "A", "language_code": "fa"},
                "text": "/start", "entities": [{"type": "bot_command", "offset": 0, "length": 6}]
            }
        }))
        .unwrap();
        let m = u.message.unwrap();
        assert_eq!(m.chat.kind, ChatKind::Private);
        assert_eq!(m.entities[0].kind, "bot_command");
    }

    #[test]
    fn a_custom_emoji_keeps_its_id_in_text_and_caption() {
        let m: Message = serde_json::from_value(json!({
            "message_id": 1, "chat": {"id": 1, "type": "private"}, "text": "🙂",
            "entities": [{"type": "custom_emoji", "offset": 0, "length": 2, "custom_emoji_id": "53"}],
            "caption_entities": [
                {"type": "custom_emoji", "offset": 0, "length": 2, "custom_emoji_id": "54"},
                {"type": "bold", "offset": 0, "length": 2}
            ]
        }))
        .unwrap();
        assert_eq!(m.entities[0].kind, "custom_emoji");
        assert_eq!(m.entities[0].custom_emoji_id.as_deref(), Some("53"));
        assert_eq!(m.caption_entities[0].custom_emoji_id.as_deref(), Some("54"));
        assert_eq!(m.caption_entities[1].custom_emoji_id, None);
    }

    #[test]
    fn debug_shows_no_label_and_no_emoji() {
        let entity: MessageEntity = serde_json::from_value(
            json!({"type": "custom_emoji", "offset": 0, "length": 2, "custom_emoji_id": "5377"}),
        )
        .unwrap();
        let shown = format!(
            "{entity:?} {:?} {:?}",
            InlineKeyboardButton::callback("Label", "a:1").icon("5377"),
            KeyboardButton::new("Label").icon("5377")
        );
        assert!(
            !shown.contains("5377") && !shown.contains("Label"),
            "{shown}"
        );
    }

    #[test]
    fn both_kinds_of_buttons_take_an_icon() {
        assert_eq!(
            serde_json::to_value(InlineKeyboardButton::callback("x", "a:1").icon("53")).unwrap(),
            json!({"text": "x", "callback_data": "a:1", "icon_custom_emoji_id": "53"})
        );
        assert_eq!(
            serde_json::to_value(KeyboardButton::new("x").icon("53")).unwrap(),
            json!({"text": "x", "icon_custom_emoji_id": "53"})
        );
    }

    #[test]
    fn photo_document_voice_and_unknown_chat_kind() {
        let m: Message = serde_json::from_value(json!({
            "message_id": 2, "chat": {"id": 1, "type": "forum_thing"},
            "photo": [
                {"file_id": "a", "file_unique_id": "ua", "width": 90, "height": 90},
                {"file_id": "b", "file_unique_id": "ub", "width": 800, "height": 600}
            ],
            "document": {"file_id": "d", "file_unique_id": "ud", "file_name": "r.pdf"},
            "voice": {"file_id": "v", "file_unique_id": "uv", "duration": 3}
        }))
        .unwrap();
        assert_eq!(m.chat.kind, ChatKind::Other);
        assert_eq!(m.largest_photo().unwrap().file_id, "b");
        assert_eq!(m.document.unwrap().file_name.as_deref(), Some("r.pdf"));
        assert_eq!(m.voice.unwrap().duration, 3);
    }

    #[test]
    fn chat_member_presence() {
        let member = |v| -> ChatMember {
            serde_json::from_value(json!({"user": {"id": 1}, "status": v})).unwrap()
        };
        assert!(member("member").is_present());
        assert!(member("creator").is_present());
        assert!(!member("left").is_present());
        assert!(!member("kicked").is_present());
        assert!(!member("something_new").is_present());
        let r: ChatMember = serde_json::from_value(
            json!({"user": {"id": 1}, "status": "restricted", "is_member": true}),
        )
        .unwrap();
        assert!(r.is_present());
    }

    #[test]
    fn button_serializes_new_fields_only_when_set() {
        let b = InlineKeyboardButton::callback("x", "a:1").style(ButtonStyle::Danger);
        assert_eq!(
            serde_json::to_value(&b).unwrap(),
            json!({"text": "x", "callback_data": "a:1", "style": "danger"})
        );
        let off = json!({"text": "x", "disabled": {}});
        for b in [
            InlineKeyboardButton::callback("x", "a:1"),
            InlineKeyboardButton::url("x", "https://example.org"),
            InlineKeyboardButton::copy_text("x", "TXT"),
        ] {
            let b = b.disabled();
            assert_eq!(serde_json::to_value(&b).unwrap(), off);
            assert_eq!(
                serde_json::from_value::<InlineKeyboardButton>(off.clone()).unwrap(),
                b
            );
        }
        let c = InlineKeyboardButton::copy_text("c", "TXT");
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            json!({"text": "c", "copy_text": {"text": "TXT"}})
        );
        assert_eq!(
            serde_json::to_value(KeyboardButton::new("a")).unwrap(),
            json!({"text": "a"})
        );
        assert_eq!(
            serde_json::to_value(KeyboardButton::new("a").style(ButtonStyle::Success)).unwrap(),
            json!({"text": "a", "style": "success"})
        );
        let r = ReplyKeyboardMarkup::persistent(vec![vec![KeyboardButton::new("a")]]);
        assert_eq!(
            serde_json::to_value(ReplyMarkup::Reply(r)).unwrap()["is_persistent"],
            json!(true)
        );
    }
}
