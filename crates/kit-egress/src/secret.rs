//! Redacting wrapper for credentials.

use std::fmt;

use serde::Deserialize;
use subtle::ConstantTimeEq;
use zeroize::Zeroize as _;

/// A string that never shows up in `Debug`, `Display` or logs.
///
/// Deserializable (config files, env) but intentionally **not** serializable.
/// Use [`Secret::expose`] at the single point where the value is actually needed. `==` takes the
/// same time wherever two values of one length differ; only the length can be learned from it.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Wraps a credential. The value is stored as given: no trimming or validation.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The raw value. Never log the result.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// Wiped from memory when dropped. Copies made from [`Secret::expose`] are not.
impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_bytes().ct_eq(other.0.as_bytes()).into()
    }
}

impl Eq for Secret {}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_display_are_redacted() {
        let s = Secret::new("hunter2");
        assert!(!format!("{s:?}").contains("hunter2"));
        assert!(!format!("{s}").contains("hunter2"));
        assert!(!format!("{:#?}", Some(&s)).contains("hunter2"));
        assert_eq!(s.expose(), "hunter2");
    }

    #[test]
    fn equality_covers_every_byte_and_the_length() {
        let s = Secret::new("hunter2");
        assert_eq!(s, Secret::new("hunter2"));
        for other in ["", "Hunter2", "hunter3", "hunter", "hunter22"] {
            assert_ne!(s, Secret::new(other), "{other}");
        }
    }
}
