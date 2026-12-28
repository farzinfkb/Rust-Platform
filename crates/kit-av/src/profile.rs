/// The constant bit rate of [`Profile::Speech`].
pub const SPEECH_BITS_PER_SECOND: u32 = 32_000;

/// What a file is converted into. Titles, places and other metadata of the original are left out of every one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Profile {
    /// A voice message as Telegram and WhatsApp show it: Opus in Ogg, mono.
    VoiceOgg,
    /// A voice message for Instagram: AAC in M4A, mono.
    VoiceM4a,
    /// A round video message: H.264 in MP4, the middle square with 384 pixels a side, at most a minute.
    VideoNote,
    /// Speech for a model that listens: a small MP3.
    Speech {
        /// How much of it is needed. One second more is kept, so that a longer recording can be told from one that fits.
        max_seconds: u32,
    },
}

impl Profile {
    /// The file extension of the result, without the dot.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::VoiceOgg => "ogg",
            Self::VoiceM4a => "m4a",
            Self::VideoNote => "mp4",
            Self::Speech { .. } => "mp3",
        }
    }

    /// The MIME type of the result.
    #[must_use]
    pub const fn content_type(self) -> &'static str {
        match self {
            Self::VoiceOgg => "audio/ogg",
            Self::VoiceM4a => "audio/mp4",
            Self::VideoNote => "video/mp4",
            Self::Speech { .. } => "audio/mpeg",
        }
    }

    /// The arguments of `ffmpeg` between the input and the output.
    #[cfg_attr(
        target_arch = "wasm32",
        allow(dead_code, reason = "no processes there")
    )]
    pub(crate) fn args(self) -> Vec<String> {
        let own = match self {
            Self::VoiceOgg => {
                "-vn -ac 1 -ar 48000 -c:a libopus -b:a 32k -application voip -f ogg".to_owned()
            }
            Self::VoiceM4a => {
                "-vn -ac 1 -ar 44100 -c:a aac -b:a 64k -movflags +faststart -f ipod".to_owned()
            }
            Self::VideoNote => "-t 60 \
                 -vf crop='min(iw,ih)':'min(iw,ih)',scale=384:384,setsar=1 \
                 -c:v libx264 -preset veryfast -crf 28 -pix_fmt yuv420p \
                 -c:a aac -b:a 64k -ac 1 -movflags +faststart -f mp4"
                .to_owned(),
            Self::Speech { max_seconds } => format!(
                "-vn -t {} -ac 1 -ar 16000 -c:a libmp3lame -b:a {SPEECH_BITS_PER_SECOND} \
                 -write_xing 0 -id3v2_version 0 -f mp3",
                max_seconds.saturating_add(1)
            ),
        };
        "-sn -dn -map_metadata -1 -map_chapters -1"
            .split_ascii_whitespace()
            .chain(own.split_ascii_whitespace())
            .map(str::to_owned)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arguments_are_those_the_channels_need() {
        let common = "-sn -dn -map_metadata -1 -map_chapters -1 ";
        for (profile, own) in [
            (
                Profile::VoiceOgg,
                "-vn -ac 1 -ar 48000 -c:a libopus -b:a 32k -application voip -f ogg",
            ),
            (
                Profile::VoiceM4a,
                "-vn -ac 1 -ar 44100 -c:a aac -b:a 64k -movflags +faststart -f ipod",
            ),
            (
                Profile::VideoNote,
                "-t 60 -vf crop='min(iw,ih)':'min(iw,ih)',scale=384:384,setsar=1 -c:v libx264 \
                 -preset veryfast -crf 28 -pix_fmt yuv420p -c:a aac -b:a 64k -ac 1 \
                 -movflags +faststart -f mp4",
            ),
            (
                Profile::Speech { max_seconds: 90 },
                "-vn -t 91 -ac 1 -ar 16000 -c:a libmp3lame -b:a 32000 -write_xing 0 \
                 -id3v2_version 0 -f mp3",
            ),
        ] {
            assert_eq!(profile.args().join(" "), format!("{common}{own}"));
        }
    }
}
