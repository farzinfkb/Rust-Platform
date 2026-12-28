use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::Semaphore;

use crate::facts::PHOTO_BRANDS;
use crate::{MediaFacts, Profile, SPEECH_BITS_PER_SECOND, parse_probe};

/// What `ffmpeg` may read when it converts: recordings, and no playlist, which could name other files.
const CONVERTED_FORMATS: &str = "ogg,mp3,mov,mp4,m4a,matroska,webm,wav,aac,flac";
/// What `ffprobe` may read: the same and pictures.
const PROBED_FORMATS: &str =
    "ogg,mp3,mov,mp4,m4a,matroska,webm,wav,aac,flac,gif,png_pipe,jpeg_pipe,webp_pipe";
/// Pixels of a picture that is decoded for a conversion: a video in 8K has 33 million.
const CONVERTED_PIXELS: &str = "40000000";
/// Pixels of a picture that is looked at: the largest photos of phones have 200 million.
const PROBED_PIXELS: u32 = 250_000_000;
/// Threads of a decoder, a filter or an encoder. Each one of a decoder can hold a picture of its own.
const THREADS: &str = "4";
/// What a program says when it is not the fault of the file. It does not translate them. An "Input/output error" is not
/// among them: it says that of files that are cut off, too.
const FAULTS_OF_THE_HOST: [&str; 7] = [
    "Unknown encoder",
    "No space left on device",
    "Cannot allocate memory",
    // The same in musl, and in x264.
    "Out of memory",
    "malloc of size",
    // No thread can be started.
    "Resource temporarily unavailable",
    "Too many open files",
];
/// Most that is kept of the answer of `ffprobe`.
const MAX_STDOUT: u64 = 200_000;
/// How much is kept of the messages of a program, of the beginning and of the end. What ended it is said last.
const MAX_STDERR: usize = 2_000;

/// Why a file could not be examined or converted.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum ToolError {
    /// The program is not installed or cannot be started.
    #[error("the program for audio and video cannot be started")]
    Unavailable(#[source] io::Error),
    /// The file is of no format that is allowed, broken, too large a picture, or has nothing to convert. To try again does not
    /// help. Holds the first and last messages of the program, which can quote the file: for a developer, not for the log.
    #[error("the file cannot be read as audio or video")]
    Unreadable(String),
    /// The program was killed or lacks something on this host: memory, room on the disk, an encoder. The file may be good,
    /// or one that needs more memory than [`Ffmpeg::max_memory`] allows. Holds messages, as above.
    #[error("the program for audio and video failed")]
    Failed(String),
    /// The program took too long and was stopped.
    #[error("the program for audio and video took too long")]
    Timeout,
    /// The file is not there or may not be read, or the temporary directory failed.
    #[error("a file could not be opened or written")]
    Io(#[from] io::Error),
}

impl fmt::Debug for ToolError {
    /// Without the messages of the program.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(e) | Self::Io(e) => write!(f, "ToolError({self}: {e})"),
            _ => write!(f, "ToolError({self})"),
        }
    }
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

/// [`MediaTools`] with the programs `ffmpeg` and `ffprobe`. A clone shares the limits of runs at once.
#[derive(Debug, Clone)]
pub struct Ffmpeg {
    ffmpeg: OsString,
    ffprobe: OsString,
    convert_timeout: Duration,
    probe_timeout: Duration,
    max_memory: u64,
    conversions: Arc<Semaphore>,
    looks: Arc<Semaphore>,
}

impl Default for Ffmpeg {
    fn default() -> Self {
        Self::new()
    }
}

impl Ffmpeg {
    /// The programs of the `PATH`. A conversion may take a minute and a look 20 seconds, each with 1 GiB of memory. Two
    /// conversions run at once, and two looks beside them.
    #[must_use]
    pub fn new() -> Self {
        Self {
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            convert_timeout: Duration::from_secs(60),
            probe_timeout: Duration::from_secs(20),
            max_memory: 1 << 30,
            conversions: Arc::new(Semaphore::new(2)),
            looks: Arc::new(Semaphore::new(2)),
        }
    }

    /// Other programs, each a path or a name on the `PATH`.
    #[must_use]
    pub fn programs(mut self, ffmpeg: impl Into<OsString>, ffprobe: impl Into<OsString>) -> Self {
        self.ffmpeg = ffmpeg.into();
        self.ffprobe = ffprobe.into();
        self
    }

    /// Other time limits. Waiting for a turn does not count and has no limit.
    #[must_use]
    pub const fn timeouts(mut self, convert: Duration, probe: Duration) -> Self {
        self.convert_timeout = convert;
        self.probe_timeout = probe;
        self
    }

    /// How many bytes of memory a program may use. One that needs more ends with [`ToolError::Failed`]. On Linux only: on
    /// other systems nothing but the size of the pictures is limited.
    #[must_use]
    pub const fn max_memory(mut self, bytes: u64) -> Self {
        self.max_memory = bytes;
        self
    }

    /// How many conversions run at once, at least one, and how many looks beside them; further calls wait. One conversion
    /// of a video uses about four cores.
    #[must_use]
    pub fn at_once(mut self, runs: usize) -> Self {
        let runs = runs.clamp(1, Semaphore::MAX_PERMITS);
        self.conversions = Arc::new(Semaphore::new(runs));
        self.looks = Arc::new(Semaphore::new(runs));
        self
    }

    async fn run(
        &self,
        command: Command,
        turns: &Semaphore,
        limit: Duration,
    ) -> Result<Vec<u8>, ToolError> {
        // Never closed.
        let _turn = turns.acquire().await.map_err(io::Error::other)?;
        tokio::time::timeout(limit, finish(command, self.max_memory))
            .await
            // The process is killed as it is dropped.
            .map_err(|_| ToolError::Timeout)?
    }
}

#[async_trait]
impl MediaTools for Ffmpeg {
    async fn probe(&self, path: &Path) -> Result<MediaFacts, ToolError> {
        let dir = TempDir::new()?;
        let (input, start) = input_in(&dir, path).await?;
        if let Some(facts) = animated_webp(&start) {
            return facts.ok_or_else(|| ToolError::Unreadable("too large a picture".into()));
        }
        let mut command = Command::new(&self.ffprobe);
        command
            .args(["-v", "error"])
            .args(limits(PROBED_FORMATS, &PROBED_PIXELS.to_string()))
            .args(["-of", "json", "-show_entries"])
            .arg(
                "stream=codec_type,width,height,sample_aspect_ratio,duration:\
                 stream_disposition=attached_pic:stream_side_data=rotation:\
                 format=format_name,duration:format_tags=major_brand",
            )
            .arg("-i")
            .arg(file_url(&input)?);
        let json = self.run(command, &self.looks, self.probe_timeout).await?;
        parse_probe(&json).ok_or_else(|| ToolError::Unreadable("no picture and no sound".into()))
    }

    async fn convert(&self, path: &Path, profile: Profile) -> Result<Converted, ToolError> {
        let dir = TempDir::new()?;
        let (input, _) = input_in(&dir, path).await?;
        let out = output_in(&dir, profile);
        let mut command = Command::new(&self.ffmpeg);
        command
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
            .args(["-filter_threads", THREADS])
            .args(limits(CONVERTED_FORMATS, CONVERTED_PIXELS))
            .arg("-i")
            .arg(file_url(&input)?)
            .args(profile.args())
            .args(["-threads", THREADS])
            .arg(file_url(&out)?);
        self.run(command, &self.conversions, self.convert_timeout)
            .await?;
        let size = tokio::fs::metadata(&out).await?.len();
        if size == 0 {
            return Err(ToolError::Unreadable("the result is empty".into()));
        }
        Ok(Converted { dir, profile, size })
    }
}

/// Input options that keep a hostile file from naming others and from filling the memory.
const fn limits<'a>(formats: &'a str, pixels: &'a str) -> [&'a str; 8] {
    [
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        formats,
        "-max_pixels",
        pixels,
        "-threads",
        THREADS,
    ]
}

/// The file at `path` under a name that tells nothing. `ffmpeg` goes by the extension too: it takes `photo.jpg` for the
/// first of a series of pictures, which is not allowed, and `%d` in a name for a number. Beside it the first bytes.
async fn input_in(dir: &TempDir, path: &Path) -> Result<(PathBuf, Vec<u8>), ToolError> {
    let path = std::path::absolute(path)?;
    if !tokio::fs::metadata(&path).await?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file").into());
    }
    // An error is told here, where it is not taken for a broken file.
    let file = tokio::fs::File::open(&path).await?;
    let mut start = Vec::new();
    file.take(30).read_to_end(&mut start).await?;
    if let Some((b"ftyp", brand)) = start.get(4..12).and_then(<[u8]>::split_first_chunk)
        && PHOTO_BRANDS.iter().any(|b| b.as_bytes() == brand)
    {
        return Err(ToolError::Unreadable("a photo (HEIC or AVIF)".into()));
    }
    #[cfg(unix)]
    let path = {
        let link = dir.path().join("in");
        tokio::fs::symlink(&path, &link).await?;
        link
    };
    #[cfg(not(unix))]
    let _ = dir;
    Ok((path, start))
}

/// The facts of a moving WebP, which many versions of `ffprobe` cannot read, from the start of the file. The inner `None`
/// is for one that is too large.
fn animated_webp(start: &[u8]) -> Option<Option<MediaFacts>> {
    const ANIMATED: u8 = 2;
    let start: &[u8; 30] = start.first_chunk()?;
    if !start.starts_with(b"RIFF") || start[8..16] != *b"WEBPVP8X" || start[20] & ANIMATED == 0 {
        return None;
    }
    let width = u32::from_le_bytes([start[24], start[25], start[26], 0]) + 1;
    let height = u32::from_le_bytes([start[27], start[28], start[29], 0]) + 1;
    let fits = width
        .checked_mul(height)
        .is_some_and(|pixels| pixels <= PROBED_PIXELS);
    Some(fits.then_some(MediaFacts {
        has_video: true,
        width: Some(width),
        height: Some(height),
        ..MediaFacts::default()
    }))
}

/// `path` so that neither a dash nor a colon in it means anything.
fn file_url(path: &Path) -> io::Result<OsString> {
    let mut url = OsString::from("file:");
    url.push(std::path::absolute(path)?);
    Ok(url)
}

/// Runs a program to its end and returns what it printed.
async fn finish(mut command: Command, max_memory: u64) -> Result<Vec<u8>, ToolError> {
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
    limit_memory(&child, max_memory)?;
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let (out, err, status) = tokio::join!(
        start_of(out, MAX_STDOUT),
        ends_of(err, MAX_STDERR),
        child.wait()
    );
    let status = status?;
    if status.success() {
        return Ok(out?);
    }
    let said = String::from_utf8_lossy(&err?).trim().to_owned();
    // Without a code it was killed, for instance because the memory of the host was used up. 255 is what ffmpeg ends with
    // when it is asked to stop, as when the server is shut down, and 126 and 127 mean that it did not even start.
    // ffmpeg also makes 255 of the error -1, which some of its readers give for a broken file; then it says so.
    let host = matches!(status.code(), None | Some(126 | 127))
        || (status.code() == Some(255) && !said.contains("Operation not permitted"))
        || FAULTS_OF_THE_HOST.iter().any(|f| said.contains(f));
    Err(if host {
        ToolError::Failed(said)
    } else {
        ToolError::Unreadable(said)
    })
}

/// Set when the program has just started, before it has read anything of the file.
#[cfg(target_os = "linux")]
fn limit_memory(child: &Child, bytes: u64) -> io::Result<()> {
    use rustix::process::{Pid, Resource, Rlimit, getrlimit, prlimit};
    let Some(pid) = child.id().and_then(|id| Pid::from_raw(id.try_into().ok()?)) else {
        return Ok(());
    };
    // Nobody may raise the limit that the server has itself.
    let bytes = getrlimit(Resource::Data)
        .maximum
        .map_or(bytes, |own| own.min(bytes));
    let limit = Rlimit {
        current: Some(bytes),
        maximum: Some(bytes),
    };
    prlimit(Some(pid), Resource::Data, limit)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::unnecessary_wraps, reason = "as on Linux")]
fn limit_memory(_: &Child, _: u64) -> io::Result<()> {
    Ok(())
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

/// The first and the last `max` bytes of a pipe.
async fn ends_of(pipe: Option<impl AsyncRead + Unpin>, max: usize) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let Some(mut pipe) = pipe else {
        return Ok(kept);
    };
    (&mut pipe).take(max as u64).read_to_end(&mut kept).await?;
    let mut end = Vec::with_capacity(max + 8_192);
    while pipe.read_buf(&mut end).await? > 0 {
        end.drain(..end.len().saturating_sub(max));
    }
    kept.append(&mut end);
    Ok(kept)
}
