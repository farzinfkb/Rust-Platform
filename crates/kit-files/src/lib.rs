//! Files that pass through the server: what a person uploads to it, what a channel hands over, what a tool produces.
//! Where browsers talk to an object storage directly, use presigned URLs instead.
//!
//! - [`FileStore`] keeps files under a [`FileKey`]. It takes and gives them as streams, so that a big one never lies in
//!   memory, counts the bytes against a limit while they arrive, and computes their SHA-256 on the way. A file is there
//!   whole or not at all, and is never overwritten.
//! - `DiskStore` (not on `wasm32`) keeps them in a directory; [`MemoryStore`] is for tests.
//! - [`download`] decides how a file is sent to a browser: as which type, under which name and which part of it.
//!
//! The crate knows nothing of rows, owners or permissions. Whoever calls it has checked that the person may have the file.
//!
//! ```
//! use kit_files::{DownloadFile, FileKey, FileStore, MemoryStore, body_of, download};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let store = MemoryStore::new();
//! let key = FileKey::new("tickets/2f6b1c")?;
//! let stored = store.put(&key, body_of("hello"), 1024).await?;
//! assert_eq!(stored.size, 5);
//!
//! let file = DownloadFile::new(stored.size).name("note.txt").content_type("text/plain");
//! let answer = download(&file, Some("bytes=0-1"));
//! assert_eq!(answer.status, 206);
//! let part = store.get(&key, answer.range).await?.ok_or("gone")?;
//! assert_eq!(part.read(1024).await?, "he");
//! # Ok(())
//! # }
//! ```

#[cfg(not(target_arch = "wasm32"))]
mod disk;
mod download;
mod key;
mod memory;
mod range;
mod store;

#[cfg(not(target_arch = "wasm32"))]
pub use disk::DiskStore;
pub use download::{
    Download, DownloadFile, attachment_name, download, may_show_inline, served_type,
};
pub use key::{FileKey, InvalidKey, MAX_KEY_BYTES};
pub use memory::MemoryStore;
pub use range::{ByteRange, RangeRequest, parse_range};
pub use store::{ByteStream, FileBody, FileStore, StoreError, Stored, body_of};
