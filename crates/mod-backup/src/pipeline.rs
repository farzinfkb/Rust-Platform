//! gzip, then age encryption, streamed into a 0600 temp file; sha256 and chunking of the result.

use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};

use crate::dump::{DumpError, Dumper};

/// Telegram bots may upload 50 MB; parts stay well under that (decimal megabytes).
pub const MAX_PART_BYTES: u64 = 45_000_000;
pub const DEFAULT_PART_BYTES: u64 = 20_000_000;

/// A temp file that is removed when dropped (also on early return and panic).
pub struct TempFile {
    path: PathBuf,
}

impl TempFile {
    /// Creates `backup-<id>.age` in `dir`, exclusively and readable by the owner only (0600).
    pub fn create(dir: &Path, id: &str) -> std::io::Result<(TempFile, File)> {
        let path = dir.join(format!("backup-{id}.age"));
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

    pub fn path(&self) -> &Path {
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
pub enum PipelineError {
    Dump(DumpError),
    /// Encryption setup or finishing failed, or the file could not be written.
    Encrypt,
}

/// Dumps through gzip and age into `file`, flushes it and returns its size.
pub fn encrypt_dump(
    dumper: &dyn Dumper,
    recipient: &age::x25519::Recipient,
    file: File,
) -> Result<u64, PipelineError> {
    let recipients: [&dyn age::Recipient; 1] = [recipient];
    let encryptor = age::Encryptor::with_recipients(recipients.into_iter())
        .map_err(|_| PipelineError::Encrypt)?;
    let writer = encryptor
        .wrap_output(file)
        .map_err(|_| PipelineError::Encrypt)?;
    let mut gz = GzEncoder::new(writer, Compression::new(6));
    dumper.dump(&mut gz).map_err(PipelineError::Dump)?;
    let writer = gz.finish().map_err(|_| PipelineError::Encrypt)?;
    let file = writer.finish().map_err(|_| PipelineError::Encrypt)?;
    file.sync_all().map_err(|_| PipelineError::Encrypt)?;
    file.metadata()
        .map(|m| m.len())
        .map_err(|_| PipelineError::Encrypt)
}

/// Lowercase hex sha256 of a whole file (streamed).
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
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

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// How many parts of at most `part` bytes `size` bytes make (at least one).
pub fn part_count(size: u64, part: u64) -> u64 {
    size.div_ceil(part.max(1)).max(1)
}

/// Reads part `index` (0-based) of the file: bytes `[index*part, min(size, (index+1)*part))`.
pub fn read_part(path: &Path, index: u64, part: u64, size: u64) -> std::io::Result<Vec<u8>> {
    let start = index.saturating_mul(part);
    let len = size.saturating_sub(start).min(part);
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; usize::try_from(len).unwrap_or(0)];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// Writes `data` to a fresh file (tests).
#[cfg(test)]
pub fn write_all(path: &Path, data: &[u8]) {
    use std::io::Write as _;
    File::create(path).unwrap().write_all(data).unwrap();
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use std::io::{Cursor, Write};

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
    fn encrypts_and_round_trips_with_the_test_key() {
        let id = age::x25519::Identity::generate();
        let plain: Vec<u8> = (0..200_000u32).flat_map(|i| i.to_le_bytes()).collect();
        let d = dir();
        let (tmp, file) = TempFile::create(&d, "t1").unwrap();
        let size = encrypt_dump(&Fixed(plain.clone()), &id.to_public(), file).unwrap();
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
        let e = encrypt_dump(&Failing, &id.to_public(), file).unwrap_err();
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
        for i in 0..n {
            let part = read_part(&path, i, 100, size).unwrap();
            assert!(part.len() <= 100);
            joined.extend(part);
        }
        assert_eq!(joined, data);
        assert_eq!(read_part(&path, 10, 100, size).unwrap().len(), 3);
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
