use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::{MediaFacts, Profile, SPEECH_BITS_PER_SECOND, parse_probe};

/// What `ffmpeg` may read when it converts: recordings, and no playlist, which could name other files.
const CONVERTED_FORMATS: &str = "ogg,mp3,mov,mp4,m4a,matroska,webm,wav,aac,flac";
/// What `ffprobe` may read: the same and pictures.
const PROBED_FORMATS: &str =
    "ogg,mp3,mov,mp4,m4a,matroska,webm,wav,aac,flac,gif,png_pipe,jpeg_pipe,webp_pipe";
/// Most that is kept of the answer of `ffprobe`.
const MAX_STDOUT: u64 = 200_000;
/// Most that is kept of the messages of a program.
const MAX_STDERR: u64 = 2_000;

/// Why a file could not be examined or converted.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ToolError {
    /// The program is not installed or cannot be started.
    #[error("the program for audio and video cannot be started")]
    Unavailable(#[source] io::Error),
    /// The file is of no format that is allowed, broken, or has nothing to convert. Holds the first messages of the program,
    /// which can quote the file: for a developer, not for the log.
    #[error("the file cannot be read as audio or video")]
    Unreadable(String),
    /// The program took too long and was stopped.
    #[error("the program for audio and video took too long")]
    Timeout,
    /// The temporary directory failed.
    #[error("a temporary file failed")]
    Io(#[from] io::Error),
}

/// Looks into recordings and pictures and converts them.
#[async_trait]
pub trait MediaTools: Send + Sync {
    /// Size and length of the file at `path`.
    async fn probe(&self, path: &Path) -> Result<MediaFacts, ToolError>;

    /// Converts the file at `path`, which stays as it is.
    async fn convert(&self, path: &Path, profile: Profile) -> Result<Converted, ToolError>;
}

/// A converted file. It is temporary: it goes when this is dropped.
#[derive(Debug)]
pub struct Converted {
    dir: TempDir,
    profile: Profile,
    size: u64,
}

impl Converted {
    /// A result for the double of a test.
    ///
    /// # Errors
    /// If the temporary file cannot be written.
    pub fn from_bytes(profile: Profile, bytes: &[u8]) -> io::Result<Self> {
        let dir = TempDir::new()?;
        std::fs::write(output_in(&dir, profile), bytes)?;
        Ok(Self {
            dir,
            profile,
            size: bytes.len() as u64,
        })
    }

    /// Where it is, until this is dropped.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        output_in(&self.dir, self.profile)
    }

    /// Its size in bytes.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// What it was converted into, which tells its type and extension.
    #[must_use]
    pub const fn profile(&self) -> Profile {
        self.profile
    }

    /// Its length in whole seconds, for [`Profile::Speech`] only, where the size tells it. For the others see
    /// [`MediaTools::probe`].
    #[must_use]
    pub const fn seconds(&self) -> Option<u64> {
        match self.profile {
            Profile::Speech { .. } => {
                let per_second = SPEECH_BITS_PER_SECOND as u64 / 8;
                Some((self.size + per_second / 2) / per_second)
            }
            _ => None,
        }
    }

    /// The whole file.
    ///
    /// # Errors
    /// If it cannot be read.
    pub async fn bytes(&self) -> io::Result<Vec<u8>> {
        tokio::fs::read(self.path()).await
    }
}

fn output_in(dir: &TempDir, profile: Profile) -> PathBuf {
    dir.path().join("out").with_extension(profile.extension())
}

/// [`MediaTools`] with the programs `ffmpeg` and `ffprobe`. A clone shares the limit of runs at once.
#[derive(Debug, Clone)]
pub struct Ffmpeg {
    ffmpeg: OsString,
    ffprobe: OsString,
    convert_timeout: Duration,
    probe_timeout: Duration,
    slots: Arc<Semaphore>,
}

impl Default for Ffmpeg {
    fn default() -> Self {
        Self::new()
    }
}

impl Ffmpeg {
    /// The programs of the `PATH`. A conversion may take a minute and a look 20 seconds, and two run at once.
    #[must_use]
    pub fn new() -> Self {
        Self {
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            convert_timeout: Duration::from_secs(60),
            probe_timeout: Duration::from_secs(20),
            slots: Arc::new(Semaphore::new(2)),
        }
    }

    /// Other programs, each a path or a name on the `PATH`.
    #[must_use]
    pub fn programs(mut self, ffmpeg: impl Into<OsString>, ffprobe: impl Into<OsString>) -> Self {
        self.ffmpeg = ffmpeg.into();
        self.ffprobe = ffprobe.into();
        self
    }

    /// Other time limits. Waiting for a turn does not count.
    #[must_use]
    pub const fn timeouts(mut self, convert: Duration, probe: Duration) -> Self {
        self.convert_timeout = convert;
        self.probe_timeout = probe;
        self
    }

    /// How many programs run at once, at least one; further calls wait. One conversion of a video can already use every core.
    #[must_use]
    pub fn at_once(mut self, runs: usize) -> Self {
        self.slots = Arc::new(Semaphore::new(runs.clamp(1, Semaphore::MAX_PERMITS)));
        self
    }

    async fn run(&self, command: Command, limit: Duration) -> Result<Vec<u8>, ToolError> {
        // Never closed.
        let _slot = self.slots.acquire().await.map_err(io::Error::other)?;
        tokio::time::timeout(limit, finish(command))
            .await
            // The process is killed as it is dropped.
            .map_err(|_| ToolError::Timeout)?
    }
}

#[async_trait]
impl MediaTools for Ffmpeg {
    async fn probe(&self, path: &Path) -> Result<MediaFacts, ToolError> {
        let mut command = Command::new(&self.ffprobe);
        command
            .args(["-v", "error"])
            .args(only_this_file(PROBED_FORMATS))
            .args(["-of", "json", "-show_entries"])
            .arg(
                "stream=codec_type,width,height,duration:stream_disposition=attached_pic:\
                 stream_side_data=rotation:format=format_name,duration",
            )
            .arg("-i")
            .arg(file_url(path)?);
        let json = self.run(command, self.probe_timeout).await?;
        parse_probe(&json).ok_or_else(|| ToolError::Unreadable("no picture and no sound".into()))
    }

    async fn convert(&self, path: &Path, profile: Profile) -> Result<Converted, ToolError> {
        let dir = TempDir::new()?;
        let out = output_in(&dir, profile);
        let mut command = Command::new(&self.ffmpeg);
        command
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
            .args(only_this_file(CONVERTED_FORMATS))
            .arg("-i")
            .arg(file_url(path)?)
            .args(profile.args())
            .arg(file_url(&out)?);
        self.run(command, self.convert_timeout).await?;
        let size = tokio::fs::metadata(&out).await?.len();
        if size == 0 {
            return Err(ToolError::Unreadable("the result is empty".into()));
        }
        Ok(Converted { dir, profile, size })
    }
}

/// Input options that keep a hostile file from naming others.
const fn only_this_file(formats: &'static str) -> [&'static str; 4] {
    ["-protocol_whitelist", "file", "-format_whitelist", formats]
}

/// `path` so that neither a dash nor a colon in it means anything.
fn file_url(path: &Path) -> io::Result<OsString> {
    let mut url = OsString::from("file:");
    url.push(std::path::absolute(path)?);
    Ok(url)
}

/// Runs a program to its end and returns what it printed.
async fn finish(mut command: Command) -> Result<Vec<u8>, ToolError> {
    // The environment of the server holds its secrets.
    let kept = ["PATH", "LD_LIBRARY_PATH", "TMPDIR", "LANG"];
    let kept = kept.map(|name| (name, std::env::var_os(name)));
    let mut child = command
        .env_clear()
        .envs(kept.into_iter().filter_map(|(k, v)| Some((k, v?))))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(ToolError::Unavailable)?;
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let (out, err, status) = tokio::join!(
        start_of(out, MAX_STDOUT),
        start_of(err, MAX_STDERR),
        child.wait()
    );
    if status?.success() {
        Ok(out?)
    } else {
        Err(ToolError::Unreadable(
            String::from_utf8_lossy(&err?).trim().to_owned(),
        ))
    }
}

/// The first `max` bytes of a pipe. The rest is read too, or the program would wait for ever to write it.
async fn start_of(pipe: Option<impl AsyncRead + Unpin>, max: u64) -> io::Result<Vec<u8>> {
    let mut start = Vec::new();
    if let Some(mut pipe) = pipe {
        (&mut pipe).take(max).read_to_end(&mut start).await?;
        tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    }
    Ok(start)
}
