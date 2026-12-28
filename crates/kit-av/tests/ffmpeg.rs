//! With the real `ffmpeg` and `ffprobe`, which must be installed.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

use std::path::{Path, PathBuf};
use std::process::Command;

use kit_av::{Converted, Ffmpeg, MediaTools, Profile, ToolError};
use tempfile::TempDir;

/// Makes a file with `ffmpeg` itself.
fn make(dir: &TempDir, name: &str, args: &str) -> PathBuf {
    let path = dir.path().join(name);
    let status = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-nostdin", "-y"])
        .args(args.split_ascii_whitespace())
        .arg(&path)
        .status()
        .expect("ffmpeg must be installed for this test");
    assert!(status.success(), "{name}");
    path
}

fn tone(dir: &TempDir, name: &str, seconds: u32) -> PathBuf {
    let args = format!("-f lavfi -i sine=duration={seconds} -metadata title=Secret");
    make(dir, name, &args)
}

const VIDEO: &str = "-f lavfi -i testsrc=size=320x240:rate=10:duration=2 -f lavfi -i sine=duration=2 \
                     -pix_fmt yuv420p -metadata title=Secret";

#[tokio::test]
async fn facts_of_recordings_and_pictures() {
    let dir = TempDir::new().unwrap();
    let tools = Ffmpeg::new();
    let seconds = |ms: Option<u64>| ms.map(|ms| (ms + 500) / 1000);
    for (name, args) in [
        ("a.mp4", VIDEO),
        ("a.webm", VIDEO),
        ("a.mkv", VIDEO),
        ("a.mov", VIDEO),
    ] {
        let facts = tools.probe(&make(&dir, name, args)).await.unwrap();
        assert_eq!(
            (facts.width, facts.height),
            (Some(320), Some(240)),
            "{name}"
        );
        assert_eq!(seconds(facts.duration_ms), Some(2), "{name}");
        assert!(facts.has_audio && facts.has_video, "{name}");
    }
    for name in ["a.ogg", "a.mp3", "a.m4a", "a.wav", "a.flac"] {
        let facts = tools.probe(&tone(&dir, name, 3)).await.unwrap();
        assert_eq!((facts.width, facts.height), (None, None), "{name}");
        assert_eq!(seconds(facts.duration_ms), Some(3), "{name}");
        assert!(facts.has_audio && !facts.has_video, "{name}");
    }
    let still = "-f lavfi -i testsrc=size=64x48 -frames:v 1";
    for name in ["a.png", "a.jpg", "a.webp"] {
        let facts = tools.probe(&make(&dir, name, still)).await.unwrap();
        assert_eq!((facts.width, facts.height), (Some(64), Some(48)), "{name}");
        assert_eq!(facts.duration_ms, None, "{name}");
        assert!(!facts.has_audio && !facts.has_video, "{name}");
    }
    // Names that would mean something to the program.
    for name in ["-i http:%03d", "a?.png", "%d.png", "no.mp4"] {
        let odd = dir.path().join(name);
        std::fs::copy(dir.path().join("a.png"), &odd).unwrap();
        assert_eq!(tools.probe(&odd).await.unwrap().width, Some(64), "{name}");
    }
    // The end of it is not in what the program looks at first.
    let photo = "-f lavfi -i nullsrc=size=1600x1200,geq=lum='random(1)*255' -frames:v 1 -q:v 2";
    let photo = make(&dir, "photo.jpg", photo);
    assert!(std::fs::metadata(&photo).unwrap().len() > 100_000);
    let facts = tools.probe(&photo).await.unwrap();
    assert_eq!((facts.width, facts.height), (Some(1600), Some(1200)));
    // A photo in the container of a video.
    let mut heic = std::fs::read(dir.path().join("a.mp4")).unwrap();
    heic[8..12].copy_from_slice(b"heic");
    let path = dir.path().join("a.heic");
    std::fs::write(&path, heic).unwrap();
    let refused = tools.probe(&path).await.unwrap_err();
    assert!(matches!(refused, ToolError::Unreadable(_)), "{refused:?}");
    let refused = tools.convert(&path, Profile::VideoNote).await.unwrap_err();
    assert!(matches!(refused, ToolError::Unreadable(_)), "{refused:?}");
}

/// The first picture of a video as `size` times `size` pixels: which of red, green and blue each one is.
fn colours(video: &Path, size: usize) -> Vec<Vec<char>> {
    let raw = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-i"])
        .arg(video)
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .output()
        .unwrap()
        .stdout;
    assert_eq!(raw.len(), size * size * 3);
    let main = |pixel: &[u8; 3]| {
        let most = pixel.iter().copied().zip(['r', 'g', 'b']).max();
        most.unwrap().1
    };
    let rows = raw.chunks_exact(size * 3);
    rows.map(|row| row.as_chunks().0.iter().map(main).collect())
        .collect()
}

/// A picture with a red band on the left and on the right. Between them lies a square, green above and blue below.
#[tokio::test]
async fn a_video_note_is_the_middle_square_as_it_is_shown() {
    let dir = TempDir::new().unwrap();
    let tools = Ffmpeg::new();
    let picture = |size: &str, x: u32, w: u32, more: &str| {
        format!(
            "-f lavfi -i color=red:size={size}:rate=10:duration=1,\
             drawbox=x={x}:y=0:w={w}:h=120:color=lime:t=fill,\
             drawbox=x={x}:y=120:w={w}:h=120:color=blue:t=fill{more} -pix_fmt yuv420p"
        )
    };
    let wide = make(&dir, "wide.mp4", &picture("320x240", 40, 240, ""));
    // The same picture in fewer pixels, which are wider.
    let narrow = picture("240x240", 30, 180, ",setsar=4/3");
    let narrow = make(&dir, "narrow.mp4", &narrow);
    // As a phone does that is held upright.
    let turned = dir.path().join("turned.mp4");
    let status = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-display_rotation", "90", "-i"])
        .arg(&wide)
        .args(["-c", "copy"])
        .arg(&turned)
        .status();
    assert!(status.unwrap().success());

    for (video, shown, corners) in [
        (&wide, (320, 240), "ggbb"),
        (&narrow, (320, 240), "ggbb"),
        (&turned, (240, 320), "gbgb"),
    ] {
        let facts = tools.probe(video).await.unwrap();
        let sides = (Some(shown.0), Some(shown.1));
        assert_eq!((facts.width, facts.height), sides, "{video:?}");
        assert!(facts.has_video && !facts.has_audio, "{video:?}");
        let note = tools.convert(video, Profile::VideoNote).await.unwrap();
        let note = colours(&note.path(), 384);
        let found: String = [(9, 9), (9, 374), (374, 9), (374, 374)]
            .into_iter()
            .map(|(y, x): (usize, usize)| note[y][x])
            .collect();
        assert_eq!(found, corners, "{video:?}");
    }
}

#[tokio::test]
async fn unusual_recordings_are_converted_too() {
    let dir = TempDir::new().unwrap();
    let tools = Ffmpeg::new();
    let odd = "-f lavfi -i testsrc=size=321x241:rate=10:duration=1 -pix_fmt yuv444p";
    let odd = make(&dir, "odd.mkv", odd);
    let note = tools.convert(&odd, Profile::VideoNote).await.unwrap();
    assert_eq!(tools.probe(&note.path()).await.unwrap().width, Some(384));
    let stereo = "-f lavfi -i sine=duration=1 -ac 2 -ar 48000";
    let short = "-f lavfi -i sine=duration=0.03";
    for (name, args) in [("stereo.wav", stereo), ("short.wav", short)] {
        let sound = make(&dir, name, args);
        for profile in [Profile::VoiceOgg, Profile::VoiceM4a] {
            let voice = tools.convert(&sound, profile).await.unwrap();
            assert!(tools.probe(&voice.path()).await.unwrap().has_audio);
        }
    }
}

#[tokio::test]
async fn a_video_note_needs_a_moving_picture_and_one_of_a_sane_size() {
    let dir = TempDir::new().unwrap();
    let tools = Ffmpeg::new();
    let sound = tone(&dir, "a.mp3", 1);
    let cover = make(&dir, "a.png", "-f lavfi -i testsrc=size=64x48 -frames:v 1");
    let song = format!(
        "-i {} -i {} -map 0 -map 1 -c:v copy -disposition:v attached_pic",
        sound.display(),
        cover.display()
    );
    let song = make(&dir, "song.mp3", &song);
    let huge = "-f lavfi -i color=size=7680x5400:rate=1:duration=1 -preset ultrafast";
    let huge = make(&dir, "huge.mp4", huge);
    for file in [&sound, &song, &huge] {
        let refused = tools.convert(file, Profile::VideoNote).await.unwrap_err();
        assert!(matches!(refused, ToolError::Unreadable(_)), "{refused:?}");
    }
    // The cover does not disturb the others.
    let voice = tools.convert(&song, Profile::VoiceOgg).await.unwrap();
    assert!(tools.probe(&voice.path()).await.unwrap().has_audio);
}

#[tokio::test]
async fn every_profile_gives_what_it_says() {
    let dir = TempDir::new().unwrap();
    let tools = Ffmpeg::new();
    let video = make(&dir, "a.mp4", VIDEO);
    let speech = Profile::Speech { max_seconds: 60 };
    for (profile, starts) in [
        (Profile::VoiceOgg, &b"OggS"[..]),
        (Profile::VoiceM4a, b"\0\0\0"),
        (Profile::VideoNote, b"\0\0\0"),
        (speech, b"\xff"),
    ] {
        let done = tools.convert(&video, profile).await.unwrap();
        let bytes = done.bytes().await.unwrap();
        assert!(bytes.starts_with(starts), "{profile:?}");
        assert_eq!(bytes.len() as u64, done.size());
        assert!(!bytes.windows(6).any(|w| w == b"Secret"), "{profile:?}");
        let facts = tools.probe(&done.path()).await.unwrap();
        let side = (profile == Profile::VideoNote).then_some(384);
        assert_eq!((facts.width, facts.height), (side, side), "{profile:?}");
        let ms = facts.duration_ms.unwrap();
        assert!((1900..2300).contains(&ms), "{profile:?}: {ms}");
        let whole = (profile == speech).then_some(2);
        assert_eq!(done.seconds(), whole);
        let path = done.path();
        drop(done);
        assert!(!path.exists() && !path.parent().unwrap().exists());
    }
    // One second more tells that there was more.
    let long = tone(&dir, "long.mp3", 9);
    let cut = tools.convert(&long, Profile::Speech { max_seconds: 4 });
    assert_eq!(cut.await.unwrap().seconds(), Some(5));
}

#[tokio::test]
async fn files_that_name_other_files_are_refused() {
    let dir = TempDir::new().unwrap();
    let tools = Ffmpeg::new();
    let target = tone(&dir, "target.ts", 2);
    let target = target.display();
    let lists = [
        ("list", format!("ffconcat version 1.0\nfile '{target}'\n")),
        (
            "list.m3u8",
            format!("#EXTM3U\n#EXT-X-TARGETDURATION:3\n#EXTINF:2,\n{target}\n#EXT-X-ENDLIST\n"),
        ),
        // Under the name of a type that is allowed.
        (
            "list.mp3",
            format!("#EXTM3U\n#EXT-X-TARGETDURATION:3\n#EXTINF:2,\n{target}\n#EXT-X-ENDLIST\n"),
        ),
        ("text.txt", "Dear reader,\n".repeat(50)),
        ("empty.ogg", String::new()),
    ];
    for (name, text) in lists {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        let refused = tools.convert(&path, Profile::VoiceOgg).await.unwrap_err();
        assert!(
            matches!(refused, ToolError::Unreadable(_)),
            "{name}: {refused:?}"
        );
        let refused = tools.probe(&path).await.unwrap_err();
        assert!(
            matches!(refused, ToolError::Unreadable(_)),
            "{name}: {refused:?}"
        );
    }
    // That is not the fault of a file.
    for missing in [dir.path().join("nowhere"), dir.path().to_owned()] {
        let refused = tools.probe(&missing).await.unwrap_err();
        assert!(matches!(refused, ToolError::Io(_)), "{refused:?}");
        let refused = tools.convert(&missing, Profile::VoiceOgg).await;
        assert!(matches!(refused, Err(ToolError::Io(_))), "{refused:?}");
    }
    // Nothing to hear in it.
    let silent = make(
        &dir,
        "silent.mp4",
        "-f lavfi -i testsrc=duration=1 -pix_fmt yuv420p",
    );
    let refused = tools.convert(&silent, Profile::VoiceOgg).await.unwrap_err();
    assert!(matches!(refused, ToolError::Unreadable(_)), "{refused:?}");
}

#[tokio::test]
async fn missing_programs_are_told_from_bad_files() {
    let tools = Ffmpeg::new().programs("no-such-ffmpeg", "no-such-ffprobe");
    let dir = TempDir::new().unwrap();
    let file = tone(&dir, "a.wav", 1);
    let missing = tools.probe(&file).await.unwrap_err();
    assert!(matches!(missing, ToolError::Unavailable(_)), "{missing:?}");
    let missing = tools.convert(&file, Profile::VoiceOgg).await;
    assert!(
        matches!(missing, Err(ToolError::Unavailable(_))),
        "{missing:?}"
    );
}

#[tokio::test]
async fn a_double_can_answer_with_bytes() {
    let done = Converted::from_bytes(Profile::VoiceOgg, b"voice").unwrap();
    assert_eq!(done.bytes().await.unwrap(), b"voice");
    assert_eq!((done.size(), done.seconds()), (5, None));
    assert_eq!(done.profile().content_type(), "audio/ogg");
}
