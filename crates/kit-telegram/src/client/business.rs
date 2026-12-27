//! Calls for an account that is connected to the bot, see [`crate::core::business`].

use serde::Deserialize;
use serde_json::json;

use super::{BotClient, TelegramError};
use crate::core::business::BusinessConnection;
use crate::core::types::{InlineKeyboardMarkup, Message, ParseMode};
use crate::multipart::FilePart;

/// How long a story stays up. Telegram takes no other time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StoryPeriod {
    /// Six hours.
    Hours6,
    /// Twelve hours.
    Hours12,
    /// A day.
    Hours24,
    /// Two days.
    Hours48,
}

impl StoryPeriod {
    /// The time in seconds.
    pub fn seconds(self) -> u32 {
        3600 * match self {
            Self::Hours6 => 6,
            Self::Hours12 => 12,
            Self::Hours24 => 24,
            Self::Hours48 => 48,
        }
    }
}

/// The picture or video of a story. It is always uploaded: Telegram takes neither a `file_id` nor an address
/// here.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub enum StoryContent<'a> {
    /// A JPEG of 1080 by 1920 pixels, at most 10 MB.
    Photo(&'a [u8]),
    /// An MPEG-4 with H.265 of 720 by 1280 pixels, at most 60 seconds and 30 MB.
    Video(&'a [u8]),
}

impl std::fmt::Debug for StoryContent<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, data) = match self {
            Self::Photo(d) => ("Photo", d),
            Self::Video(d) => ("Video", d),
        };
        write!(f, "{kind}({} bytes)", data.len())
    }
}

/// Parameters of `postStory`.
#[derive(Clone)]
#[non_exhaustive]
pub struct PostStory<'a> {
    /// The connection of the account.
    pub business_connection_id: String,
    /// The picture or video.
    pub content: StoryContent<'a>,
    /// How long it stays up.
    pub period: StoryPeriod,
    /// At most 2048 characters.
    pub caption: Option<String>,
    /// How Telegram reads the caption; plain when absent.
    pub parse_mode: Option<ParseMode>,
}

crate::core::debug_only! {
    PostStory<'_> { content, period }
}

impl<'a> PostStory<'a> {
    /// A story without a caption.
    pub fn new(
        connection_id: impl Into<String>,
        content: StoryContent<'a>,
        period: StoryPeriod,
    ) -> Self {
        Self {
            business_connection_id: connection_id.into(),
            content,
            period,
            caption: None,
            parse_mode: None,
        }
    }

    /// Text under it, at most 2048 characters.
    #[must_use]
    pub fn caption(mut self, caption: impl Into<String>) -> Self {
        self.caption = Some(caption.into());
        self
    }

    /// Interprets the caption as Telegram HTML; every interpolated value must already be escaped.
    #[must_use]
    pub fn html(mut self) -> Self {
        self.parse_mode = Some(ParseMode::Html);
        self
    }
}

#[derive(Deserialize)]
struct Story {
    id: i64,
}

/// Most ids `deleteBusinessMessages` takes.
const MAX_DELETED: usize = 100;

impl BotClient {
    /// The connection as it is now, for a host that missed an update or lost its copy.
    pub async fn get_business_connection(
        &self,
        connection_id: &str,
    ) -> Result<BusinessConnection, TelegramError> {
        let p = json!({"business_connection_id": connection_id});
        self.call("getBusinessConnection", &p).await
    }

    /// Deletes messages of one chat of the account, 1 to 100 at a time (else `BadRequest`, and nothing is
    /// sent). It needs `can_delete_sent_messages` for those of the bot and `can_delete_all_messages` for others.
    pub async fn delete_business_messages(
        &self,
        connection_id: &str,
        message_ids: &[i64],
    ) -> Result<(), TelegramError> {
        if message_ids.is_empty() || message_ids.len() > MAX_DELETED {
            return Err(TelegramError::BadRequest);
        }
        let p = json!({"business_connection_id": connection_id, "message_ids": message_ids});
        self.call::<bool>("deleteBusinessMessages", &p)
            .await
            .map(|_| ())
    }

    /// [`BotClient::edit_message_reply_markup`] for a message sent through a connection.
    pub async fn edit_business_message_reply_markup(
        &self,
        connection_id: &str,
        chat_id: i64,
        message_id: i64,
        markup: Option<&InlineKeyboardMarkup>,
    ) -> Result<Message, TelegramError> {
        let mut p = json!({
            "business_connection_id": connection_id, "chat_id": chat_id, "message_id": message_id
        });
        if let Some(m) = markup {
            p["reply_markup"] = json!(m);
        }
        self.call("editMessageReplyMarkup", &p).await
    }

    /// Posts a story for the account and returns its id. It needs `can_manage_stories`.
    pub async fn post_story(&self, s: &PostStory<'_>) -> Result<i64, TelegramError> {
        let (kind, filename, mime, data) = match s.content {
            StoryContent::Photo(d) => ("photo", "story.jpg", "image/jpeg", d),
            StoryContent::Video(d) => ("video", "story.mp4", "video/mp4", d),
        };
        let mut p = json!({
            "business_connection_id": s.business_connection_id,
            "content": {"type": kind, kind: "attach://story"},
            "active_period": s.period.seconds(),
        });
        if let Some(c) = &s.caption {
            p["caption"] = json!(c);
        }
        if let Some(mode) = s.parse_mode {
            p["parse_mode"] = json!(mode);
        }
        let file = FilePart {
            name: "story",
            filename,
            mime,
            data,
        };
        let story: Story = self.call_with_files("postStory", &p, &[file]).await?;
        Ok(story.id)
    }

    /// Takes a story down that the bot posted for the account.
    pub async fn delete_story(
        &self,
        connection_id: &str,
        story_id: i64,
    ) -> Result<(), TelegramError> {
        let p = json!({"business_connection_id": connection_id, "story_id": story_id});
        self.call::<bool>("deleteStory", &p).await.map(|_| ())
    }
}
