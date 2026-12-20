//! Tokens, hashes, sealing and TOTP.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::{
    ChaCha20Poly1305, Key, Nonce,
    aead::{Aead, KeyInit},
};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("OS randomness");
    b
}

/// A random URL-safe token (256 bits).
pub fn new_token() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes::<32>())
}

pub fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

/// HMAC-SHA256 with the server key (used for OTP codes, so a database leak alone reveals nothing).
pub fn keyed_hash(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("any key length");
    for p in parts {
        mac.update(&(p.len() as u64).to_be_bytes());
        mac.update(p);
    }
    mac.finalize().into_bytes().to_vec()
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// A uniformly random numeric code of `len` digits.
pub fn numeric_code(len: usize) -> String {
    let mut out = String::with_capacity(len);
    while out.len() < len {
        let b = random_bytes::<1>()[0];
        if b < 250 {
            out.push(char::from(b'0' + b % 10));
        }
    }
    out
}

/// Seals a secret with ChaCha20-Poly1305 (output: nonce || ciphertext).
pub fn seal(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let nonce = random_bytes::<12>();
    let mut out = nonce.to_vec();
    out.extend(
        cipher
            .encrypt(Nonce::from_slice(&nonce), plain)
            .expect("encrypt"),
    );
    out
}

pub fn unseal(key: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < 12 {
        return None;
    }
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    cipher
        .decrypt(Nonce::from_slice(&sealed[..12]), &sealed[12..])
        .ok()
}

/// RFC 6238 TOTP (SHA-1, 6 digits, 30 s) for time step `step`.
pub fn totp_at(secret: &[u8], step: u64) -> String {
    let mut mac = <Hmac<sha1::Sha1> as Mac>::new_from_slice(secret).expect("any key length");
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
pub fn totp_verify(secret: &[u8], code: &str, unix: u64, last_step: u64) -> Option<u64> {
    let now = unix / 30;
    [now.saturating_sub(1), now, now + 1]
        .into_iter()
        .filter(|s| *s > last_step)
        .find(|s| ct_eq(totp_at(secret, *s).as_bytes(), code.as_bytes()))
}

/// Base32 (RFC 4648, no padding) for otpauth URIs.
pub fn base32(data: &[u8]) -> String {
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
    fn base32_and_codes() {
        assert_eq!(base32(b"foobar"), "MZXW6YTBOI");
        let c = numeric_code(6);
        assert!(c.len() == 6 && c.chars().all(|c| c.is_ascii_digit()));
    }
}
