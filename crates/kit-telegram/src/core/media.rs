//! What a message carries besides text: files, places, cards and polls.

use serde::{Deserialize, Serialize};

use super::{
    debug_only,
    types::{Document, Message, PhotoSize, Voice},
};

debug_only! {
    Video { duration, file_size }
    VideoNote { duration, file_size }
    Animation { duration, file_size }
    Audio { duration, file_size }
    Sticker { is_animated, is_video, file_size }
    Contact {}
    Location {}
    Venue {}
    Poll { total_voter_count }
    PollOption { voter_count }
}

/// A video.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Video {
    /// Handle for re-sending or downloading; differs per bot.
    pub file_id: String,
    /// Same for the same file across messages and bots; cannot be used to download.
    #[serde(default)]
    pub file_unique_id: String,
    /// In pixels.
    #[serde(default)]
    pub width: u32,
    /// In pixels.
    #[serde(default)]
    pub height: u32,
    /// In seconds.
    #[serde(default)]
    pub duration: u32,
    /// The name on the sender's device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// Media type, as the sender's app claims.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// In bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
}

/// A round video, which is always MPEG-4.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct VideoNote {
    /// Handle for re-sending or downloading; differs per bot.
    pub file_id: String,
    /// Same for the same file across messages and bots; cannot be used to download.
    #[serde(default)]
    pub file_unique_id: String,
    /// Diameter in pixels.
    #[serde(default)]
    pub length: u32,
    /// In seconds.
    #[serde(default)]
    pub duration: u32,
    /// In bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
}

/// A GIF, or a video without sound.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Animation {
    /// Handle for re-sending or downloading; differs per bot.
    pub file_id: String,
    /// Same for the same file across messages and bots; cannot be used to download.
    #[serde(default)]
    pub file_unique_id: String,
    /// In pixels.
    #[serde(default)]
    pub width: u32,
    /// In pixels.
    #[serde(default)]
    pub height: u32,
    /// In seconds.
    #[serde(default)]
    pub duration: u32,
    /// The name on the sender's device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// Media type, as the sender's app claims.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// In bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
}

/// A music file.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Audio {
    /// Handle for re-sending or downloading; differs per bot.
    pub file_id: String,
    /// Same for the same file across messages and bots; cannot be used to download.
    #[serde(default)]
    pub file_unique_id: String,
    /// In seconds.
    #[serde(default)]
    pub duration: u32,
    /// From the tags of the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performer: Option<String>,
    /// From the tags of the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The name on the sender's device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// Media type, as the sender's app claims.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// In bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
}

/// How a sticker is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StickerFormat {
    /// A WebP picture.
    Static,
    /// A gzipped Lottie animation (`.tgs`), which browsers do not show.
    Animated,
    /// A WebM video.
    Video,
}

impl StickerFormat {
    /// The media type of the file.
    pub fn mime(self) -> &'static str {
        match self {
            Self::Static => "image/webp",
            Self::Animated => "application/x-tgsticker",
            Self::Video => "video/webm",
        }
    }
}

/// A sticker; see [`Sticker::format`].
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Sticker {
    /// Handle for re-sending or downloading; differs per bot.
    pub file_id: String,
    /// Same for the same file across messages and bots; cannot be used to download.
    #[serde(default)]
    pub file_unique_id: String,
    /// Whether it is a Lottie animation.
    #[serde(default)]
    pub is_animated: bool,
    /// Whether it is a video.
    #[serde(default)]
    pub is_video: bool,
    /// The emoji it stands for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    /// In bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
}

impl Sticker {
    /// How it is stored.
    pub fn format(&self) -> StickerFormat {
        if self.is_video {
            StickerFormat::Video
        } else if self.is_animated {
            StickerFormat::Animated
        } else {
            StickerFormat::Static
        }
    }
}

/// A shared phone number.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Contact {
    /// As Telegram has it, with or without `+`.
    pub phone_number: String,
    /// As the sender has it in their contacts.
    #[serde(default)]
    pub first_name: String,
    /// As the sender has it in their contacts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_name: Option<String>,
    /// Whose number it is, when they are on Telegram.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<i64>,
}

/// A place on the map.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Location {
    /// In degrees.
    pub latitude: f64,
    /// In degrees.
    pub longitude: f64,
}

/// A place with a name.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Venue {
    /// Where it is.
    pub location: Location,
    /// What it is called.
    #[serde(default)]
    pub title: String,
    /// Its address, as text.
    #[serde(default)]
    pub address: String,
}

/// One answer of a poll.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct PollOption {
    /// The answer.
    pub text: String,
    /// How many chose it.
    #[serde(default)]
    pub voter_count: u32,
}

/// A poll.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[non_exhaustive]
pub struct Poll {
    /// The question.
    pub question: String,
    /// The answers to choose from.
    #[serde(default)]
    pub options: Vec<PollOption>,
    /// How many voted.
    #[serde(default)]
    pub total_voter_count: u32,
}

/// The one thing a message carries besides its text.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum Attachment<'a> {
    /// The largest size of a photo.
    Photo(&'a PhotoSize),
    /// A video.
    Video(&'a Video),
    /// A GIF or a silent video.
    Animation(&'a Animation),
    /// A round video.
    VideoNote(&'a VideoNote),
    /// A voice note.
    Voice(&'a Voice),
    /// A music file.
    Audio(&'a Audio),
    /// A file.
    Document(&'a Document),
    /// A sticker.
    Sticker(&'a Sticker),
    /// A place with a name.
    Venue(&'a Venue),
    /// A place.
    Location(&'a Location),
    /// A phone number.
    Contact(&'a Contact),
    /// A poll.
    Poll(&'a Poll),
}

impl<'a> Attachment<'a> {
    /// The file to download; `None` for a place, a phone number or a poll.
    pub fn file_id(self) -> Option<&'a str> {
        Some(match self {
            Self::Photo(f) => &f.file_id,
            Self::Video(f) => &f.file_id,
            Self::Animation(f) => &f.file_id,
            Self::VideoNote(f) => &f.file_id,
            Self::Voice(f) => &f.file_id,
            Self::Audio(f) => &f.file_id,
            Self::Document(f) => &f.file_id,
            Self::Sticker(f) => &f.file_id,
            Self::Venue(_) | Self::Location(_) | Self::Contact(_) | Self::Poll(_) => return None,
        })
    }
}

impl Message {
    /// What the message carries. Telegram repeats an animation as a document and a venue as a location; the
    /// closer kind is the one returned.
    pub fn attachment(&self) -> Option<Attachment<'_>> {
        self.largest_photo()
            .map(Attachment::Photo)
            .or_else(|| self.video.as_deref().map(Attachment::Video))
            .or_else(|| self.animation.as_deref().map(Attachment::Animation))
            .or_else(|| self.video_note.as_deref().map(Attachment::VideoNote))
            .or_else(|| self.voice.as_ref().map(Attachment::Voice))
            .or_else(|| self.audio.as_deref().map(Attachment::Audio))
            .or_else(|| self.document.as_ref().map(Attachment::Document))
            .or_else(|| self.sticker.as_deref().map(Attachment::Sticker))
            .or_else(|| self.venue.as_deref().map(Attachment::Venue))
            .or_else(|| self.location.as_deref().map(Attachment::Location))
            .or_else(|| self.contact.as_deref().map(Attachment::Contact))
            .or_else(|| self.poll.as_deref().map(Attachment::Poll))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn message(content: Value) -> Message {
        let mut m =
            json!({"message_id": 1, "chat": {"id": 7, "type": "private"}, "from": {"id": 7}});
        for (k, v) in content.as_object().unwrap() {
            m[k] = v.clone();
        }
        serde_json::from_value(m).unwrap()
    }

    #[test]
    fn every_file_kind_is_found_with_its_id() {
        let file =
            json!({"file_id": "f", "file_unique_id": "u", "duration": 2, "width": 1, "height": 1});
        for kind in [
            "video",
            "animation",
            "video_note",
            "voice",
            "audio",
            "document",
            "sticker",
        ] {
            let m = message(json!({kind: file}));
            assert_eq!(m.attachment().unwrap().file_id(), Some("f"), "{kind}");
        }
        let m = message(json!({"photo": [file]}));
        assert!(matches!(m.attachment(), Some(Attachment::Photo(_))));
        assert_eq!(message(json!({"text": "x"})).attachment(), None);
    }

    #[test]
    fn a_repeated_kind_gives_way_to_the_closer_one() {
        let file = json!({"file_id": "f", "file_unique_id": "u"});
        let m = message(json!({"document": file, "animation": file}));
        assert!(matches!(m.attachment(), Some(Attachment::Animation(_))));
        let place = json!({"latitude": 35.7, "longitude": 51.4});
        let venue = json!({"location": place, "title": "T", "address": "A"});
        let m = message(json!({"location": place, "venue": venue}));
        assert!(matches!(m.attachment(), Some(Attachment::Venue(v)) if v.title == "T"));
        assert_eq!(m.attachment().unwrap().file_id(), None);
    }

    #[test]
    fn a_sticker_says_how_it_is_stored() {
        let mime = |v: Value| {
            message(json!({"sticker": v}))
                .sticker
                .unwrap()
                .format()
                .mime()
        };
        assert_eq!(mime(json!({"file_id": "f"})), "image/webp");
        assert_eq!(
            mime(json!({"file_id": "f", "is_animated": true})),
            "application/x-tgsticker"
        );
        assert_eq!(
            mime(json!({"file_id": "f", "is_video": true})),
            "video/webm"
        );
    }

    #[test]
    fn only_the_own_card_counts_as_the_senders_number() {
        let own = |id: Option<i64>| {
            message(json!({"contact": {"phone_number": "+98", "first_name": "A", "user_id": id}}))
                .shares_own_contact()
        };
        assert!(own(Some(7)));
        assert!(!own(Some(8)));
        assert!(!own(None));
        assert!(!message(json!({"text": "x"})).shares_own_contact());
    }

    #[test]
    fn debug_shows_no_number_place_or_question() {
        let m = message(json!({
            "contact": {"phone_number": "+98912", "first_name": "Zed"},
            "venue": {"location": {"latitude": 35.7, "longitude": 51.4}, "title": "Zed", "address": "Zed"},
            "poll": {"question": "Zed", "options": [{"text": "Zed", "voter_count": 1}], "total_voter_count": 1}
        }));
        let shown = format!("{m:?} {:?} {:?} {:?}", m.contact, m.venue, m.poll);
        assert!(
            !["Zed", "98912", "35.7"].iter().any(|s| shown.contains(s)),
            "{shown}"
        );
    }
}
