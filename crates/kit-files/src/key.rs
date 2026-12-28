use std::fmt;

/// Longest [`FileKey`] in bytes.
pub const MAX_KEY_BYTES: usize = 200;

/// Names a file in a store: parts of ASCII letters, digits, `.`, `_` and `-`, with `/` between them. Each part begins with
/// a letter, a digit or `_`, so there is no `..`, no hidden file and no absolute path.
///
/// `a` and `a/b` can both be files. Make keys of ids, not of the names people give their files. On a disk that ignores case, keys that differ only in case
/// are one file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileKey(String);

/// The text is no [`FileKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not a valid file key")]
pub struct InvalidKey;

impl FileKey {
    /// Checks `key`.
    ///
    /// # Errors
    /// It is empty, longer than [`MAX_KEY_BYTES`], or has a part or a character that is not allowed.
    pub fn new(key: impl Into<String>) -> Result<Self, InvalidKey> {
        let key = key.into();
        let part = |p: &str| {
            p.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        };
        if key.len() <= MAX_KEY_BYTES && key.split('/').all(part) {
            Ok(Self(key))
        } else {
            Err(InvalidKey)
        }
    }

    /// The key as it was given.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FileKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_that_could_leave_the_store_are_refused() {
        for good in ["a", "_x", "2026/12/0193-ab.webp", "a..b", "A/b_c/d.e.f"] {
            assert_eq!(
                FileKey::new(good).map(|k| k.to_string()).as_deref(),
                Ok(good)
            );
        }
        for bad in [
            "",
            "/",
            "/a",
            "a/",
            "a//b",
            ".",
            "..",
            "../a",
            "a/../b",
            "a/.",
            "a/.hidden",
            "-a",
            "a\\b",
            "a\0",
            "a b",
            "a:b",
            "é",
            "a\n",
        ] {
            assert_eq!(FileKey::new(bad), Err(InvalidKey), "{bad:?}");
        }
        assert!(FileKey::new("a".repeat(MAX_KEY_BYTES)).is_ok());
        assert!(FileKey::new("a".repeat(MAX_KEY_BYTES + 1)).is_err());
    }
}
