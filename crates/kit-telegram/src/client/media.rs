//! Messages with one file, and the text under it.

use serde::Serialize;
use serde_json::{Value, json};

use super::{BotClient, SendContext, TelegramError};
use crate::core::types::{InlineKeyboardMarkup, Message, ParseMode, ReplyMarkup};
use crate::multipart::FilePart;

crate::core::debug_only! {
    SendMedia { chat_id, file }
    EditMessageCaption { chat_id, message_id }
}

/// The kind only: an address or a file name may say who it is about.
impl std::fmt::Debug for InputFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::FileId(_) => "FileId",
            Self::Url(_) => "Url",
            Self::Upload { .. } => "Upload",
        })
    }
}

/// A file to send: already on Telegram, a public URL, or bytes to upload.
#[derive(Clone)]
#[non_exhaustive]
pub enum InputFile {
    /// The `file_id` of a file this bot has seen.
    FileId(String),
    /// A public address Telegram downloads from.
    Url(String),
    /// Bytes sent with the call.
    Upload {
        /// The name the recipient sees.
        filename: String,
        /// Media type, such as `image/png`.
        mime: String,
        /// The whole file; the client copies it once per try.
        data: Vec<u8>,
    },
}

/// Parameters of the calls that send one file, such as `sendPhoto`.
#[derive(Clone)]
#[non_exhaustive]
pub struct SendMedia {
    /// The chat to send to.
    pub chat_id: i64,
    /// What to send.
    pub file: InputFile,
    /// At most 1024 characters (Telegram).
    pub caption: Option<String>,
    /// How Telegram reads the caption; plain when absent.
    pub parse_mode: Option<ParseMode>,
    /// Buttons under the file, or the reply keyboard.
    pub reply_markup: Option<ReplyMarkup>,
    /// What it answers, its topic, and the account it is sent for.
    pub context: SendContext,
}

impl SendMedia {
    /// A file with no caption or keyboard.
    pub fn new(chat_id: i64, file: InputFile) -> Self {
        Self {
            chat_id,
            file,
            caption: None,
            parse_mode: None,
            reply_markup: None,
            context: SendContext::default(),
        }
    }

    /// Text under the file, at most 1024 characters.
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

    /// Attaches an inline or reply keyboard.
    #[must_use]
    pub fn markup(mut self, markup: impl Into<ReplyMarkup>) -> Self {
        self.reply_markup = Some(markup.into());
        self
    }

    /// Makes it an answer, puts it in a topic or sends it for a connected account.
    #[must_use]
    pub fn context(mut self, context: SendContext) -> Self {
        self.context = context;
        self
    }
}

/// Parameters of `editMessageCaption`. A `reply_markup` of `None` removes the message's keyboard.
#[derive(Clone, Serialize)]
#[non_exhaustive]
pub struct EditMessageCaption {
    /// The chat of the message.
    pub chat_id: i64,
    /// The message to change; only one the bot sent.
    pub message_id: i64,
    /// The new text under the file, at most 1024 characters. Empty removes it.
    pub caption: String,
    /// How Telegram reads the caption; plain when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_mode: Option<ParseMode>,
    /// The buttons afterwards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_markup: Option<InlineKeyboardMarkup>,
    /// The connection the message was sent through, for one of a connected account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub business_connection_id: Option<String>,
}

impl EditMessageCaption {
    /// Plain text, keyboard removed.
    pub fn new(chat_id: i64, message_id: i64, caption: impl Into<String>) -> Self {
        Self {
            chat_id,
            message_id,
            caption: caption.into(),
            parse_mode: None,
            reply_markup: None,
            business_connection_id: None,
        }
    }

    /// Interprets the caption as Telegram HTML; every interpolated value must already be escaped.
    #[must_use]
    pub fn html(mut self) -> Self {
        self.parse_mode = Some(ParseMode::Html);
        self
    }

    /// The keyboard the message has afterwards.
    #[must_use]
    pub fn markup(mut self, markup: InlineKeyboardMarkup) -> Self {
        self.reply_markup = Some(markup);
        self
    }

    /// The message was sent for a connected account, through this connection.
    #[must_use]
    pub fn business(mut self, connection_id: impl Into<String>) -> Self {
        self.business_connection_id = Some(connection_id.into());
        self
    }
}

/// What goes with the file.
#[derive(Serialize)]
struct MediaParams<'a> {
    chat_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    caption: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parse_mode: Option<ParseMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_markup: Option<&'a ReplyMarkup>,
    #[serde(flatten)]
    context: &'a SendContext,
}

impl InputFile {
    /// The file as the value of a parameter; one to upload becomes the part `name`, which the value names.
    pub(super) fn attach<'a>(&'a self, name: &'a str, files: &mut Vec<FilePart<'a>>) -> Value {
        match self {
            Self::FileId(s) | Self::Url(s) => json!(s),
            Self::Upload {
                filename,
                mime,
                data,
            } => {
                files.push(FilePart {
                    name,
                    filename,
                    mime,
                    data,
                });
                json!(format!("attach://{name}"))
            }
        }
    }
}

impl BotClient {
    async fn send_media(
        &self,
        method: &str,
        field: &str,
        m: &SendMedia,
    ) -> Result<Message, TelegramError> {
        let mut params = serde_json::to_value(MediaParams {
            chat_id: m.chat_id,
            caption: m.caption.as_deref(),
            parse_mode: m.parse_mode,
            reply_markup: m.reply_markup.as_ref(),
            context: &m.context,
        })
        .map_err(|_| TelegramError::BadRequest)?;
        let mut files = Vec::new();
        let file = m.file.attach(field, &mut files);
        // A single upload is the parameter itself.
        if files.is_empty() {
            params[field] = file;
        }
        self.call_with_files(method, &params, &files).await
    }

    /// Sends a picture with an optional caption.
    pub async fn send_photo(&self, m: &SendMedia) -> Result<Message, TelegramError> {
        self.send_media("sendPhoto", "photo", m).await
    }

    /// Sends a file without recompression.
    pub async fn send_document(&self, m: &SendMedia) -> Result<Message, TelegramError> {
        self.send_media("sendDocument", "document", m).await
    }

    /// Sends a voice note.
    pub async fn send_voice(&self, m: &SendMedia) -> Result<Message, TelegramError> {
        self.send_media("sendVoice", "voice", m).await
    }

    /// Sends a video that plays in the chat: MPEG-4, at most 50 MB.
    pub async fn send_video(&self, m: &SendMedia) -> Result<Message, TelegramError> {
        self.send_media("sendVideo", "video", m).await
    }

    /// Sends a square MPEG-4 of up to a minute that shows as a circle. It takes no caption and no address.
    pub async fn send_video_note(&self, m: &SendMedia) -> Result<Message, TelegramError> {
        self.send_media("sendVideoNote", "video_note", m).await
    }

    /// Sends a GIF, or a video without sound, that plays by itself.
    pub async fn send_animation(&self, m: &SendMedia) -> Result<Message, TelegramError> {
        self.send_media("sendAnimation", "animation", m).await
    }

    /// Sends music for the player: MP3 or M4A, at most 50 MB.
    pub async fn send_audio(&self, m: &SendMedia) -> Result<Message, TelegramError> {
        self.send_media("sendAudio", "audio", m).await
    }

    /// Sends a sticker. It takes no caption.
    pub async fn send_sticker(&self, m: &SendMedia) -> Result<Message, TelegramError> {
        self.send_media("sendSticker", "sticker", m).await
    }

    /// Replaces the text under a file. `NotModified` means it already is the same.
    pub async fn edit_message_caption(
        &self,
        m: &EditMessageCaption,
    ) -> Result<Message, TelegramError> {
        self.call("editMessageCaption", m).await
    }
}
