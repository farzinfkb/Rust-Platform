//! Tokens, hashes, sealing and TOTP.

use std::fmt::Write as _;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::{
    ChaCha20Poly1305,
    aead::{Aead, KeyInit},
};
use hmac::{Hmac, Mac};
use kit_db::Uuid;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

#[allow(
    clippy::expect_used,
    reason = "no secret can be made without OS randomness"
)]
pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("OS randomness");
    b
}

/// A random URL-safe token (256 bits).
pub(crate) fn new_token() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes::<32>())
}

/// Lower-case hex of the first 16 bytes of [`keyed_hash`]: a stable name for a value that must not
/// be stored itself (rate-limit keys).
pub(crate) fn keyed_tag(key: &[u8], parts: &[&[u8]]) -> String {
    let mut tag = String::with_capacity(32);
    for b in keyed_hash(key, parts).iter().take(16) {
        // Writing to a String cannot fail.
        let _ = write!(tag, "{b:02x}");
    }
    tag
}

pub(crate) fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

/// HMAC-SHA256 with the server key (used for OTP codes, so a database leak alone reveals nothing).
#[allow(clippy::expect_used, reason = "HMAC takes a key of any length")]
pub(crate) fn keyed_hash(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("any key length");
    for p in parts {
        mac.update(&(p.len() as u64).to_be_bytes());
        mac.update(p);
    }
    mac.finalize().into_bytes().to_vec()
}

pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// A uniformly random numeric code of `len` digits.
pub(crate) fn numeric_code(len: usize) -> String {
    let mut out = String::with_capacity(len);
    while out.len() < len {
        let b = random_bytes::<1>()[0];
        if b < 250 {
            out.push(char::from(b'0' + b % 10));
        }
    }
    out
}

/// Seals a secret the way versions before `kit-crypto` did (nonce || ciphertext, under the server key
/// itself): only to test that [`open_totp`] still reads such rows.
#[cfg(test)]
#[allow(clippy::expect_used, reason = "fails only for messages of 256 GB")]
pub(crate) fn seal(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let cipher = ChaCha20Poly1305::new(key.into());
    let nonce = random_bytes::<12>();
    let mut out = nonce.to_vec();
    out.extend(cipher.encrypt((&nonce).into(), plain).expect("encrypt"));
    out
}

pub(crate) fn unseal(key: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    let (nonce, body) = sealed.split_first_chunk::<12>()?;
    let cipher = ChaCha20Poly1305::new(key.into());
    cipher.decrypt(nonce.into(), body).ok()
}

/// The key and associated data of a sealed PKCE verifier; the data names the row.
fn verifier_context(server_key: &[u8; 32], login: Uuid) -> (kit_crypto::Key, Vec<u8>) {
    let key = kit_crypto::Key::from_bytes(*server_key).derive("auth.google.verifier.v1");
    let aad = [b"auth.google_logins.verifier:", login.as_bytes().as_slice()].concat();
    (key, aad)
}

/// Seals the PKCE verifier of the Google sign-in `login`.
pub(crate) fn seal_verifier(
    server_key: &[u8; 32],
    login: Uuid,
    verifier: &str,
) -> Result<Vec<u8>, kit_crypto::CryptoError> {
    let (key, aad) = verifier_context(server_key, login);
    kit_crypto::seal(&key, &aad, verifier.as_bytes())
}

/// Opens what [`seal_verifier`] made for the same sign-in.
pub(crate) fn open_verifier(server_key: &[u8; 32], login: Uuid, sealed: &[u8]) -> Option<String> {
    let (key, aad) = verifier_context(server_key, login);
    String::from_utf8(kit_crypto::open(&key, &aad, sealed).ok()?).ok()
}

/// First bytes of a TOTP secret sealed by [`seal_totp`]; older rows have none.
const TOTP_V2: &[u8] = b"v2:";

/// The key and associated data of a sealed TOTP secret. The data names the row, so a value copied
/// to another account does not open there.
fn totp_context(server_key: &[u8; 32], user: Uuid) -> (kit_crypto::Key, Vec<u8>) {
    let key = kit_crypto::Key::from_bytes(*server_key).derive("auth.totp.seal.v2");
    let aad = [b"auth.staff_credentials.totp:", user.as_bytes().as_slice()].concat();
    (key, aad)
}

/// Seals the TOTP secret of `user`.
pub(crate) fn seal_totp(
    server_key: &[u8; 32],
    user: Uuid,
    secret: &[u8],
) -> Result<Vec<u8>, kit_crypto::CryptoError> {
    let (key, aad) = totp_context(server_key, user);
    Ok([TOTP_V2, &kit_crypto::seal(&key, &aad, secret)?].concat())
}

/// The same for the authenticator of a member, under a key of its own.
fn member_totp_context(server_key: &[u8; 32], user: Uuid) -> (kit_crypto::Key, Vec<u8>) {
    let key = kit_crypto::Key::from_bytes(*server_key).derive("auth.member-totp.v1");
    let aad = [b"auth.member_totp.secret:", user.as_bytes().as_slice()].concat();
    (key, aad)
}

/// Seals the TOTP secret of the member `user`.
pub(crate) fn seal_member_totp(
    server_key: &[u8; 32],
    user: Uuid,
    secret: &[u8],
) -> Result<Vec<u8>, kit_crypto::CryptoError> {
    let (key, aad) = member_totp_context(server_key, user);
    kit_crypto::seal(&key, &aad, secret)
}

/// Opens what [`seal_member_totp`] made for the same member.
pub(crate) fn open_member_totp(
    server_key: &[u8; 32],
    user: Uuid,
    sealed: &[u8],
) -> Option<Vec<u8>> {
    let (key, aad) = member_totp_context(server_key, user);
    kit_crypto::open(&key, &aad, sealed).ok()
}

/// An opened TOTP secret.
pub(crate) struct TotpSecret {
    pub secret: Vec<u8>,
    /// Stored in the older form (raw server key, not bound to the account): seal it again.
    pub outdated: bool,
}

/// Opens the sealed TOTP secret of `user`, in the current or the older form.
pub(crate) fn open_totp(server_key: &[u8; 32], user: Uuid, sealed: &[u8]) -> Option<TotpSecret> {
    if let Some(v2) = sealed.strip_prefix(TOTP_V2) {
        let (key, aad) = totp_context(server_key, user);
        if let Ok(secret) = kit_crypto::open(&key, &aad, v2) {
            return Some(TotpSecret {
                secret,
                outdated: false,
            });
        }
        // An older value starts with a random nonce, which may happen to look like the marker.
    }
    unseal(server_key, sealed).map(|secret| TotpSecret {
        secret,
        outdated: true,
    })
}

/// RFC 6238 TOTP (SHA-1, 6 digits, 30 s) for time step `step`.
#[allow(clippy::expect_used, reason = "HMAC takes a key of any length")]
pub(crate) fn totp_at(secret: &[u8], step: u64) -> String {
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(secret).expect("any key length");
    mac.update(&step.to_be_bytes());
    let h = mac.finalize().into_bytes();
    let off = (h[19] & 0x0f) as usize;
    let bin = (u32::from(h[off] & 0x7f) << 24)
        | (u32::from(h[off + 1]) << 16)
        | (u32::from(h[off + 2]) << 8)
        | u32::from(h[off + 3]);
    format!("{:06}", bin % 1_000_000)
}

/// Checks a TOTP code at `unix` seconds with ±1 step drift; returns the matched step.
/// `last_step` prevents replay of an already used code.
pub(crate) fn totp_verify(secret: &[u8], code: &str, unix: u64, last_step: u64) -> Option<u64> {
    let now = unix / 30;
    [now.saturating_sub(1), now, now + 1]
        .into_iter()
        .filter(|s| *s > last_step)
        .find(|s| ct_eq(totp_at(secret, *s).as_bytes(), code.as_bytes()))
}

/// Base32 (RFC 4648, no padding) for otpauth URIs.
pub(crate) fn base32(data: &[u8]) -> String {
    const A: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for &b in data {
        buf = (buf << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            out.push(A[((buf >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        out.push(A[((buf << (5 - bits)) & 31) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_vector() {
        // RFC 6238 appendix B, SHA-1, T = 59 s -> 94287082 (8 digits) -> 287082 (6 digits).
        assert_eq!(totp_at(b"12345678901234567890", 59 / 30), "287082");
        let step = totp_verify(b"12345678901234567890", "287082", 59, 0).expect("valid");
        assert_eq!(
            totp_verify(b"12345678901234567890", "287082", 59, step),
            None,
            "replay"
        );
    }

    #[test]
    fn seal_roundtrip() {
        let k = random_bytes::<32>();
        let s = seal(&k, b"secret");
        assert_eq!(unseal(&k, &s).as_deref(), Some(&b"secret"[..]));
        assert_eq!(unseal(&random_bytes::<32>(), &s), None);
    }

    #[test]
    fn a_totp_secret_opens_only_for_its_account_and_old_values_still_open() {
        let k = random_bytes::<32>();
        let (a, b) = (kit_db::new_id(), kit_db::new_id());
        let sealed = seal_totp(&k, a, b"secret").expect("seal");
        let opened = open_totp(&k, a, &sealed).expect("open");
        assert_eq!(
            (&opened.secret[..], opened.outdated),
            (&b"secret"[..], false)
        );
        assert!(open_totp(&k, b, &sealed).is_none(), "copied to another row");
        assert!(open_totp(&random_bytes::<32>(), a, &sealed).is_none());
        // A value from before the marker existed.
        let opened = open_totp(&k, a, &seal(&k, b"old")).expect("open old");
        assert_eq!((&opened.secret[..], opened.outdated), (&b"old"[..], true));
    }

    #[test]
    fn a_member_secret_opens_only_for_its_account() {
        let k = random_bytes::<32>();
        let (a, b) = (kit_db::new_id(), kit_db::new_id());
        let sealed = seal_member_totp(&k, a, b"secret").expect("seal");
        assert_eq!(
            open_member_totp(&k, a, &sealed).as_deref(),
            Some(&b"secret"[..])
        );
        assert!(
            open_member_totp(&k, b, &sealed).is_none(),
            "copied to another row"
        );
        assert!(
            open_totp(&k, a, &sealed).is_none(),
            "copied to a staff account"
        );
    }

    #[test]
    fn base32_and_codes() {
        assert_eq!(base32(b"foobar"), "MZXW6YTBOI");
        let c = numeric_code(6);
        assert!(c.len() == 6 && c.chars().all(|c| c.is_ascii_digit()));
    }
}
