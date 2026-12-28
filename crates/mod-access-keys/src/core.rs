//! The form of a token and what may stand in the log, without I/O.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Most bytes that the arguments of a call take in the log.
pub const ARGS_MAX_BYTES: usize = 4096;
/// Digits after the application's prefix, which a list of keys shows.
const ID_DIGITS: usize = 8;
/// 32 random bytes in base64url.
const SECRET_CHARS: usize = 43;
const MAX_DEPTH: usize = 6;
const MAX_ITEMS: usize = 50;
const REDACTED: &str = "[redacted]";
/// Parts of a name whose value is a secret, compared without case and separators.
const SECRET_NAMES: &[&str] = &[
    "secret",
    "token",
    "password",
    "passwd",
    "apikey",
    "authorization",
    "authorisation",
    "cookie",
    "hash",
    "encrypted",
    "credential",
];

/// Tokens of one application: `<prefix>_<8 hexadecimal digits>_<43 characters>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyFormat(&'static str);

impl KeyFormat {
    /// Tokens that start with `prefix`, 2 to 10 lower-case letters and digits. Another application must not use the
    /// same one: scanners of leaked secrets go by it. `None` for anything else, and for `pat`, the prefix of the
    /// tokens of staff.
    #[must_use]
    pub fn new(prefix: &'static str) -> Option<Self> {
        let fits = (2..=10).contains(&prefix.len())
            && prefix != "pat"
            && prefix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        fits.then_some(Self(prefix))
    }

    /// The part before the first `_`.
    #[must_use]
    pub const fn prefix(self) -> &'static str {
        self.0
    }

    /// Whether `token` claims to be one of these, whole or not.
    #[must_use]
    pub fn claims(self, token: &str) -> bool {
        self.rest(token).is_some()
    }

    fn rest(self, token: &str) -> Option<&str> {
        token.strip_prefix(self.0)?.strip_prefix('_')
    }

    /// The token from its two parts.
    #[cfg(any(feature = "db", test))]
    pub(crate) fn join(self, id: &str, secret: &str) -> String {
        // Full size from the start: a string that grows leaves copies behind.
        let mut token = String::with_capacity(self.0.len() + ID_DIGITS + SECRET_CHARS + 2);
        for part in [self.0, "_", id, "_", secret] {
            token.push_str(part);
        }
        token
    }

    /// The hash under which a token is stored, if it has the right form.
    #[must_use]
    pub fn hash(self, token: &str) -> Option<[u8; 32]> {
        let (id, secret) = self.rest(token)?.split_at_checked(ID_DIGITS)?;
        let secret = secret.strip_prefix('_')?;
        let whole = is_id(id)
            && secret.len() == SECRET_CHARS
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        whole.then(|| Sha256::digest(token.as_bytes()).into())
    }

    /// Whether a text has a token in it, or enough of one to look like it.
    fn occurs_in(self, text: &str) -> bool {
        text.match_indices(self.0).any(|(at, _)| {
            self.rest(&text[at..])
                .and_then(|rest| rest.split_at_checked(ID_DIGITS))
                .is_some_and(|(id, secret)| is_id(id) && secret.starts_with('_'))
        })
    }

    /// What the log keeps of the arguments of a call: no values under names such as `password`, no text with a token
    /// in it, nothing below six levels, 50 items of a list, and [`ARGS_MAX_BYTES`] in all. Personal data stays.
    #[must_use]
    pub fn redact(self, args: &Value) -> Value {
        let clean = self.clean(args, 0);
        let bytes = clean.to_string().len();
        if bytes > ARGS_MAX_BYTES {
            return json!({"truncated": true, "bytes": bytes});
        }
        clean
    }

    fn clean(self, value: &Value, depth: usize) -> Value {
        if depth > MAX_DEPTH {
            return Value::from("[deep]");
        }
        match value {
            Value::String(text) => Value::String(self.text(text)),
            Value::Array(items) => items
                .iter()
                .take(MAX_ITEMS)
                .map(|item| self.clean(item, depth + 1))
                .collect(),
            Value::Object(fields) => {
                let field = |(name, value): (&String, &Value)| {
                    let kept = if names_secret(name) {
                        Value::from(REDACTED)
                    } else {
                        self.clean(value, depth + 1)
                    };
                    (self.text(name), kept)
                };
                Value::Object(fields.iter().map(field).collect::<Map<_, _>>())
            }
            other => other.clone(),
        }
    }

    /// Without NUL, which the database does not take.
    fn text(self, text: &str) -> String {
        if self.occurs_in(text) {
            REDACTED.to_owned()
        } else {
            text.replace('\0', "")
        }
    }
}

/// Whether a text is the part of a token that lists show.
pub(crate) fn is_id(text: &str) -> bool {
    text.len() == ID_DIGITS
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn names_secret(name: &str) -> bool {
    let plain: String = name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    SECRET_NAMES.iter().any(|secret| plain.contains(secret))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0a1b2c3d";

    fn format() -> KeyFormat {
        KeyFormat::new("acme").expect("a prefix")
    }

    fn token() -> String {
        format().join(ID, &"A-_9".repeat(11)[..SECRET_CHARS])
    }

    #[test]
    fn a_prefix_is_short_and_plain() {
        for bad in [
            "",
            "a",
            "Acme",
            "ac_me",
            "ac-me",
            "elevenchars",
            "pat",
            "é9",
        ] {
            assert_eq!(KeyFormat::new(bad), None, "{bad}");
        }
        assert_eq!(format().prefix(), "acme");
    }

    #[test]
    fn only_a_whole_token_has_a_hash() {
        let token = token();
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        assert_eq!(format().hash(&token), Some(digest));
        for bad in [
            String::new(),
            "acme_".to_owned(),
            format!("{token}A"),
            token[..token.len() - 1].to_owned(),
            token.replace("acme_", "acmf_"),
            token.replace(ID, "0A1B2C3D"),
            token.replace(ID, "0a1b2c3g"),
            token.replacen("3d_", "3d-", 1),
            token.replace('9', "+"),
            token.replacen("3d_A-", "3d_é", 1),
            "acme_0a1b2cé_".to_owned(),
        ] {
            assert_eq!(format().hash(&bad), None, "{bad}");
        }
        assert!(format().claims("acme_") && !format().claims("acme") && !format().claims("pat_x"));
    }

    #[test]
    fn secrets_do_not_reach_the_log() {
        let token = token();
        let args = json!({
            "name": "Sara",
            "apiKey": "k",
            "api-key": "k",
            "Access_Token": {"value": 1},
            "passwordHash": null,
            "note": format!("use {token} for it"),
            "cut": format!("x{}", &token[..20]),
            token.as_str(): 1,
            "nul": "a\0b",
            "keyboard": "acme_none",
        });
        let kept = format().redact(&args);
        assert_eq!(
            kept,
            json!({
                "name": "Sara",
                "apiKey": REDACTED,
                "api-key": REDACTED,
                "Access_Token": REDACTED,
                "passwordHash": REDACTED,
                "note": REDACTED,
                "cut": REDACTED,
                REDACTED: 1,
                "nul": "ab",
                "keyboard": "acme_none",
            })
        );
    }

    #[test]
    fn long_and_deep_arguments_are_cut() {
        let mut deep = json!("bottom");
        for _ in 0..10 {
            deep = json!([deep]);
        }
        assert_eq!(
            format().redact(&deep).to_string(),
            r#"[[[[[[["[deep]"]]]]]]]"#
        );
        let many = json!(vec![1; 80]);
        assert_eq!(format().redact(&many).as_array().map(Vec::len), Some(50));

        let fits = json!("x".repeat(ARGS_MAX_BYTES - 2));
        assert_eq!(format().redact(&fits), fits);
        let over = json!("x".repeat(ARGS_MAX_BYTES - 1));
        assert_eq!(
            format().redact(&over),
            json!({"truncated": true, "bytes": ARGS_MAX_BYTES + 1})
        );
    }
}
