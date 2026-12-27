//! Several files as one album.

use serde::Serialize;
use serde_json::json;

use super::{BotClient, InputFile, SendContext, TelegramError};
use crate::core::types::{Message, ParseMode};

/// How a file of an album is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum AlbumKind {
    /// A picture. A GIF goes as a document, because an album takes no animation.
    Photo,
    /// A video.
    Video,
    /// Music.
    Audio,
    /// A file as it is.
    Document,
}

impl AlbumKind {
    /// Whether both may be in one album: photos and videos mix, the others stay among themselves.
    fn mixes_with(self, other: Self) -> bool {
        let visual = |k| matches!(k, Self::Photo | Self::Video);
        self == other || (visual(self) && visual(other))
    }
}

/// One file of an album.
#[derive(Clone)]
#[non_exhaustive]
pub struct AlbumItem {
    /// How it is shown.
    pub kind: AlbumKind,
    /// What to send.
    pub file: InputFile,
    /// At most 1024 characters. With one caption, on the first file, Telegram shows it for the whole album.
    pub caption: Option<String>,
    /// How Telegram reads the caption; plain when absent.
    pub parse_mode: Option<ParseMode>,
}

impl AlbumItem {
    /// A file without a caption.
    pub fn new(kind: AlbumKind, file: InputFile) -> Self {
        Self {
            kind,
            file,
            caption: None,
            parse_mode: None,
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
}

/// Why files are not an album. Known before anything is uploaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AlbumError {
    /// Telegram takes 2 to 10 files.
    #[error("an album has 2 to 10 files")]
    Count,
    /// Music and documents stay among themselves.
    #[error("an album holds photos and videos, or only music, or only documents")]
    Mixed,
}

/// Parameters of `sendMediaGroup`. An album has no keyboard. Files to upload are in memory twice while they are
/// sent, so send large ones by their `file_id`.
#[derive(Clone)]
pub struct SendAlbum {
    chat_id: i64,
    items: Vec<AlbumItem>,
    context: SendContext,
}

crate::core::debug_only! {
    AlbumItem { kind, file }
    SendAlbum { chat_id, items }
}

impl SendAlbum {
    /// An album of these files, in this order.
    ///
    /// # Errors
    ///
    /// Telegram would refuse it, see [`AlbumError`].
    pub fn new(chat_id: i64, items: Vec<AlbumItem>) -> Result<Self, AlbumError> {
        if !(2..=10).contains(&items.len()) {
            return Err(AlbumError::Count);
        }
        let first = items.first().map(|i| i.kind);
        if !items
            .iter()
            .all(|i| first.is_some_and(|f| f.mixes_with(i.kind)))
        {
            return Err(AlbumError::Mixed);
        }
        Ok(Self {
            chat_id,
            items,
            context: SendContext::default(),
        })
    }

    /// Makes it an answer, puts it in a topic or sends it for a connected account.
    #[must_use]
    pub fn context(mut self, context: SendContext) -> Self {
        self.context = context;
        self
    }
}

#[derive(Serialize)]
struct AlbumParams<'a> {
    chat_id: i64,
    media: Vec<serde_json::Value>,
    #[serde(flatten)]
    context: &'a SendContext,
}

impl BotClient {
    /// Sends an album. The messages come back in the order of the files, one for each.
    pub async fn send_album(&self, album: &SendAlbum) -> Result<Vec<Message>, TelegramError> {
        let names: Vec<_> = (0..album.items.len()).map(|n| format!("file{n}")).collect();
        let mut files = Vec::new();
        let mut media = Vec::with_capacity(names.len());
        for (item, name) in album.items.iter().zip(&names) {
            let mut entry = json!({"type": item.kind, "media": item.file.attach(name, &mut files)});
            if let Some(caption) = &item.caption {
                entry["caption"] = json!(caption);
            }
            if let Some(mode) = item.parse_mode {
                entry["parse_mode"] = json!(mode);
            }
            media.push(entry);
        }
        let params = serde_json::to_value(AlbumParams {
            chat_id: album.chat_id,
            media,
            context: &album.context,
        })
        .map_err(|_| TelegramError::BadRequest)?;
        self.call_with_files("sendMediaGroup", &params, &files)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_album_is_checked_before_it_is_sent() {
        use AlbumKind::{Audio, Document, Photo, Video};
        let album = |kinds: &[AlbumKind]| {
            let items = kinds
                .iter()
                .map(|&k| AlbumItem::new(k, InputFile::FileId("f".into())))
                .collect();
            SendAlbum::new(1, items).err()
        };
        assert_eq!(album(&[Photo, Video, Photo]), None);
        assert_eq!(album(&[Audio, Audio]), None);
        assert_eq!(album(&[Document; 10]), None);
        assert_eq!(album(&[Photo, Document]), Some(AlbumError::Mixed));
        assert_eq!(album(&[Audio, Video]), Some(AlbumError::Mixed));
        assert_eq!(album(&[Photo]), Some(AlbumError::Count));
        assert_eq!(album(&[Photo; 11]), Some(AlbumError::Count));
        assert_eq!(album(&[]), Some(AlbumError::Count));
    }
}
