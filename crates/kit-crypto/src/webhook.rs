//! Signed webhooks: one scheme for every module that sends or receives them.
//!
//! The sender puts the decimal Unix seconds in [`TIMESTAMP_HEADER`] and
//! `v1=<hex HMAC-SHA256(secret, "<timestamp>.<body>")>` in [`SIGNATURE_HEADER`]. The receiver
//! accepts only the canonical timestamp spelling, refuses one more than [`MAX_SKEW_SECS`] from its
//! own clock, and compares the signature in constant time. Pure functions, no I/O or clock: the
//! caller passes `now`.
//!
//! An empty secret (an unset setting) protects nothing, since anyone can compute its HMAC: `verify`
//! refuses every request with it and `sign` returns no signature.
//!
//! [`standard`] is the Standard Webhooks format (standardwebhooks.com) for apps whose receivers
//! already expect it.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

/// Header carrying the timestamp (decimal Unix seconds).
pub const TIMESTAMP_HEADER: &str = "X-Timestamp";
/// Header carrying the signature.
pub const SIGNATURE_HEADER: &str = "X-Signature";
/// Prefix of the signature value: a version tag, so the scheme can change later.
pub const SIGNATURE_PREFIX: &str = "v1=";
/// How far a timestamp may be from the receiver's clock, either way.
pub const MAX_SKEW_SECS: i64 = 300;

/// Why a signed request is refused. Receivers should answer all three the same way (401) and
/// keep the reason for their own logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyError {
    /// The timestamp is missing or not in the canonical spelling.
    BadTimestamp,
    /// The timestamp is outside the window.
    Stale,
    /// The signature is missing, malformed or does not match.
    BadSignature,
}

impl core::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::BadTimestamp => "bad webhook timestamp",
            Self::Stale => "stale webhook timestamp",
            Self::BadSignature => "bad webhook signature",
        })
    }
}

impl std::error::Error for VerifyError {}

/// Length of an HMAC-SHA256. A signature of another length is refused before it is decoded.
const MAC_LEN: usize = 32;

fn within_window(timestamp: i64, now: i64) -> Result<(), VerifyError> {
    if timestamp.abs_diff(now) > MAX_SKEW_SECS.unsigned_abs() {
        return Err(VerifyError::Stale);
    }
    Ok(())
}

fn mac(secret: &[u8], timestamp: i64, body: &[u8]) -> Hmac<Sha256> {
    // HMAC (RFC 2104) takes a key of any length; `new_from_slice` cannot fail for it.
    #[allow(clippy::expect_used, reason = "HMAC takes a key of any length")]
    let mut m = Hmac::<Sha256>::new_from_slice(secret).expect("any key length");
    m.update(timestamp.to_string().as_bytes());
    m.update(b".");
    m.update(body);
    m
}

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 15)]));
    }
    s
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    s.as_bytes()
        .chunks(2)
        .map(|p| {
            let hi = char::from(p[0]).to_digit(16)?;
            let lo = char::from(p[1]).to_digit(16)?;
            u8::try_from(hi * 16 + lo).ok()
        })
        .collect()
}

/// The [`SIGNATURE_HEADER`] value for `body` sent at `timestamp` (Unix seconds). Empty when
/// `secret` is empty: no receiver accepts that, and nothing forgeable is sent.
#[must_use]
pub fn sign(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    if secret.is_empty() {
        return String::new();
    }
    format!(
        "{SIGNATURE_PREFIX}{}",
        to_hex(&mac(secret, timestamp, body).finalize().into_bytes())
    )
}

/// The one accepted spelling of a timestamp: plain decimal Unix seconds, ASCII digits only, no
/// sign, padding, whitespace or leading zeros, at most 11 digits. `str::parse` alone would also
/// take `+123` and `00123`: spellings of one instant that sign the same (the MAC covers the parsed
/// number) but differ as replay keys.
#[must_use]
pub fn parse_timestamp(t: &str) -> Option<i64> {
    let digits_only = !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    // 11 digits reach year 5138; anything longer is not a plausible clock.
    if !digits_only || t.len() > 11 || (t.len() > 1 && t.starts_with('0')) {
        return None;
    }
    t.parse().ok()
}

/// Checks a request received at `now` (Unix seconds), given its [`TIMESTAMP_HEADER`] and
/// [`SIGNATURE_HEADER`] values: the timestamp and its window first, then the signature in
/// constant time. With an empty `secret` every signature is [`VerifyError::BadSignature`].
///
/// A repeat of the same request inside the window is accepted again. A receiver that must not handle an
/// event twice remembers the event's id from the signed body. The signature text is no key for that:
/// its hex digits may be upper or lower case.
pub fn verify(
    secret: &[u8],
    timestamp_header: Option<&str>,
    signature_header: Option<&str>,
    body: &[u8],
    now: i64,
) -> Result<(), VerifyError> {
    let timestamp = timestamp_header
        .and_then(parse_timestamp)
        .ok_or(VerifyError::BadTimestamp)?;
    within_window(timestamp, now)?;
    let given = signature_header
        .map(str::trim)
        .and_then(|s| s.strip_prefix(SIGNATURE_PREFIX))
        .filter(|s| s.len() == 2 * MAC_LEN)
        .and_then(from_hex)
        .filter(|_| !secret.is_empty())
        .ok_or(VerifyError::BadSignature)?;
    // `verify_slice` compares in constant time and refuses a wrong length.
    mac(secret, timestamp, body)
        .verify_slice(&given)
        .map_err(|_| VerifyError::BadSignature)
}

fn body_mac(secret: &[u8], body: &[u8]) -> Hmac<Sha256> {
    // HMAC (RFC 2104) takes a key of any length; `new_from_slice` cannot fail for it.
    #[allow(clippy::expect_used, reason = "HMAC takes a key of any length")]
    let mut m = Hmac::<Sha256>::new_from_slice(secret).expect("any key length");
    m.update(body);
    m
}

/// The lower-case hex HMAC-SHA256 of `body` alone, as many services sign: for a receiver that expects just this. For
/// receivers of your own use [`sign`], whose signatures grow old. Empty when `secret` is empty.
#[must_use]
pub fn sign_body(secret: &[u8], body: &[u8]) -> String {
    if secret.is_empty() {
        return String::new();
    }
    to_hex(&body_mac(secret, body).finalize().into_bytes())
}

/// Checks a signature as [`sign_body`] makes it, in constant time; its digits may be upper or lower case. An empty
/// `secret` matches nothing.
///
/// There is no time in it, so a request that somebody saw is accepted again for ever: remember the id of the event.
#[must_use]
pub fn verify_body(secret: &[u8], signature: Option<&str>, body: &[u8]) -> bool {
    let given = signature
        .filter(|s| s.len() == 2 * MAC_LEN && !secret.is_empty())
        .and_then(from_hex);
    given.is_some_and(|given| body_mac(secret, body).verify_slice(&given).is_ok())
}

/// Standard Webhooks (standardwebhooks.com): `webhook-id`, `webhook-timestamp` and
/// `webhook-signature: v1,<base64 HMAC-SHA256(key, "<id>.<timestamp>.<body>")>`, several
/// space-separated signatures while secrets rotate. Same window and constant-time compare as
/// the `v1=hex` scheme; the timestamp must be in the same canonical spelling.
pub mod standard {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    use zeroize::Zeroizing;

    use super::{VerifyError, parse_timestamp, within_window};

    /// Header carrying the message id.
    pub const ID_HEADER: &str = "webhook-id";
    /// Header carrying the timestamp (decimal Unix seconds).
    pub const TIMESTAMP_HEADER: &str = "webhook-timestamp";
    /// Header carrying the signatures.
    pub const SIGNATURE_HEADER: &str = "webhook-signature";
    /// Prefix of a secret's text form.
    pub const SECRET_PREFIX: &str = "whsec_";
    /// At most this many entries of a signature header are looked at.
    pub const MAX_SIGNATURES: usize = 8;

    /// A signing key, wiped on drop and never printed.
    #[derive(Clone)]
    pub struct Secret(Zeroizing<Vec<u8>>);

    /// The secret's text is not `whsec_<base64>` (or bare base64) of at least one byte.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct InvalidSecret;

    impl core::fmt::Display for InvalidSecret {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("invalid webhook secret")
        }
    }

    impl std::error::Error for InvalidSecret {}

    impl core::fmt::Debug for Secret {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("Secret(..)")
        }
    }

    impl Secret {
        /// Parses `whsec_<base64>`; the prefix is optional, as in the reference libraries.
        pub fn parse(text: &str) -> Result<Self, InvalidSecret> {
            let b64 = text.strip_prefix(SECRET_PREFIX).unwrap_or(text);
            let key = Zeroizing::new(B64.decode(b64).map_err(|_| InvalidSecret)?);
            if key.is_empty() {
                return Err(InvalidSecret);
            }
            Ok(Self(key))
        }

        /// A secret from raw key bytes. An empty key is kept but useless: [`sign`] leaves it out and
        /// [`verify`] never matches it.
        #[must_use]
        pub fn from_bytes(key: &[u8]) -> Self {
            Self(Zeroizing::new(key.to_vec()))
        }

        /// The text form, `whsec_<base64>`, to hand to a receiver once.
        #[must_use]
        pub fn to_text(&self) -> Zeroizing<String> {
            // One buffer, large enough from the start: a growing one would leave copies behind.
            let size = SECRET_PREFIX.len() + self.0.len().div_ceil(3) * 4;
            let mut text = Zeroizing::new(String::with_capacity(size));
            text.push_str(SECRET_PREFIX);
            B64.encode_string(&*self.0, &mut text);
            text
        }

        fn mac(&self, id: &str, timestamp: i64, body: &[u8]) -> Hmac<Sha256> {
            // HMAC (RFC 2104) takes a key of any length; `new_from_slice` cannot fail for it.
            #[allow(clippy::expect_used, reason = "HMAC takes a key of any length")]
            let mut m = Hmac::<Sha256>::new_from_slice(&self.0).expect("any key length");
            m.update(id.as_bytes());
            m.update(b".");
            m.update(timestamp.to_string().as_bytes());
            m.update(b".");
            m.update(body);
            m
        }
    }

    /// The `webhook-signature` value: one `v1,<base64>` per secret, space-separated, in order.
    /// Empty secrets are left out; with no other secret the value is empty.
    #[must_use]
    pub fn sign(secrets: &[&Secret], id: &str, timestamp: i64, body: &[u8]) -> String {
        secrets
            .iter()
            .filter(|s| !s.0.is_empty())
            .map(|s| {
                format!(
                    "v1,{}",
                    B64.encode(s.mac(id, timestamp, body).finalize().into_bytes())
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Checks a request received at `now`: the timestamp and its window first, then accepts it
    /// when any `v1` signature (among the first [`MAX_SIGNATURES`]) matches any of `secrets`,
    /// compared in constant time. An empty secret matches nothing. Other versions (such as `v1a`)
    /// are skipped. A missing or empty id is `BadSignature`.
    ///
    /// A repeat of the same request inside the window is accepted again. A receiver that must not handle
    /// an event twice remembers the `webhook-id`, which is signed; the signature text is no key for that.
    pub fn verify(
        secrets: &[&Secret],
        id_header: Option<&str>,
        timestamp_header: Option<&str>,
        signature_header: Option<&str>,
        body: &[u8],
        now: i64,
    ) -> Result<(), VerifyError> {
        let timestamp = timestamp_header
            .and_then(parse_timestamp)
            .ok_or(VerifyError::BadTimestamp)?;
        within_window(timestamp, now)?;
        let id = id_header
            .filter(|i| !i.is_empty())
            .ok_or(VerifyError::BadSignature)?;
        let given: Vec<Vec<u8>> = signature_header
            .unwrap_or_default()
            .split_ascii_whitespace()
            .take(MAX_SIGNATURES)
            .filter_map(|e| e.strip_prefix("v1,"))
            .filter(|b| b.len() == super::MAC_LEN.div_ceil(3) * 4)
            .filter_map(|b| B64.decode(b).ok())
            .collect();
        if given.is_empty() {
            return Err(VerifyError::BadSignature);
        }
        let mut ok = false;
        for secret in secrets.iter().filter(|s| !s.0.is_empty()) {
            // Once per secret: hashing the body again for each signature would let a sender multiply
            // the work of a request it cannot sign.
            let mac = secret.mac(id, timestamp, body).finalize().into_bytes();
            for sig in &given {
                // Every pair is checked, so timing does not tell which one matched.
                ok |= crate::ct_eq(&mac, sig);
            }
        }
        if ok {
            Ok(())
        } else {
            Err(VerifyError::BadSignature)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const NOW: i64 = 1_800_000_000;

        fn spec_secret() -> Secret {
            Secret::parse("whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw").expect("valid")
        }

        #[test]
        fn matches_the_reference_vector() {
            // The Standard Webhooks reference vector, also recomputed with Python's `hmac`.
            let s = spec_secret();
            let body = br#"{"test": 2432232314}"#;
            let sig = sign(&[&s], "msg_p5jXN8AQM9LWM0D4loKWxJek", 1_614_265_330, body);
            assert_eq!(sig, "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=");
            assert_eq!(
                verify(
                    &[&s],
                    Some("msg_p5jXN8AQM9LWM0D4loKWxJek"),
                    Some("1614265330"),
                    Some(&sig),
                    body,
                    1_614_265_330 + 299
                ),
                Ok(())
            );
        }

        #[test]
        fn rotation_signs_with_every_secret_and_accepts_any() {
            let old = spec_secret();
            let new = Secret::parse("c2Vjb25kLWtleS0wMTIzNDU2Nzg5").expect("bare base64");
            let both = sign(&[&old, &new], "msg_1", NOW, b"{}");
            // Python's `hmac` for each key.
            assert_eq!(
                both,
                "v1,0I45uTTHPN6CNk2+t5OQj8lp5e/6GGLRKHA62O+djPE= \
                 v1,oS0NoockXKfSibxOY7152IHrIk5azd7YD8FfoCF2Q9s="
            );
            let ts = NOW.to_string();
            for secrets in [&[&old][..], &[&new][..], &[&new, &old][..]] {
                assert_eq!(
                    verify(secrets, Some("msg_1"), Some(&ts), Some(&both), b"{}", NOW),
                    Ok(())
                );
            }
            let other = Secret::from_bytes(b"not-a-signing-key");
            assert_eq!(
                verify(&[&other], Some("msg_1"), Some(&ts), Some(&both), b"{}", NOW),
                Err(VerifyError::BadSignature)
            );
            assert_eq!(new.to_text().as_str(), "whsec_c2Vjb25kLWtleS0wMTIzNDU2Nzg5");
        }

        #[test]
        fn tampering_window_and_junk_are_refused() {
            let s = spec_secret();
            let ts = NOW.to_string();
            let sig = sign(&[&s], "msg_1", NOW, b"body");
            let check = |id: Option<&str>, ts: Option<&str>, sig: Option<&str>, body: &[u8]| {
                verify(&[&s], id, ts, sig, body, NOW)
            };
            assert_eq!(
                check(Some("msg_1"), Some(&ts), Some(&sig), b"body2"),
                Err(VerifyError::BadSignature)
            );
            assert_eq!(
                check(Some("msg_2"), Some(&ts), Some(&sig), b"body"),
                Err(VerifyError::BadSignature)
            );
            assert_eq!(
                check(None, Some(&ts), Some(&sig), b"body"),
                Err(VerifyError::BadSignature)
            );
            assert_eq!(
                check(Some(""), Some(&ts), Some(&sig), b"body"),
                Err(VerifyError::BadSignature)
            );
            assert_eq!(
                check(Some("msg_1"), Some(&format!("0{ts}")), Some(&sig), b"body"),
                Err(VerifyError::BadTimestamp)
            );
            let late = (NOW - 301).to_string();
            let late_sig = sign(&[&s], "msg_1", NOW - 301, b"body");
            assert_eq!(
                check(Some("msg_1"), Some(&late), Some(&late_sig), b"body"),
                Err(VerifyError::Stale)
            );
            let v1a = sig.replacen("v1,", "v1a,", 1);
            for junk in ["", "v1,", "v1,!!", "v2,abcd", &sig[3..], v1a.as_str()] {
                assert_eq!(
                    check(Some("msg_1"), Some(&ts), Some(junk), b"body"),
                    Err(VerifyError::BadSignature),
                    "{junk:?}"
                );
            }
            // A good signature after the first MAX_SIGNATURES entries is not looked at.
            let padded = format!("{} {sig}", ["v1,AAAA"; MAX_SIGNATURES].join(" "));
            assert_eq!(
                check(Some("msg_1"), Some(&ts), Some(&padded), b"body"),
                Err(VerifyError::BadSignature)
            );
            assert_eq!(
                check(
                    Some("msg_1"),
                    Some(&ts),
                    Some(&format!("v1,AAAA {sig}")),
                    b"body"
                ),
                Ok(())
            );
        }

        #[test]
        fn an_empty_secret_neither_signs_nor_verifies() {
            let (empty, good) = (Secret::from_bytes(b""), spec_secret());
            assert_eq!(sign(&[&empty], "msg_1", NOW, b"{}"), "");
            assert_eq!(
                sign(&[&empty, &good], "msg_1", NOW, b"{}"),
                sign(&[&good], "msg_1", NOW, b"{}")
            );
            let forged = format!(
                "v1,{}",
                B64.encode(empty.mac("msg_1", NOW, b"{}").finalize().into_bytes())
            );
            let ts = NOW.to_string();
            for secrets in [&[&empty][..], &[&good, &empty][..]] {
                assert_eq!(
                    verify(secrets, Some("msg_1"), Some(&ts), Some(&forged), b"{}", NOW),
                    Err(VerifyError::BadSignature)
                );
            }
        }

        #[test]
        fn secrets_parse_strictly_and_never_print() {
            assert_eq!(Secret::parse("whsec_").map(|_| ()), Err(InvalidSecret));
            assert_eq!(
                Secret::parse("whsec_not base64!").map(|_| ()),
                Err(InvalidSecret)
            );
            assert_eq!(format!("{:?}", spec_secret()), "Secret(..)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"0123456789abcdef-secret";
    const NOW: i64 = 1_800_000_000;

    #[test]
    fn known_answers_from_an_independent_hmac() {
        // Computed with Python's `hmac` module, not with this crate.
        assert_eq!(
            sign(SECRET, NOW, b"{\"a\":1}"),
            "v1=a95fb1cc54a8da42527df108b59e48635de2e4b67017c98aa3ced6c359aba57a"
        );
        assert_eq!(
            sign(b"k", 0, b""),
            "v1=6b4a4b8b3c40f1e8f53a3d36682e5f99f7ad2ac1df1c93dfe336f329167641e7"
        );
    }

    #[test]
    fn a_signature_of_the_body_alone() {
        // Computed with Python's `hmac` module, not with this crate.
        let known = "f1de0b1f536cd482111880e061b09812d21bc2ba2051cee7add407db82395ae9";
        let body = b"{\"a\":1}";
        assert_eq!(sign_body(SECRET, body), known);
        assert!(verify_body(SECRET, Some(known), body));
        assert!(verify_body(SECRET, Some(&known.to_uppercase()), body));
        assert!(!verify_body(SECRET, Some(known), b"{}"));
        assert!(!verify_body(b"other", Some(known), body));
        for wrong in [None, Some(""), Some(&known[..62]), Some(&*"g".repeat(64))] {
            assert!(!verify_body(SECRET, wrong, body), "{wrong:?}");
        }
        assert_eq!(sign_body(b"", body), "");
        let of_nobody = to_hex(&body_mac(b"", body).finalize().into_bytes());
        assert!(!verify_body(b"", Some(&of_nobody), body));
    }

    #[test]
    fn a_signature_verifies_and_upper_case_hex_is_accepted() {
        let sig = sign(SECRET, NOW, b"{\"a\":1}");
        let ts = NOW.to_string();
        assert_eq!(
            verify(SECRET, Some(&ts), Some(&sig), b"{\"a\":1}", NOW),
            Ok(())
        );
        let upper = format!("v1={}", sig[3..].to_ascii_uppercase());
        assert_eq!(
            verify(SECRET, Some(&ts), Some(&upper), b"{\"a\":1}", NOW),
            Ok(())
        );
    }

    #[test]
    fn only_the_canonical_timestamp_spelling_is_accepted() {
        let sig = sign(SECRET, NOW, b"body");
        let check = |ts: &str| verify(SECRET, Some(ts), Some(&sig), b"body", NOW);
        assert_eq!(check(&NOW.to_string()), Ok(()));
        for alt in [
            format!("+{NOW}"),
            format!("0{NOW}"),
            format!(" {NOW}"),
            format!("{NOW} "),
            format!("{NOW}.0"),
            format!("{NOW}e0"),
            "１８００００００００".to_owned(),
            "-1".to_owned(),
            String::new(),
            "123456789012".to_owned(),
        ] {
            assert_eq!(check(&alt), Err(VerifyError::BadTimestamp), "{alt:?}");
        }
        assert_eq!(parse_timestamp("0"), Some(0));
    }

    #[test]
    fn tampering_is_refused() {
        let sig = sign(SECRET, NOW, b"body");
        let ts = NOW.to_string();
        let check = |secret: &[u8], ts: &str, sig: &str, body: &[u8]| {
            verify(secret, Some(ts), Some(sig), body, NOW)
        };
        assert_eq!(
            check(SECRET, &ts, &sig, b"body2"),
            Err(VerifyError::BadSignature)
        );
        assert_eq!(
            check(b"another-secret-value", &ts, &sig, b"body"),
            Err(VerifyError::BadSignature)
        );
        assert_eq!(
            check(SECRET, &(NOW + 1).to_string(), &sig, b"body"),
            Err(VerifyError::BadSignature)
        );
        let short = &sig[..sig.len() - 2];
        for junk in ["", "v1=", "v1=zz", "v2=abcd", &sig[3..], "v1=abc", short] {
            assert_eq!(
                check(SECRET, &ts, junk, b"body"),
                Err(VerifyError::BadSignature),
                "{junk:?}"
            );
        }
        assert_eq!(
            verify(SECRET, Some(&ts), None, b"body", NOW),
            Err(VerifyError::BadSignature)
        );
    }

    #[test]
    fn an_empty_secret_neither_signs_nor_verifies() {
        assert_eq!(sign(b"", NOW, b"body"), "");
        let forged = format!(
            "{SIGNATURE_PREFIX}{}",
            to_hex(&mac(b"", NOW, b"body").finalize().into_bytes())
        );
        let ts = NOW.to_string();
        for sig in [forged.as_str(), ""] {
            assert_eq!(
                verify(b"", Some(&ts), Some(sig), b"body", NOW),
                Err(VerifyError::BadSignature)
            );
        }
    }

    #[test]
    fn the_window_is_five_minutes_either_way() {
        let check = |ts: i64| {
            let sig = sign(SECRET, ts, b"x");
            verify(SECRET, Some(&ts.to_string()), Some(&sig), b"x", NOW)
        };
        assert_eq!(check(NOW - 300), Ok(()));
        assert_eq!(check(NOW + 300), Ok(()));
        assert_eq!(check(NOW - 301), Err(VerifyError::Stale));
        assert_eq!(check(NOW + 301), Err(VerifyError::Stale));
        assert_eq!(
            verify(SECRET, None, Some("v1=00"), b"x", NOW),
            Err(VerifyError::BadTimestamp)
        );
        assert_eq!(
            verify(
                SECRET,
                Some(&i64::MIN.to_string()),
                Some("v1=00"),
                b"x",
                NOW
            ),
            Err(VerifyError::BadTimestamp)
        );
        // Well-formed but far off: stale, checked before the signature.
        assert_eq!(
            verify(SECRET, Some("1"), Some("v1=00"), b"x", NOW),
            Err(VerifyError::Stale)
        );
    }
}
