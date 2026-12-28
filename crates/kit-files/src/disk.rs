use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::key::FileKey;
use crate::range::ByteRange;
use crate::store::{ByteStream, FileBody, FileStore, StoreError, Stored};

/// Holds the files that are still arriving. No key begins with a dot.
const ARRIVING: &str = ".arriving";
/// Ends the name of a directory. No key has it, so a file and a directory never want the same name.
const DIRECTORY: &str = "~";
/// Bytes per write, and hashed at a time.
const WRITE: usize = 256 * 1024;
/// Bytes per read.
const READ: usize = 64 * 1024;

/// Keeps files in a directory of the local disk, for one or several processes. The file `a/b.png` is `a~/b.png` below it.
///
/// A new file is written to the side, brought to the disk and then given its name in one step that fails if the name is
/// taken. That needs a file system with hard links, as all usual ones of Linux and macOS have. On Unix, files can be read
/// and written by the user of the process only (`0600`, directories `0700`).
///
/// A symbolic link below the directory is an error, not followed. This guards against links that lie there, not against
/// somebody who can change the directory at the same moment: give nobody else access to it.
///
/// A process that dies while a file arrives leaves it in `.arriving`: call [`DiskStore::remove_leftovers`] now and then.
/// Directories stay when their last file goes: put many files in one, by date for instance, not each in its own.
#[derive(Debug, Clone)]
pub struct DiskStore {
    root: PathBuf,
}

impl DiskStore {
    /// Opens the directory `root` and creates it if it is missing.
    ///
    /// # Errors
    /// It cannot be created, or what it needs inside is a link or a file.
    pub async fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        blocking(move || {
            let missing: Vec<_> = root.ancestors().take_while(|p| !p.exists()).collect();
            directories().recursive(true).create(&root)?;
            for made in missing {
                let parent = made.parent().filter(|p| !p.as_os_str().is_empty());
                sync_directory(parent.unwrap_or(Path::new(".")))?;
            }
            let root = root.canonicalize()?;
            // A process may have died after it made the directory. Who may not read the parent has not made it.
            match root.parent().map_or(Ok(()), sync_directory) {
                Err(e) if e.kind() != ErrorKind::PermissionDenied => return Err(e),
                _ => {}
            }
            make_directory(&root.join(ARRIVING))?;
            sync_directory(&root)?;
            is_directory(&root.join(ARRIVING))?;
            Ok(Self { root })
        })
        .await
    }

    /// Where the file is, for a tool that needs a path. It does not say whether the file is there. Only read it: the size and
    /// the hash of a file are known to others.
    pub fn path(&self, key: &FileKey) -> PathBuf {
        let mut parts = key.as_str().split('/').peekable();
        let mut path = self.root.clone();
        while let Some(part) = parts.next() {
            if parts.peek().is_some() {
                path.push(format!("{part}{DIRECTORY}"));
            } else {
                path.push(part);
            }
        }
        path
    }

    /// Removes files that never finished and got their last bytes more than `older_than` ago, and returns their number. Choose
    /// more than the longest pause of an upload; a day is plenty.
    ///
    /// # Errors
    /// The disk failed; what was removed before stays removed.
    pub async fn remove_leftovers(&self, older_than: Duration) -> io::Result<u64> {
        let arriving = self.root.join(ARRIVING);
        blocking(move || {
            is_directory(&arriving)?;
            let mut removed = 0;
            for entry in fs::read_dir(&arriving)? {
                let entry = entry?;
                let changed = match entry.metadata() {
                    Ok(meta) => meta.modified()?,
                    // It has just arrived.
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                if changed.elapsed().is_ok_and(|age| age > older_than) {
                    remove(&entry.path())?;
                    removed += 1;
                }
            }
            Ok(removed)
        })
        .await
    }

    /// Opens the file for reading; `None` if there is none.
    async fn file(&self, key: &FileKey) -> Result<Option<(File, u64)>, StoreError> {
        let (root, path) = (self.root.clone(), self.path(key));
        blocking(move || {
            if !is_plain(&root, &path)? {
                return Ok(None);
            }
            let Some(file) = missing_as_none(File::open(&path))? else {
                return Ok(None);
            };
            let meta = file.metadata()?;
            Ok(meta.is_file().then_some((file, meta.len())))
        })
        .await
        .map_err(StoreError::Backend)
    }
}

#[async_trait]
impl FileStore for DiskStore {
    async fn put(
        &self,
        key: &FileKey,
        mut body: ByteStream,
        max_bytes: u64,
    ) -> Result<Stored, StoreError> {
        if self.size(key).await?.is_some() {
            return Err(StoreError::Exists);
        }
        let at = self
            .root
            .join(ARRIVING)
            .join(Uuid::new_v4().simple().to_string());
        // The guard is made with the file: if this future is dropped meanwhile, the result is, and the file goes with it.
        let (arriving, file) = blocking(move || {
            // Also if it was replaced by a link since the store was opened.
            at.parent().map_or(Ok(()), is_directory)?;
            let file = new_file(&at)?;
            Ok((Arriving(at), file))
        })
        .await
        .map_err(StoreError::Backend)?;
        let mut file = BufWriter::with_capacity(WRITE, tokio::fs::File::from_std(file));
        let (mut size, mut hash) = (0_u64, Sha256::new());
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(StoreError::Source)?;
            size = size.saturating_add(chunk.len() as u64);
            if size > max_bytes {
                return Err(StoreError::TooLarge);
            }
            for piece in chunk.chunks(WRITE) {
                hash.update(piece);
                file.write_all(piece).await.map_err(StoreError::Backend)?;
            }
        }
        file.flush().await.map_err(StoreError::Backend)?;
        let file = file.into_inner().into_std().await;
        let (root, path) = (self.root.clone(), self.path(key));
        // The guard goes along: if this future is dropped now, the work goes on and still cleans up.
        let named = blocking(move || {
            file.sync_all()?;
            let parent = path.parent().unwrap_or(&root);
            make_directories(&root, parent)?;
            let named = match fs::hard_link(&arriving.0, &path) {
                Ok(()) => true,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
                Err(e) => return Err(e),
            };
            if named && let Err(e) = sync_up_to(&root, parent) {
                // It may not survive a power cut, so it is not stored.
                let _ = fs::remove_file(&path);
                return Err(e);
            }
            drop(arriving);
            Ok(named)
        })
        .await
        .map_err(StoreError::Backend)?;
        if named {
            Ok(Stored::new(size, hash.finalize().into()))
        } else {
            Err(StoreError::Exists)
        }
    }

    async fn get(
        &self,
        key: &FileKey,
        range: Option<ByteRange>,
    ) -> Result<Option<FileBody>, StoreError> {
        let Some((file, size)) = self.file(key).await? else {
            return Ok(None);
        };
        let mut file = tokio::fs::File::from_std(file);
        let len = match range {
            None => size,
            Some(range) => {
                let range = range.within(size).ok_or(StoreError::NoSuchPart)?;
                file.seek(SeekFrom::Start(range.start))
                    .await
                    .map_err(StoreError::Backend)?;
                range.len()
            }
        };
        let stream = ReaderStream::with_capacity(file.take(len), READ);
        Ok(Some(FileBody::new(size, Box::pin(stream))))
    }

    async fn size(&self, key: &FileKey) -> Result<Option<u64>, StoreError> {
        let (root, path) = (self.root.clone(), self.path(key));
        blocking(move || {
            if !is_plain(&root, &path)? {
                return Ok(None);
            }
            let meta = missing_as_none(fs::symlink_metadata(&path))?;
            Ok(meta.filter(fs::Metadata::is_file).map(|m| m.len()))
        })
        .await
        .map_err(StoreError::Backend)
    }

    async fn delete(&self, key: &FileKey) -> Result<(), StoreError> {
        let (root, path) = (self.root.clone(), self.path(key));
        blocking(move || {
            is_plain(&root, &path)?;
            remove(&path)?;
            // Otherwise a power cut could bring it back. Also if it was gone already: the call before may have failed here.
            missing_as_none(sync_directory(path.parent().unwrap_or(&root)))?;
            Ok(())
        })
        .await
        .map_err(StoreError::Backend)
    }

    async fn remove_leftovers(&self, older_than: Duration) -> Result<u64, StoreError> {
        Self::remove_leftovers(self, older_than)
            .await
            .map_err(StoreError::Backend)
    }
}

/// A file that is not complete yet; removed when this is dropped.
struct Arriving(PathBuf);

impl Drop for Arriving {
    fn drop(&mut self) {
        // What cannot be removed now is a leftover for later.
        let _ = fs::remove_file(&self.0);
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)?
}

/// `None` also if a part of the path is a file, not a directory.
fn missing_as_none<T>(found: io::Result<T>) -> io::Result<Option<T>> {
    match found {
        Ok(found) => Ok(Some(found)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e),
    }
}

fn remove(path: &Path) -> io::Result<()> {
    missing_as_none(fs::remove_file(path)).map(|_| ())
}

/// Whether there is something at `path`; an error if a link is on the way from `root` to it, or is what it names.
fn is_plain(root: &Path, path: &Path) -> io::Result<bool> {
    let below = path.strip_prefix(root).map_err(io::Error::other)?;
    let mut at = root.to_path_buf();
    for part in below {
        at.push(part);
        match missing_as_none(fs::symlink_metadata(&at))? {
            None => return Ok(false),
            Some(meta) if meta.is_symlink() => {
                return Err(io::Error::other("a symbolic link in the file store"));
            }
            Some(_) => {}
        }
    }
    Ok(true)
}

/// Creates what is missing between `root` and `directory`.
fn make_directories(root: &Path, directory: &Path) -> io::Result<()> {
    if is_plain(root, directory)? {
        return Ok(());
    }
    let below = directory.strip_prefix(root).map_err(io::Error::other)?;
    let mut at = root.to_path_buf();
    for part in below {
        at.push(part);
        make_directory(&at)?;
    }
    Ok(())
}

/// One that is there already is fine.
fn make_directory(directory: &Path) -> io::Result<()> {
    match directories().create(directory) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// An error if it is a link to one.
fn is_directory(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::other("not a directory of the file store"))
    }
}

/// Brings the names on the way from `root` to `directory` to the disk. All of them each time: one that is there may have been
/// made a moment ago by somebody who has not come to this yet, or never will.
fn sync_up_to(root: &Path, directory: &Path) -> io::Result<()> {
    directory
        .ancestors()
        .take_while(|p| p.starts_with(root))
        .try_for_each(sync_directory)
}

fn directories() -> DirBuilder {
    #[cfg_attr(not(unix), allow(unused_mut, reason = "only Unix has a mode to set"))]
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
}

fn new_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Brings the names in it to the disk. Only Unix can open a directory for that.
fn sync_directory(directory: &Path) -> io::Result<()> {
    if cfg!(unix) {
        File::open(directory)?.sync_all()?;
    }
    Ok(())
}
