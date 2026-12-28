//! Files that pass through the server: stored from a stream and read back by the host, without presigned URLs.

use std::fmt;

use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use futures_util::{StreamExt, stream};
use kit_db::{Uuid, new_id};
use kit_files::{ByteRange, ByteStream, DownloadFile, FileBody, FileKey, FileStore};
use kit_http::ApiError;

use crate::Media;
use crate::core::{Backend, PENDING_MAX_AGE_HOURS, retire};
use crate::purpose::{MediaPurpose, Visibility, normalize_mime};
use crate::quota;
use crate::uploads::{SNIFF_BYTES, content_fits};
use crate::util::{MAX_FILENAME_CHARS, clean_filename, db_err, port_err, storage_err, unavailable};

/// A file for [`Media::put_file`].
#[derive(Clone)]
pub struct NewFile<P> {
    owner: Uuid,
    purpose: P,
    filename: String,
    content_type: String,
    max_bytes: Option<u64>,
    quota_owner: Option<Uuid>,
}

impl<P> fmt::Debug for NewFile<P> {
    /// Without the file name, which can hold a person's name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewFile")
            .field("owner", &self.owner)
            .field("content_type", &self.content_type)
            .finish_non_exhaustive()
    }
}

impl<P: MediaPurpose> NewFile<P> {
    /// A file of `purpose` that `owner` uploads. `filename` is for display only and shortened if it is too long;
    /// `content_type` is what the sender claims.
    pub fn new(
        owner: Uuid,
        purpose: P,
        filename: impl Into<String>,
        content_type: impl Into<String>,
    ) -> Self {
        Self {
            owner,
            purpose,
            filename: filename.into(),
            content_type: content_type.into(),
            max_bytes: None,
            quota_owner: None,
        }
    }

    /// A limit below that of the purpose, for instance what a channel accepts.
    #[must_use]
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = Some(max_bytes);
        self
    }

    /// Counts the file against the quota of this owner, often a team and not a person ([`Media::set_quota`]).
    #[must_use]
    pub fn quota_owner(mut self, owner: Uuid) -> Self {
        self.quota_owner = Some(owner);
        self
    }
}

/// A file in the server's store.
#[derive(Clone)]
#[non_exhaustive]
pub struct FileInfo<P> {
    /// Id of the media row.
    pub id: Uuid,
    /// Who uploaded it.
    pub owner: Uuid,
    /// What it is for.
    pub purpose: P,
    /// Its name for display; may be empty.
    pub filename: String,
    /// Its type, one that the purpose allows.
    pub content_type: String,
    /// Its size in bytes.
    pub size: u64,
    /// The SHA-256 of its bytes.
    pub sha256: [u8; 32],
    /// When its upload began.
    pub created_at: DateTime<Utc>,
    key: FileKey,
}

impl<P> fmt::Debug for FileInfo<P> {
    /// Without the file name, which can hold a person's name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileInfo")
            .field("id", &self.id)
            .field("content_type", &self.content_type)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl<P> FileInfo<P> {
    /// What [`kit_files::download`] needs to send it to a browser.
    pub fn as_download(&self) -> DownloadFile<'_> {
        DownloadFile::new(self.size)
            .name(&self.filename)
            .content_type(&self.content_type)
    }
}

/// Why a file was not stored, read, kept or deleted. [`ApiError`] has an answer for each.
#[non_exhaustive]
pub enum FileError {
    /// The host has no file store ([`Media::with_files`]).
    NotConfigured,
    /// The purpose is public: such files need a permanent URL, which only the object storage gives.
    PublicPurpose,
    /// The purpose does not allow this type.
    TypeNotAllowed,
    /// The content is not of the type that the sender claims.
    TypeMismatch,
    /// The file has no bytes.
    Empty,
    /// The file is larger than its limit.
    TooLarge,
    /// The file does not fit into the quota.
    QuotaExceeded,
    /// The file was deleted while it arrived.
    Removed,
    /// The stream broke off.
    Source(std::io::Error),
    /// The file store failed.
    Store(kit_files::StoreError),
    /// Nothing tells which files are in use ([`Media::with_references`]).
    NoReferences,
    /// A module could not tell which files it holds.
    Port(ports::PortError),
    /// The database failed.
    Database(sqlx::Error),
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotConfigured => "no file store is configured",
            Self::PublicPurpose => "files of a public purpose cannot be kept by the server",
            Self::TypeNotAllowed => "the purpose does not allow this type",
            Self::TypeMismatch => "the content is not of the announced type",
            Self::Empty => "the file is empty",
            Self::TooLarge => "the file is larger than allowed",
            Self::QuotaExceeded => "the file does not fit into the quota",
            Self::Removed => "the file was deleted",
            Self::Source(_) => "the source of the file failed",
            Self::Store(e) => return f.write_str(&store_text(e)),
            Self::NoReferences => "nothing is registered that tells which files are in use",
            Self::Port(e) => return write!(f, "port: {e}"),
            Self::Database(e) => return write!(f, "database: {}", kit_db::Redacted(e)),
        })
    }
}

impl fmt::Debug for FileError {
    /// As `Display`: an error of the database can quote the values of a row.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FileError({self})")
    }
}

impl std::error::Error for FileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(e) => Some(e),
            Self::Store(e) => Some(e),
            // Its text can hold values; `Display` has what may be logged.
            _ => None,
        }
    }
}

impl From<sqlx::Error> for FileError {
    fn from(e: sqlx::Error) -> Self {
        Self::Database(e)
    }
}

impl From<FileError> for ApiError {
    fn from(e: FileError) -> Self {
        let answer = |status, code| ApiError::new(status, code, code);
        match e {
            FileError::NotConfigured => unavailable(),
            FileError::PublicPurpose | FileError::NoReferences => {
                ApiError::logged("media file error", e)
            }
            FileError::Port(e) => port_err(e),
            FileError::TypeNotAllowed => {
                ApiError::validation().field("content_type", "media_type_not_allowed")
            }
            FileError::TypeMismatch => {
                answer(StatusCode::UNPROCESSABLE_ENTITY, "media_type_mismatch")
            }
            FileError::Empty => answer(StatusCode::UNPROCESSABLE_ENTITY, "media_empty"),
            FileError::TooLarge => answer(StatusCode::PAYLOAD_TOO_LARGE, "media_too_large"),
            FileError::QuotaExceeded => answer(StatusCode::CONFLICT, "upload_quota_exceeded"),
            FileError::Removed => answer(StatusCode::GONE, "file_removed"),
            FileError::Source(_) => answer(StatusCode::BAD_REQUEST, "upload_interrupted"),
            FileError::Store(e) => storage_err(store_text(&e)),
            FileError::Database(e) => db_err(e),
        }
    }
}

#[derive(sqlx::FromRow)]
struct FileRow {
    owner_id: Uuid,
    purpose: String,
    object_key: String,
    content_type: String,
    filename: String,
    size: i64,
    sha256: Vec<u8>,
    created_at: DateTime<Utc>,
}

/// How an attempt to make a stored file ready ended without an error.
enum Finished {
    Ready(DateTime<Utc>),
    Removed,
    QuotaExceeded,
}

impl<P: MediaPurpose> Media<P> {
    /// Stores a file that the server receives itself: an upload it takes, or what a channel hands over. The caller has
    /// checked that the owner may upload for this purpose ([`crate::Rules::upload_perm`]).
    ///
    /// The type must be one of the purpose, and the first bytes of an image or a PDF must be of one. The size is limited by the
    /// purpose, [`NewFile::max_bytes`] and what is left of the quota. The file counts against the quota once it is stored, so
    /// of two that arrive at once and do not both fit, the later one is refused and removed.
    ///
    /// The row is written before the file. If the process dies or the future is dropped, [`crate::CLEANUP_JOB`] removes both after
    /// a day. A future dropped at the very end may have stored the file; it is then in the library and counted, and
    /// [`Media::delete_unused`] finds that nothing holds it.
    ///
    /// Files under way are not counted yet: many at once can fill the disk beyond the quota for as long as they arrive, so
    /// limit how many a person sends at a time. No database connection is held while the body arrives. It waits for the body as long as that takes: a source
    /// that others control needs a time limit of its own.
    ///
    /// # Errors
    /// See [`FileError`]. The file is then not in the library, unless the database failed in its last answer.
    pub async fn put_file(
        &self,
        new: NewFile<P>,
        body: ByteStream,
    ) -> Result<FileInfo<P>, FileError> {
        let store = self.files()?;
        let rules = new.purpose.rules();
        if rules.visibility != Visibility::Private {
            return Err(FileError::PublicPurpose);
        }
        let content_type = normalize_mime(&new.content_type);
        let ext = rules
            .extension(&content_type)
            .ok_or(FileError::TypeNotAllowed)?;
        let allowed = rules.max_size.min(new.max_bytes.unwrap_or(u64::MAX));
        let left = self.quota_left(new.quota_owner).await?;
        if left == Some(0) {
            return Err(FileError::QuotaExceeded);
        }
        let limit = allowed.min(left.unwrap_or(u64::MAX));

        let (first, body) = peek(body).await?;
        if first.is_empty() {
            return Err(FileError::Empty);
        }
        if !content_fits(&content_type, &first) {
            return Err(FileError::TypeMismatch);
        }

        let id = new_id();
        let now = Utc::now();
        let purpose = new.purpose.as_str();
        let key = format!("{purpose}/{}/{id}.{ext}", now.format("%Y/%m"));
        let key = FileKey::new(key).map_err(store_failure)?;
        let filename: String = clean_filename(&new.filename)
            .chars()
            .take(MAX_FILENAME_CHARS)
            .collect();
        sqlx::query(
            "INSERT INTO media.media
                 (id, owner_id, purpose, visibility, object_key, content_type, filename, size,
                  upload_expires_at, backend)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(id)
        .bind(new.owner)
        .bind(purpose)
        .bind(Visibility::Private.as_str())
        .bind(key.as_str())
        .bind(&content_type)
        .bind(&filename)
        // The most it can be, until the size is known.
        .bind(i64::try_from(limit).unwrap_or(i64::MAX).max(1))
        // While it arrives, a purge is not the last one.
        .bind(now + Duration::hours(PENDING_MAX_AGE_HOURS))
        .bind(Backend::File.as_str())
        .execute(self.db().pool())
        .await?;

        let stored = match store.put(&key, body, limit).await {
            Ok(stored) => stored,
            Err(e) => {
                use kit_files::StoreError;
                let e = match e {
                    StoreError::TooLarge if limit < allowed => FileError::QuotaExceeded,
                    StoreError::TooLarge => FileError::TooLarge,
                    StoreError::Source(e) => FileError::Source(e),
                    // The file may be there all the same.
                    e => {
                        self.abandon(id).await;
                        return Err(FileError::Store(e));
                    }
                };
                self.discard(store, id, &key).await;
                return Err(e);
            }
        };
        let size = i64::try_from(stored.size).map_err(|_| FileError::TooLarge)?;
        let finished = self.finish(id, size, &stored.sha256, new.quota_owner);
        let refused = match finished.await {
            Ok(Finished::Ready(created_at)) => {
                return Ok(FileInfo {
                    id,
                    owner: new.owner,
                    purpose: new.purpose,
                    filename,
                    content_type,
                    size: stored.size,
                    sha256: stored.sha256,
                    created_at,
                    key,
                });
            }
            Ok(Finished::Removed) => FileError::Removed,
            Ok(Finished::QuotaExceeded) => FileError::QuotaExceeded,
            Err(e) => {
                // It may have been committed: then the purge gives the bytes back.
                self.abandon(id).await;
                return Err(e.into());
            }
        };
        self.discard(store, id, &key).await;
        Err(refused)
    }

    /// The file with this id; `None` if there is none, it is not complete, it was deleted, or it is in the object storage.
    /// The caller checks who may have it.
    ///
    /// # Errors
    /// [`FileError::Database`].
    pub async fn file(&self, id: Uuid) -> Result<Option<FileInfo<P>>, FileError> {
        let row: Option<FileRow> = sqlx::query_as(
            "SELECT owner_id, purpose, object_key, content_type, filename, size, sha256, created_at
               FROM media.media WHERE id = $1 AND status = 'ready' AND backend = $2",
        )
        .bind(id)
        .bind(Backend::File.as_str())
        .fetch_optional(self.db().pool())
        .await?;
        row.map(|row| {
            let unreadable = |what: &str| FileError::Database(sqlx::Error::Decode(what.into()));
            Ok(FileInfo {
                id,
                owner: row.owner_id,
                purpose: P::parse(&row.purpose).ok_or_else(|| unreadable("unknown purpose"))?,
                filename: row.filename,
                content_type: row.content_type,
                size: row.size.unsigned_abs(),
                sha256: row
                    .sha256
                    .try_into()
                    .map_err(|_| unreadable("not a SHA-256"))?,
                created_at: row.created_at,
                key: FileKey::new(row.object_key).map_err(|_| unreadable("not a file key"))?,
            })
        })
        .transpose()
    }

    /// Reads a file, or the part `range` of it; `None` if it was removed since `file` was looked up.
    ///
    /// ```no_run
    /// # use kit_db::Uuid;
    /// # use mod_media::{FileError, Media, MediaPurpose};
    /// /// Status, headers and body of an answer. The person may have the file, as checked before.
    /// async fn send<P: MediaPurpose>(media: &Media<P>, id: Uuid, range: Option<&str>) -> Result<(), FileError> {
    ///     let Some(file) = media.file(id).await? else {
    ///         return Ok(()); // 404
    ///     };
    ///     let answer = kit_files::download(&file.as_download(), range);
    ///     if answer.status != 416 {
    ///         let body = media.read_file(&file, answer.range).await?;
    ///         // Send `answer.status`, `answer.headers` and the stream of `body`.
    ///     }
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    /// [`FileError::NotConfigured`] or [`FileError::Store`].
    pub async fn read_file(
        &self,
        file: &FileInfo<P>,
        range: Option<ByteRange>,
    ) -> Result<Option<FileBody>, FileError> {
        self.files()?
            .get(&file.key, range)
            .await
            .map_err(FileError::Store)
    }

    fn files(&self) -> Result<&dyn FileStore, FileError> {
        self.0.files.as_deref().ok_or(FileError::NotConfigured)
    }

    async fn quota_left(&self, owner: Option<Uuid>) -> Result<Option<u64>, FileError> {
        let Some(owner) = owner else {
            return Ok(None);
        };
        let mut conn = self.db().pool().acquire().await?;
        Ok(self.usage(&mut conn, owner).await?.left())
    }

    /// Makes the row of a stored file ready and counts it against the quota, or changes nothing.
    async fn finish(
        &self,
        id: Uuid,
        size: i64,
        sha256: &[u8],
        quota_owner: Option<Uuid>,
    ) -> Result<Finished, sqlx::Error> {
        let mut tx = self.db().pool().begin().await?;
        let created_at: Option<DateTime<Utc>> = sqlx::query_scalar(
            // Nothing writes the file again: the first purge is the last one.
            "UPDATE media.media
                SET status = 'ready', ready_at = now(), size = $2, sha256 = $3, quota_owner = $4,
                    upload_expires_at = now() - interval '1 hour'
              WHERE id = $1 AND status = 'pending' RETURNING created_at",
        )
        .bind(id)
        .bind(size)
        .bind(sha256)
        .bind(quota_owner)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(created_at) = created_at else {
            return Ok(Finished::Removed);
        };
        if let Some(owner) = quota_owner
            && !quota::charge(&mut tx, owner, size).await?
        {
            tx.rollback().await?;
            return Ok(Finished::QuotaExceeded);
        }
        tx.commit().await?;
        Ok(Finished::Ready(created_at))
    }

    /// Removes a file that was refused, and its row. What fails is left to the clean-up.
    async fn discard(&self, store: &dyn FileStore, id: Uuid, key: &FileKey) {
        if let Err(e) = store.delete(key).await {
            tracing::warn!(media_id = %id, error = %store_text(&e), "refused file left to the clean-up");
            return self.abandon(id).await;
        }
        let gone = sqlx::query("DELETE FROM media.media WHERE id = $1 AND status = 'pending'")
            .bind(id)
            .execute(self.db().pool())
            .await;
        if let Err(e) = gone {
            tracing::warn!(media_id = %id, error = %kit_db::Redacted(&e), "row of a refused file left to the clean-up");
        }
    }

    /// Retires the row of a failed upload now; when that fails too, the clean-up does it later.
    pub(crate) async fn abandon(&self, id: Uuid) {
        let retired = async {
            let mut tx = self.db().pool().begin().await?;
            retire(&mut tx, id, None).await?;
            tx.commit().await
        };
        if let Err(e) = retired.await {
            tracing::warn!(media_id = %id, error = %kit_db::Redacted(&e), "failed upload left to the clean-up");
        }
    }
}

/// What failed and why, as far as it can be logged: the text of a store of the host could name the file.
pub(crate) fn store_text(e: &kit_files::StoreError) -> String {
    let kit_files::StoreError::Backend(cause) = e else {
        return e.to_string();
    };
    match cause.raw_os_error() {
        Some(code) => format!("{e}: {}", std::io::Error::from_raw_os_error(code)),
        None => format!("{e}: {}", cause.kind()),
    }
}

fn store_failure(e: kit_files::InvalidKey) -> FileError {
    FileError::Store(kit_files::StoreError::Backend(std::io::Error::other(e)))
}

/// The first bytes of `body`, up to [`SNIFF_BYTES`], and the whole of it again.
async fn peek(body: ByteStream) -> Result<(Vec<u8>, ByteStream), FileError> {
    let mut body = body.fuse();
    let mut first = Vec::new();
    let mut chunks = Vec::new();
    while first.len() < SNIFF_BYTES {
        let Some(chunk) = body.next().await else {
            break;
        };
        let chunk = chunk.map_err(FileError::Source)?;
        if !chunk.is_empty() {
            first.extend(chunk.iter().take(SNIFF_BYTES - first.len()));
            chunks.push(Ok(chunk));
        }
    }
    Ok((first, Box::pin(stream::iter(chunks).chain(body))))
}
