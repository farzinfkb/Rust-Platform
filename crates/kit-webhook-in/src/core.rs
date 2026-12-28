//! How a service shows that a request is its own. No I/O and no clock.

use std::fmt;

use http::HeaderMap;
use kit_crypto::webhook::{self, standard};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// The secrets that count now: one, or two while it changes. Never printed.
///
/// An empty secret matches nothing, since anybody could sign with it.
#[derive(Clone, Default)]
pub struct Secrets(Vec<Zeroizing<Vec<u8>>>);

impl Secrets {
    /// From the bytes of each. For most services these are the characters of the text they show.
    pub fn new<S: AsRef<[u8]>>(secrets: impl IntoIterator<Item = S>) -> Self {
        let each = secrets.into_iter();
        Self(
            each.map(|one| Zeroizing::new(one.as_ref().to_vec()))
                .collect(),
        )
    }

    /// Tries every one, so the time does not tell which of them matched.
    fn any(&self, matches: impl Fn(&[u8]) -> bool) -> bool {
        self.0
            .iter()
            .fold(false, |found, secret| found | matches(secret))
    }
}

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secrets({})", self.0.len())
    }
}

/// The SHA-256 of the secret texts that count now. Never printed: a text that a person made up can be guessed from it.
#[derive(Clone, Default)]
pub struct TokenHashes(Vec<[u8; 32]>);

impl TokenHashes {
    /// From each hash, as the application keeps it.
    pub fn new(hashes: impl IntoIterator<Item = [u8; 32]>) -> Self {
        Self(hashes.into_iter().collect())
    }
}

impl fmt::Debug for TokenHashes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TokenHashes({})", self.0.len())
    }
}

/// The way a service signs its requests.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Verify {
    /// A header has the hex HMAC-SHA256 of the body, in most services after a prefix such as `sha256=`.
    ///
    /// There is no time in it, so whoever has seen a request can send it again. The id of the event stops that for as long
    /// as it is remembered: [`KEEP_DAYS`](crate::KEEP_DAYS). It still counts among the genuine requests of the subject, and may
    /// use up their [limit](crate::Limits::genuine).
    BodyHmac {
        /// The header, in lower case.
        header: &'static str,
        /// What stands before the digits; empty for none.
        prefix: &'static str,
        /// The secrets that count.
        secrets: Secrets,
    },
    /// The signature with a time of [`kit_crypto::webhook`]: `v1=<hex>` over `<seconds>.<body>`.
    Timestamped {
        /// The header with the time, in lower case.
        timestamp: &'static str,
        /// The header with the signature, in lower case.
        signature: &'static str,
        /// The secrets that count.
        secrets: Secrets,
    },
    /// Standard Webhooks, with its own headers.
    Standard(
        /// The secrets that count.
        Vec<standard::Secret>,
    ),
    /// A header has a secret text itself, and the application keeps its SHA-256.
    Token {
        /// The header, in lower case.
        header: &'static str,
        /// The hashes of the texts that count.
        sha256: TokenHashes,
    },
}

impl Verify {
    /// Whether the service sent this body with these headers. `now` is the time in Unix seconds; only signatures with a time
    /// look at it.
    #[must_use]
    pub fn matches(&self, headers: &HeaderMap, body: &[u8], now: i64) -> bool {
        let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        match self {
            Self::BodyHmac {
                header,
                prefix,
                secrets,
            } => {
                let given = text(header).and_then(|value| value.trim().strip_prefix(prefix));
                secrets.any(|secret| webhook::verify_body(secret, given, body))
            }
            Self::Timestamped {
                timestamp,
                signature,
                secrets,
            } => {
                let (time, given) = (text(timestamp), text(signature));
                secrets.any(|secret| webhook::verify(secret, time, given, body, now).is_ok())
            }
            Self::Standard(secrets) => {
                let secrets: Vec<&standard::Secret> = secrets.iter().collect();
                let [id, time, given] = [
                    standard::ID_HEADER,
                    standard::TIMESTAMP_HEADER,
                    standard::SIGNATURE_HEADER,
                ]
                .map(text);
                standard::verify(&secrets, id, time, given, body, now).is_ok()
            }
            Self::Token { header, sha256 } => {
                let given = headers.get(*header).map(http::HeaderValue::as_bytes);
                let Some(given) = given.filter(|given| !given.is_empty()) else {
                    return false;
                };
                let given = token_hash(given);
                sha256
                    .0
                    .iter()
                    .fold(false, |found, one| found | kit_crypto::ct_eq(one, &given))
            }
        }
    }
}

/// What to keep of a secret text for [`Verify::Token`].
#[must_use]
pub fn token_hash(token: &[u8]) -> [u8; 32] {
    Sha256::digest(token).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;
    const BODY: &[u8] = b"{\"a\": 1}\n";

    fn headers<const N: usize>(all: [(&'static str, String); N]) -> HeaderMap {
        let all = all.into_iter();
        all.map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
            .collect()
    }

    fn body_hmac(prefix: &'static str, secrets: &[&str]) -> Verify {
        Verify::BodyHmac {
            header: "x-hub-signature-256",
            prefix,
            secrets: Secrets::new(secrets),
        }
    }

    #[test]
    fn an_hmac_covers_every_byte_of_the_body() {
        let signature = webhook::sign_body(b"new", BODY);
        for prefix in ["", "sha256="] {
            let sent = headers([("x-hub-signature-256", format!("{prefix}{signature}"))]);
            let verify = body_hmac(prefix, &["old", "new"]);
            assert!(verify.matches(&sent, BODY, NOW));
            assert!(!verify.matches(&sent, BODY.trim_ascii_end(), NOW));
            assert!(!verify.matches(&HeaderMap::new(), BODY, NOW));
            assert!(!body_hmac(prefix, &["old"]).matches(&sent, BODY, NOW));
            assert!(!body_hmac(prefix, &[]).matches(&sent, BODY, NOW));
            assert!(!body_hmac("v0=", &["new"]).matches(&sent, BODY, NOW));
        }
    }

    #[test]
    fn a_signature_with_a_time_grows_old() {
        let verify = Verify::Timestamped {
            timestamp: "x-timestamp",
            signature: "x-signature",
            secrets: Secrets::new(["key"]),
        };
        let sent = headers([
            ("x-timestamp", NOW.to_string()),
            ("x-signature", webhook::sign(b"key", NOW, BODY)),
        ]);
        assert!(verify.matches(&sent, BODY, NOW + 299));
        assert!(!verify.matches(&sent, BODY, NOW + 301));
        assert!(!verify.matches(&sent, b"", NOW));

        let [old, new] = [[1, 2], [3, 4]].map(|key| standard::Secret::from_bytes(&key));
        let sent = headers([
            ("webhook-id", "evt_1".to_owned()),
            ("webhook-timestamp", NOW.to_string()),
            (
                "webhook-signature",
                standard::sign(&[&new], "evt_1", NOW, BODY),
            ),
        ]);
        assert!(Verify::Standard(vec![old.clone(), new]).matches(&sent, BODY, NOW));
        assert!(!Verify::Standard(vec![old]).matches(&sent, BODY, NOW));
    }

    #[test]
    fn a_token_is_compared_by_its_hash() {
        let verify = |tokens: &[&str]| Verify::Token {
            header: "x-secret-token",
            sha256: TokenHashes::new(tokens.iter().map(|one| token_hash(one.as_bytes()))),
        };
        let sent = headers([("x-secret-token", "s3cret".to_owned())]);
        assert!(verify(&["other", "s3cret"]).matches(&sent, BODY, NOW));
        assert!(!verify(&["other"]).matches(&sent, BODY, NOW));
        assert!(!verify(&["s3cret"]).matches(&HeaderMap::new(), BODY, NOW));
        let empty = headers([("x-secret-token", String::new())]);
        assert!(!verify(&[""]).matches(&empty, BODY, NOW), "of an unset one");
    }

    #[test]
    fn nothing_shows_a_secret() {
        let shown = format!("{:?}", body_hmac("", &["hush", "quiet"]));
        assert!(shown.contains("Secrets(2)"), "{shown}");
        // As text or as bytes.
        assert!(!shown.contains("hush") && !shown.contains("104"), "{shown}");
        let token = Verify::Token {
            header: "x",
            sha256: TokenHashes::new([[77; 32]]),
        };
        let shown = format!("{token:?}");
        assert!(
            shown.contains("TokenHashes(1)") && !shown.contains("77"),
            "{shown}"
        );
        let nobody = headers([("x-hub-signature-256", webhook::sign_body(b"", BODY))]);
        assert!(!body_hmac("", &[""]).matches(&nobody, BODY, NOW));
    }
}
