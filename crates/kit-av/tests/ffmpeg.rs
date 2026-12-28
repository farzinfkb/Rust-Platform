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
    }
    for name in ["a.ogg", "a.mp3", "a.m4a", "a.wav", "a.flac"] {
        let facts = tools.probe(&tone(&dir, name, 3)).await.unwrap();
        assert_eq!((facts.width, facts.height), (None, None), "{name}");
        assert_eq!(seconds(facts.duration_ms), Some(3), "{name}");
    }
    let still = "-f lavfi -i testsrc=size=64x48 -frames:v 1";
    for name in ["a.png", "a.jpg", "a.webp"] {
        let facts = tools.probe(&make(&dir, name, still)).await.unwrap();
        assert_eq!((facts.width, facts.height), (Some(64), Some(48)), "{name}");
        assert_eq!(facts.duration_ms, None, "{name}");
    }
    // A name that would mean something to the program, and no extension.
    let odd = dir.path().join("-i http:%03d");
    std::fs::copy(dir.path().join("a.png"), &odd).unwrap();
    assert_eq!(tools.probe(&odd).await.unwrap().width, Some(64));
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
    let nowhere = dir.path().join("nowhere");
    let refused = tools.probe(&nowhere).await.unwrap_err();
    assert!(matches!(refused, ToolError::Unreadable(_)), "{refused:?}");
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
    let missing = tools.probe(Path::new("x")).await.unwrap_err();
    assert!(matches!(missing, ToolError::Unavailable(_)), "{missing:?}");
    let missing = tools.convert(Path::new("x"), Profile::VoiceOgg).await;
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
