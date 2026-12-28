//! How programs are run, with scripts in the place of `ffmpeg`.

#![cfg(unix)]
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use kit_av::{Ffmpeg, MediaTools, Profile, ToolError};
use tempfile::TempDir;
use tokio::sync::Mutex;

/// A script cannot be started while a process that another test has just forked still has it open for writing.
static ALONE: Mutex<()> = Mutex::const_new(());

/// A program of the test in the place of `ffmpeg`.
fn script(dir: &TempDir, name: &str, body: &str) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[tokio::test]
async fn a_program_that_hangs_is_killed() {
    let _alone = ALONE.lock().await;
    let dir = TempDir::new().unwrap();
    let pid = dir.path().join("pid");
    let slow = script(
        &dir,
        "slow",
        // The last argument is the file to be written.
        &format!(
            "for out; do :; done; echo \"$$ $out\" > '{}'; exec sleep 60",
            pid.display()
        ),
    );
    let limit = Duration::from_secs(4);
    let tools = Ffmpeg::new().programs(&slow, &slow).timeouts(limit, limit);
    let began = Instant::now();
    let refused = tools.convert(&slow, Profile::VoiceOgg).await;
    assert!(matches!(refused, Err(ToolError::Timeout)), "{refused:?}");
    assert!(began.elapsed() < Duration::from_secs(20));
    let noted = std::fs::read_to_string(pid).unwrap();
    let (pid, out) = noted.trim().split_once(' ').unwrap();
    let out = Path::new(out.strip_prefix("file:").unwrap());
    assert!(!out.parent().unwrap().exists());
    let alive = || {
        let ps = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
        let stat = String::from_utf8(ps.unwrap().stdout).unwrap();
        !stat.trim().is_empty() && !stat.starts_with('Z')
    };
    for _ in 0..100 {
        if !alive() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("still running");
}

#[tokio::test]
async fn a_program_that_talks_too_much_does_not_get_stuck() {
    let _alone = ALONE.lock().await;
    let dir = TempDir::new().unwrap();
    let loud = script(
        &dir,
        "loud",
        "head -c 3000000 /dev/zero | tr '\\0' x >&2; echo end >&2; head -c 3000000 /dev/zero; exit 3",
    );
    let tools = Ffmpeg::new().programs(&loud, &loud);
    match tools.probe(&loud).await {
        Err(ToolError::Unreadable(said)) => {
            assert_eq!(said, "x".repeat(3996) + "end");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_programs_do_not_see_the_environment_and_take_turns() {
    let _alone = ALONE.lock().await;
    let dir = TempDir::new().unwrap();
    let env = script(&dir, "env", "env >&2; exit 1");
    let tools = Ffmpeg::new().programs(&env, &env);
    // Cargo sets it for every test.
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
    match tools.probe(&env).await {
        Err(ToolError::Unreadable(said)) => {
            assert!(said.contains("PATH=") && !said.contains("CARGO_MANIFEST_DIR"));
        }
        other => panic!("{other:?}"),
    }

    // Fails if another one runs.
    let lock = dir.path().join("lock");
    let alone = format!(
        "mkdir '{0}' || exit 1; sleep 0.2; rmdir '{0}'; echo '{{\"streams\":[{{\"codec_type\":\"audio\"}}]}}'",
        lock.display()
    );
    let alone = script(&dir, "alone", &alone);
    let tools = Ffmpeg::new().programs(&alone, &alone).at_once(0);
    let other = tools.clone();
    let (a, b) = tokio::join!(tools.probe(&alone), other.probe(&alone));
    a.unwrap();
    b.unwrap();
}

#[tokio::test]
async fn what_the_host_lacks_is_told_from_a_bad_file() {
    let _alone = ALONE.lock().await;
    let dir = TempDir::new().unwrap();
    for (name, body) in [
        ("killed", "kill -9 $$"),
        ("stopped", "exit 255"),
        (
            "talkative",
            "head -c 9000 /dev/zero | tr '\\0' x >&2; echo 'No space left on device' >&2; exit 1",
        ),
        ("full", "echo 'x: No space left on device' >&2; exit 1"),
        ("started", "exit 126"),
        ("found", "exit 127"),
        ("musl", "echo 'x: Out of memory' >&2; exit 1"),
        ("x264", "echo 'malloc of size 99 failed' >&2; exit 1"),
        (
            "threads",
            "echo 'x: Resource temporarily unavailable' >&2; exit 1",
        ),
        ("files", "echo 'x: Too many open files' >&2; exit 1"),
        ("memory", "echo 'x: Cannot allocate memory' >&2; exit 1"),
        ("bare", "echo \"Unknown encoder 'libx264'\" >&2; exit 8"),
    ] {
        let program = script(&dir, name, body);
        let tools = Ffmpeg::new().programs(&program, &program);
        let failed = tools.convert(&program, Profile::VoiceOgg).await;
        assert!(matches!(failed, Err(ToolError::Failed(_))), "{name}");
    }
    // The error -1 of a reader is 255 too.
    let broken = script(
        &dir,
        "broken",
        "echo 'in: Operation not permitted' >&2; exit 255",
    );
    let tools = Ffmpeg::new().programs(&broken, &broken);
    let failed = tools.convert(&broken, Profile::VoiceOgg).await;
    assert!(
        matches!(failed, Err(ToolError::Unreadable(_))),
        "{failed:?}"
    );
    let secret = ToolError::Unreadable("/srv/files/secret".into());
    assert!(!format!("{secret:?} {secret}").contains("secret"));
}

/// The start of a WebP with these flags and these sides less one.
fn webp(flags: u8, sides: [u8; 6]) -> Vec<u8> {
    let mut file = b"RIFF\x40\0\0\0WEBPVP8X\x0a\0\0\0".to_vec();
    file.extend([flags, 0, 0, 0]);
    file.extend(sides);
    file
}

#[tokio::test]
async fn a_moving_webp_is_read_without_the_program() {
    let _alone = ALONE.lock().await;
    let dir = TempDir::new().unwrap();
    let asked = script(&dir, "asked", "exit 1");
    let tools = Ffmpeg::new().programs(&asked, &asked);
    let path = dir.path().join("sticker");
    let sticker = [0xff, 1, 0, 0xff, 0, 0];
    std::fs::write(&path, webp(0x12, sticker)).unwrap();
    let facts = tools.probe(&path).await.unwrap();
    assert_eq!((facts.width, facts.height), (Some(512), Some(256)));
    assert!(facts.has_video && !facts.has_audio);
    // A still one is for the program, and one that is too large is for nobody.
    let huge = [0xff; 6];
    for (flags, sides, said) in [(0x10, sticker, ""), (2, huge, "too large a picture")] {
        std::fs::write(&path, webp(flags, sides)).unwrap();
        match tools.probe(&path).await {
            Err(ToolError::Unreadable(why)) => assert_eq!(why, said),
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn a_look_does_not_wait_for_conversions() {
    let _alone = ALONE.lock().await;
    let dir = TempDir::new().unwrap();
    let slow = script(&dir, "slow", "exec sleep 60");
    let quick = script(
        &dir,
        "quick",
        "echo '{\"streams\":[{\"codec_type\":\"audio\"}]}'",
    );
    let tools = Ffmpeg::new().programs(&slow, &quick).at_once(1);
    tokio::select! {
        done = tools.convert(&quick, Profile::VoiceOgg) => panic!("{done:?}"),
        facts = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tools.probe(&quick).await
        } => assert!(facts.unwrap().has_audio),
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_memory_of_a_program_is_limited() {
    let _alone = ALONE.lock().await;
    let dir = TempDir::new().unwrap();
    let limits = script(&dir, "limits", "sleep 1; cat /proc/$$/limits >&2; exit 1");
    let tools = Ffmpeg::new()
        .programs(&limits, &limits)
        .max_memory(500_000_000);
    match tools.probe(&limits).await {
        Err(ToolError::Unreadable(said)) => {
            let data = said.lines().find(|l| l.starts_with("Max data size"));
            assert_eq!(data.unwrap().matches("500000000").count(), 2, "{said}");
        }
        other => panic!("{other:?}"),
    }
    // The real program ends by itself when it gets none.
    let sound = dir.path().join("a.wav");
    let made = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-f", "lavfi", "-i", "sine=duration=1"])
        .arg(&sound)
        .status();
    assert!(made.unwrap().success());
    let failed = Ffmpeg::new().max_memory(1_000_000).probe(&sound).await;
    assert!(matches!(failed, Err(ToolError::Failed(_))), "{failed:?}");
}
