//! gzip, then age encryption, streamed into a 0600 temp file; sha256 and chunking of the result.

use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use flate2::{Compression, write::GzEncoder};
use kit_db::Uuid;
use kit_jobs::CancellationToken;
use sha2::{Digest, Sha256};

use crate::dump::DumpError;
use crate::telegram::MULTIPART_ROOM;

/// Telegram bots may upload 50 MB; parts stay well under that (decimal megabytes).
pub const MAX_PART_BYTES: u64 = 45_000_000;
pub(crate) const DEFAULT_PART_BYTES: u64 = 20_000_000;

/// A temp file that is removed when dropped (also on early return and panic).
pub(crate) struct TempFile {
    path: PathBuf,
}

const TEMP_PREFIX: &str = "backup-";
const TEMP_SUFFIX: &str = ".age";

/// The run a temp file belongs to; `None` for every other name.
fn temp_run_id(name: &str) -> Option<Uuid> {
    let id = name.strip_prefix(TEMP_PREFIX)?.strip_suffix(TEMP_SUFFIX)?;
    let simple = id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if simple {
        Uuid::try_parse(id).ok()
    } else {
        None
    }
}

/// The regular files in `dir` named like a run's temp file, with that run's id.
pub(crate) fn temp_files(dir: &Path) -> std::io::Result<Vec<(Uuid, PathBuf)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(id) = entry.file_name().to_str().and_then(temp_run_id)
            && entry.file_type().is_ok_and(|t| t.is_file())
        {
            out.push((id, entry.path()));
        }
    }
    Ok(out)
}

impl TempFile {
    /// Creates `backup-<id>.age` in `dir`, exclusively and readable by the owner only (0600).
    pub(crate) fn create(dir: &Path, id: &str) -> std::io::Result<(TempFile, File)> {
        let path = dir.join(format!("{TEMP_PREFIX}{id}{TEMP_SUFFIX}"));
        let mut opts = OpenOptions::new();
        opts.write(true).read(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let file = opts.open(&path)?;
        Ok((TempFile { path }, file))
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(error = %e, "backup temp file could not be removed");
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PipelineError {
    Dump(DumpError),
    /// Encryption could not be set up.
    Encrypt,
    /// The file could not be written (disk full, ...).
    Io,
}

/// Hashes what passes through to the file, so the file is not read a second time.
/// Fails once the run is cancelled, which stops any dumper that is still writing.
struct Hashing<'a> {
    file: &'a File,
    hash: Sha256,
    cancel: CancellationToken,
}

impl Write for Hashing<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(std::io::Error::other("backup cancelled"));
        }
        let n = self.file.write(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// Passes what `fill` writes through gzip and age into `file` (new and empty), flushes it and returns its size
/// and lowercase hex sha256.
pub(crate) fn encrypt(
    fill: impl FnOnce(&mut dyn Write) -> Result<(), DumpError>,
    recipient: &age::x25519::Recipient,
    file: &File,
    cancel: &CancellationToken,
) -> Result<(u64, String), PipelineError> {
    let recipients: [&dyn age::Recipient; 1] = [recipient];
    let encryptor = age::Encryptor::with_recipients(recipients.into_iter())
        .map_err(|_| PipelineError::Encrypt)?;
    let writer = encryptor
        .wrap_output(Hashing {
            file,
            hash: Sha256::new(),
            cancel: cancel.clone(),
        })
        .map_err(|_| PipelineError::Io)?;
    let mut gz = GzEncoder::new(writer, Compression::new(6));
    fill(&mut gz).map_err(PipelineError::Dump)?;
    let writer = gz.finish().map_err(|_| PipelineError::Io)?;
    let Hashing { hash, .. } = writer.finish().map_err(|_| PipelineError::Io)?;
    file.sync_all().map_err(|_| PipelineError::Io)?;
    file.metadata()
        .map(|m| (m.len(), hex(&hash.finalize())))
        .map_err(|_| PipelineError::Io)
}

/// Lowercase hex sha256 of a whole file (streamed), to check the running hash in tests.
#[cfg(test)]
fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// How many parts of at most `part` bytes `size` bytes make (at least one).
pub(crate) fn part_count(size: u64, part: u64) -> u64 {
    size.div_ceil(part.max(1)).max(1)
}

/// Reads part `index` (0-based) of the file: bytes `[index*part, min(size, (index+1)*part))`, with room for
/// the request around it. Nobody else may read or write the file meanwhile.
pub(crate) fn read_part(
    mut file: &File,
    index: u64,
    part: u64,
    size: u64,
) -> std::io::Result<Vec<u8>> {
    let start = index.saturating_mul(part);
    let len = size.saturating_sub(start).min(part);
    file.seek(SeekFrom::Start(start))?;
    let len = usize::try_from(len).unwrap_or(0);
    let mut buf = Vec::with_capacity(len + MULTIPART_ROOM);
    buf.resize(len, 0);
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// Writes `data` to a fresh file (tests).
#[cfg(test)]
fn write_all(path: &Path, data: &[u8]) {
    use std::io::Write as _;
    File::create(path).unwrap().write_all(data).unwrap();
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )]
    use super::*;
    use crate::dump::Dumper;
    use std::io::Cursor;

    fn encrypt_dump(
        dumper: &dyn Dumper,
        recipient: &age::x25519::Recipient,
        file: File,
        cancel: &CancellationToken,
    ) -> Result<(u64, String), PipelineError> {
        encrypt(
            |sink| dumper.dump_until(sink, cancel),
            recipient,
            &file,
            cancel,
        )
    }

    struct Fixed(Vec<u8>);
    impl Dumper for Fixed {
        fn dump(&self, sink: &mut dyn Write) -> Result<(), DumpError> {
            sink.write_all(&self.0).map_err(|_| DumpError::Write)
        }
    }
    struct Failing;
    impl Dumper for Failing {
        fn dump(&self, _: &mut dyn Write) -> Result<(), DumpError> {
            Err(DumpError::Failed(Some(1)))
        }
    }

    fn never() -> CancellationToken {
        CancellationToken::new()
    }

    #[test]
    fn a_dumper_that_only_writes_is_stopped_by_a_cancellation() {
        struct Endless(CancellationToken);
        impl Dumper for Endless {
            fn dump(&self, sink: &mut dyn Write) -> Result<(), DumpError> {
                let block: Vec<u8> = (0..=255u8).cycle().take(64 * 1024).collect();
                for i in 0..100_000 {
                    if i == 3 {
                        self.0.cancel();
                    }
                    sink.write_all(&block).map_err(|_| DumpError::Write)?;
                }
                Ok(())
            }
        }
        let id = age::x25519::Identity::generate();
        let d = dir();
        let (tmp, file) = TempFile::create(&d, "t4").unwrap();
        let cancel = CancellationToken::new();
        let e = encrypt_dump(&Endless(cancel.clone()), &id.to_public(), file, &cancel).unwrap_err();
        assert_eq!(e, PipelineError::Dump(DumpError::Write));
        drop(tmp);
        std::fs::remove_dir(&d).unwrap();
    }

    #[test]
    fn only_this_modules_temp_names_are_recognised() {
        let id = kit_db::new_id();
        assert_eq!(
            temp_run_id(&format!("backup-{}.age", id.simple())),
            Some(id)
        );
        for other in [
            format!("backup-{id}.age"),
            format!("backup-{}.age", id.simple().to_string().to_uppercase()),
            format!("backup-{}.age.old", id.simple()),
            format!("my-backup-{}.age", id.simple()),
            "backup-2026.age".to_owned(),
            "backup-.age".to_owned(),
        ] {
            assert_eq!(temp_run_id(&other), None, "{other}");
        }
    }

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("bk-test-{}", kit_db::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn decrypt(identity: &age::x25519::Identity, encrypted: &[u8]) -> Vec<u8> {
        let d = age::Decryptor::new(Cursor::new(encrypted)).unwrap();
        let mut r = d
            .decrypt(std::iter::once(identity as &dyn age::Identity))
            .unwrap();
        let mut gz = Vec::new();
        r.read_to_end(&mut gz).unwrap();
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_end(&mut plain)
            .unwrap();
        plain
    }

    #[test]
    fn a_file_that_cannot_be_written_is_not_an_encryption_problem() {
        let id = age::x25519::Identity::generate();
        let d = dir();
        let path = d.join("read-only");
        write_all(&path, b"");
        // The small dump stays in the buffers until the end, so the write fails while finishing.
        let file = File::open(&path).unwrap();
        let e =
            encrypt_dump(&Fixed(b"small".to_vec()), &id.to_public(), file, &never()).unwrap_err();
        assert!(
            matches!(e, PipelineError::Io | PipelineError::Dump(DumpError::Write)),
            "{e:?}"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn encrypts_and_round_trips_with_the_test_key() {
        let id = age::x25519::Identity::generate();
        let plain: Vec<u8> = (0..200_000u32).flat_map(|i| i.to_le_bytes()).collect();
        let d = dir();
        let (tmp, file) = TempFile::create(&d, "t1").unwrap();
        let (size, sha256) =
            encrypt_dump(&Fixed(plain.clone()), &id.to_public(), file, &never()).unwrap();
        assert_eq!(sha256, sha256_file(tmp.path()).unwrap());
        let encrypted = std::fs::read(tmp.path()).unwrap();
        assert_eq!(size, encrypted.len() as u64);
        assert!(!encrypted.windows(16).any(|w| w == &plain[..16]));
        assert!(encrypted.starts_with(b"age-encryption.org/v1"));
        assert_eq!(decrypt(&id, &encrypted), plain);
        // The wrong key cannot read it.
        let other = age::x25519::Identity::generate();
        let dec = age::Decryptor::new(Cursor::new(&encrypted)).unwrap();
        assert!(
            dec.decrypt(std::iter::once(&other as &dyn age::Identity))
                .is_err()
        );
        drop(tmp);
        std::fs::remove_dir(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn temp_file_is_private_and_removed() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = dir();
        let (tmp, _file) = TempFile::create(&d, "t2").unwrap();
        let mode = std::fs::metadata(tmp.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let path = tmp.path().to_owned();
        // A second create with the same id never overwrites.
        assert!(TempFile::create(&d, "t2").is_err());
        drop(tmp);
        assert!(!path.exists());
        std::fs::remove_dir(&d).unwrap();
    }

    #[test]
    fn a_failing_dump_is_reported_and_leaves_no_file_behind() {
        let id = age::x25519::Identity::generate();
        let d = dir();
        let (tmp, file) = TempFile::create(&d, "t3").unwrap();
        let path = tmp.path().to_owned();
        let e = encrypt_dump(&Failing, &id.to_public(), file, &never()).unwrap_err();
        assert_eq!(e, PipelineError::Dump(DumpError::Failed(Some(1))));
        drop(tmp);
        assert!(!path.exists());
        std::fs::remove_dir(&d).unwrap();
    }

    #[test]
    fn chunking_covers_the_file_exactly() {
        assert_eq!(part_count(0, 10), 1);
        assert_eq!(part_count(1, 10), 1);
        assert_eq!(part_count(10, 10), 1);
        assert_eq!(part_count(11, 10), 2);
        assert_eq!(part_count(100, 10), 10);
        assert_eq!(part_count(MAX_PART_BYTES * 2 + 1, MAX_PART_BYTES), 3);
        let d = dir();
        let path = d.join("f.bin");
        let data: Vec<u8> = (0..=250u8).cycle().take(1003).collect();
        write_all(&path, &data);
        let size = data.len() as u64;
        let n = part_count(size, 100);
        assert_eq!(n, 11);
        let mut joined = Vec::new();
        let file = File::open(&path).unwrap();
        for i in 0..n {
            let part = read_part(&file, i, 100, size).unwrap();
            assert!(part.len() <= 100);
            joined.extend(part);
        }
        assert_eq!(joined, data);
        assert_eq!(read_part(&file, 10, 100, size).unwrap().len(), 3);
        assert_eq!(sha256_file(&path).unwrap().len(), 64);
        const { assert!(MAX_PART_BYTES <= 45 * 1000 * 1000) };
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&d).unwrap();
    }

    #[test]
    fn sha256_matches_the_known_vector() {
        let d = dir();
        let path = d.join("abc");
        write_all(&path, b"abc");
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&d).unwrap();
    }
}
