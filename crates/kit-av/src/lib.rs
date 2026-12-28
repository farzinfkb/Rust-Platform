//! Audio and video that people send, handled with the programs `ffmpeg` and `ffprobe`: how large a picture and how long a
//! recording is, and conversion into what a channel accepts.
//!
//! - [`MediaTools`] is what an app calls and what its tests replace. [`Ffmpeg`] is the real one.
//! - [`Profile`] names the conversions.
//! - [`MediaFacts`] is what [`MediaTools::probe`] finds.
//!
//! The files come from strangers, so `ffmpeg` may open nothing but the file it is given, in one of a few formats: a playlist
//! that names other files or addresses is refused. No shell is involved, the programs get none of the server's
//! environment, every run has a limit of time, of pixels and, on Linux, of memory, and only a few run at once. Decoders have had bugs all the same. A host that
//! wants more puts the process that calls this crate in a container with limits of its own.
//!
//! The programs are not part of the crate. Where they are missing, calls end with [`ToolError::Unavailable`], and an app can
//! go on without.
//!
//! ```no_run
//! use std::path::Path;
//! use kit_av::{Ffmpeg, MediaTools, Profile, ToolError};
//!
//! # async fn send() -> Result<(), ToolError> {
//! let tools = Ffmpeg::new();
//! let facts = tools.probe(Path::new("/srv/files/recording")).await?;
//! assert!(facts.has_audio, "nothing to hear");
//! let voice = tools.convert(Path::new("/srv/files/recording"), Profile::VoiceOgg).await?;
//! let bytes = voice.bytes().await?;
//! # Ok(())
//! # }
//! ```

mod facts;
mod profile;
#[cfg(not(target_arch = "wasm32"))]
mod tools;

pub use facts::{MediaFacts, parse_probe};
pub use profile::{Profile, SPEECH_BITS_PER_SECOND};
#[cfg(not(target_arch = "wasm32"))]
pub use tools::{Converted, Ffmpeg, MediaTools, ToolError};
