//! Compact callback codec: `prefix:arg1:arg2`, at most 64 bytes.

use super::keyboard::MAX_CALLBACK_DATA_BYTES;

/// Why callback data cannot be encoded or decoded. On decode this means a stale or forged button:
/// callers ignore the press.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallbackError {
    /// The prefix is empty or has another character.
    #[error("callback prefix must be 1+ of a-z, 0-9, _ or -")]
    BadPrefix,
    /// `:` separates the arguments, so none can hold one.
    #[error("callback argument contains `:`")]
    ColonInArgument,
    /// Over Telegram's limit.
    #[error("callback is {len} bytes, at most {MAX_CALLBACK_DATA_BYTES} allowed")]
    TooLong {
        /// Length in bytes.
        len: usize,
    },
}

/// A button's `callback_data` split into a routing prefix and its arguments. Telegram echoes the
/// data back from the client, so it is untrusted input: handlers must re-check ownership and
/// permission.
#[derive(Clone, PartialEq, Eq)]
pub struct Callback {
    /// What [`Router::callback`](crate::Router::callback) routes by.
    pub prefix: String,
    /// What follows the prefix, in order.
    pub args: Vec<String>,
}

/// Without its content, which a client can make up.
impl std::fmt::Debug for Callback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Callback")
            .field("args", &self.args.len())
            .finish_non_exhaustive()
    }
}

fn valid_prefix(p: &str) -> bool {
    !p.is_empty()
        && p.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

impl Callback {
    /// Takes the arguments as they are; nothing is validated until [`Callback::encode`].
    pub fn new<I, S>(prefix: &str, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: ToString,
    {
        Self {
            prefix: prefix.to_owned(),
            args: args.into_iter().map(|a| a.to_string()).collect(),
        }
    }

    /// The wire form `prefix:arg1:arg2`. Fails when the prefix is not `[a-z0-9_-]+`, an argument
    /// contains `:`, or the result is over 64 bytes.
    pub fn encode(&self) -> Result<String, CallbackError> {
        if !valid_prefix(&self.prefix) {
            return Err(CallbackError::BadPrefix);
        }
        if self.args.iter().any(|a| a.contains(':')) {
            return Err(CallbackError::ColonInArgument);
        }
        let mut out = self.prefix.clone();
        for a in &self.args {
            out.push(':');
            out.push_str(a);
        }
        if out.len() > MAX_CALLBACK_DATA_BYTES {
            return Err(CallbackError::TooLong { len: out.len() });
        }
        Ok(out)
    }

    /// Parses data received from Telegram. Empty arguments are kept (`x::y` has two); only the
    /// length and the prefix are checked.
    pub fn decode(data: &str) -> Result<Self, CallbackError> {
        if data.len() > MAX_CALLBACK_DATA_BYTES {
            return Err(CallbackError::TooLong { len: data.len() });
        }
        let mut parts = data.split(':');
        let prefix = parts.next().unwrap_or_default();
        if !valid_prefix(prefix) {
            return Err(CallbackError::BadPrefix);
        }
        Ok(Self {
            prefix: prefix.to_owned(),
            args: parts.map(str::to_owned).collect(),
        })
    }

    /// The `i`-th argument (0-based, the prefix excluded).
    pub fn arg(&self, i: usize) -> Option<&str> {
        self.args.get(i).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let c = Callback::new("buy", ["plan", "12"]);
        let s = c.encode().unwrap();
        assert_eq!(s, "buy:plan:12");
        assert_eq!(Callback::decode(&s).unwrap(), c);
        assert_eq!(Callback::decode("menu").unwrap().args.len(), 0);
        assert_eq!(c.arg(1), Some("12"));
        assert_eq!(c.arg(2), None);
    }

    #[test]
    fn empty_args_are_preserved() {
        let c = Callback::decode("x::y").unwrap();
        assert_eq!(c.args, ["", "y"]);
        assert_eq!(c.encode().unwrap(), "x::y");
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(
            Callback::new("Bad", ["1"]).encode(),
            Err(CallbackError::BadPrefix)
        );
        assert_eq!(
            Callback::new("", ["1"]).encode(),
            Err(CallbackError::BadPrefix)
        );
        assert_eq!(
            Callback::new("a", ["x:y"]).encode(),
            Err(CallbackError::ColonInArgument)
        );
        assert_eq!(Callback::decode(":x"), Err(CallbackError::BadPrefix));
        assert!(matches!(
            Callback::new("a", ["x".repeat(63)]).encode(),
            Err(CallbackError::TooLong { len: 65 })
        ));
        assert!(Callback::decode(&"a".repeat(65)).is_err());
    }

    #[test]
    fn exactly_64_bytes_is_fine() {
        let c = Callback::new("a", ["x".repeat(62)]);
        assert_eq!(c.encode().unwrap().len(), 64);
    }
}
