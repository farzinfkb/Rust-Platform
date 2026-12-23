//! Keys, sealing, derivation and MACs, one way for every module.
//!
//! * [`Key`]: 32 secret bytes, wiped on drop, never printed.
//! * [`Key::derive`]: a sub-key per purpose, HKDF-SHA256 (RFC 5869, no salt, the label as
//!   `info`). [`Key::derive_hmac`] is the older scheme, `HMAC-SHA256(key, label)`, kept so keys
//!   modules already derived that way stay the same.
//! * [`seal`] / [`open`]: ChaCha20-Poly1305 (RFC 8439) with a random 96-bit nonce; the output is
//!   `nonce || ciphertext || tag`, the format the platform's modules already store, so existing
//!   blobs open unchanged. `aad` binds a blob to its row (a copy elsewhere does not open).
//!   Random nonces are safe up to about 2^32 seals per key: derive one key per purpose.
//! * [`mac`]: HMAC-SHA256; [`ct_eq`]: constant-time equality for MACs and tokens.
//! * [`webhook`]: signing and verifying webhooks (`X-Timestamp`, `X-Signature: v1=<hex>`).
//!
//! Builds for wasm32 with `--no-default-features` (no OS randomness, so no [`seal`]).

use chacha20poly1305::{
    ChaCha20Poly1305,
    aead::{Aead, AeadInOut, KeyInit, Payload},
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop};

pub mod webhook;
/// Bytes of a key.
pub const KEY_LEN: usize = 32;
/// Bytes of the nonce at the start of a sealed blob.
pub const NONCE_LEN: usize = 12;
/// Bytes of the authentication tag at the end of a sealed blob.
pub const TAG_LEN: usize = 16;

/// Why a key or sealing operation failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    /// The blob is too short, was changed, belongs to another key or another `aad`. Deliberately
    /// one case: the reason is never told.
    #[error("sealed data does not open")]
    Open,
    /// The given key material is not [`KEY_LEN`] bytes long.
    #[error("key must be {KEY_LEN} bytes")]
    KeyLength,
    /// The operating system gave no random bytes for a nonce.
    #[error("no randomness available")]
    Randomness,
    /// The cipher rejected the plaintext as too large.
    #[error("data too large to seal")]
    Seal,
}

/// A secret key. Wiped from memory when dropped; `Debug` prints nothing of it.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct Key([u8; KEY_LEN]);

impl Key {
    /// A key from raw bytes, which should be uniformly random. The caller's copy of the array is
    /// not wiped.
    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Key(bytes)
    }

    /// From a slice that must be exactly [`KEY_LEN`] bytes.
    ///
    /// # Errors
    ///
    /// [`CryptoError::KeyLength`] for any other length.
    pub fn from_slice(bytes: &[u8]) -> Result<Self, CryptoError> {
        let arr: [u8; KEY_LEN] = bytes.try_into().map_err(|_| CryptoError::KeyLength)?;
        Ok(Key(arr))
    }

    /// A sub-key for one purpose: HKDF-SHA256 with this key as input key material, no salt,
    /// `label` as info. Use a versioned, purpose-naming label (`orders.seal.v1`).
    #[allow(
        clippy::expect_used,
        clippy::missing_panics_doc,
        reason = "32 bytes is always a valid HKDF-SHA256 output length"
    )]
    pub fn derive(&self, label: &str) -> Key {
        let mut out = [0u8; KEY_LEN];
        hkdf::Hkdf::<Sha256>::new(None, &self.0)
            .expand(label.as_bytes(), &mut out)
            .expect("32 bytes is a valid HKDF-SHA256 length");
        Key(out)
    }

    /// The older derivation, `HMAC-SHA256(key, label)`: only for keys that already exist this
    /// way. New purposes use [`Key::derive`].
    pub fn derive_hmac(&self, label: &[u8]) -> Key {
        Key(mac(self, label))
    }

    /// The raw bytes, for code that must hand them to another library. Do not log or store them.
    pub fn expose(&self) -> &[u8; KEY_LEN] {
        &self.0
    }
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(<secret>)")
    }
}

/// Seals `plaintext` bound to `aad`: `nonce || ciphertext || tag`, with a fresh random nonce.
///
/// # Errors
///
/// [`CryptoError::Randomness`] if the operating system gives no random bytes, and
/// [`CryptoError::Seal`] if `plaintext` or `aad` is larger than the cipher allows (256 GiB for the
/// plaintext).
#[cfg(feature = "rng")]
pub fn seal(key: &Key, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|_| CryptoError::Randomness)?;
    seal_with_nonce(key, &nonce, aad, plaintext)
}

/// Opens what [`seal`] made with the same key and `aad`.
///
/// # Errors
///
/// [`CryptoError::Open`] for everything that does not open: too short, changed, sealed with another
/// key or bound to another `aad`.
pub fn open(key: &Key, aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let (nonce, body) = sealed
        .split_first_chunk::<NONCE_LEN>()
        .ok_or(CryptoError::Open)?;
    ChaCha20Poly1305::new((&key.0).into())
        .decrypt(nonce.into(), Payload { msg: body, aad })
        .map_err(|_| CryptoError::Open)
}

/// HMAC-SHA256 of `data` under `key`.
#[allow(
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "HMAC takes a key of any length"
)]
pub fn mac(key: &Key, data: &[u8]) -> [u8; 32] {
    let mut m = Hmac::<Sha256>::new_from_slice(&key.0).expect("any key length");
    m.update(data);
    m.finalize().into_bytes().into()
}

/// Equality that takes the same time whatever the contents (different lengths are unequal).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Sealing with a given nonce, for known-answer tests only. A repeated nonce under one key
/// breaks the cipher, so this is not public.
#[cfg_attr(
    not(feature = "rng"),
    allow(dead_code, reason = "used by the feature only")
)]
fn seal_with_nonce(
    key: &Key,
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    // Sealed where it stays, so the text is copied once.
    let mut out = Vec::with_capacity(NONCE_LEN + plaintext.len() + TAG_LEN);
    out.extend_from_slice(nonce);
    out.extend_from_slice(plaintext);
    let (_, body) = out.split_at_mut(NONCE_LEN);
    let tag = ChaCha20Poly1305::new((&key.0).into())
        .encrypt_inout_detached(nonce.into(), aad, body.into())
        .map_err(|_| CryptoError::Seal)?;
    out.extend_from_slice(&tag);
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a failed test should panic")]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Does not compile without the `zeroize` feature of the cipher, which is not on by default.
    #[test]
    fn the_cipher_wipes_its_copy_of_the_key() {
        fn wiped<T: ZeroizeOnDrop>() {}
        wiped::<ChaCha20Poly1305>();
        wiped::<Key>();
    }

    /// RFC 8439 §2.8.2.
    #[test]
    fn rfc8439_aead_vector() {
        let key = Key::from_slice(&(0x80u8..=0x9f).collect::<Vec<_>>()).unwrap();
        let nonce: [u8; 12] = hex("070000004041424344454647").try_into().unwrap();
        let aad = hex("50515253c0c1c2c3c4c5c6c7");
        let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let sealed = seal_with_nonce(&key, &nonce, &aad, pt).unwrap();
        let expected = hex(concat!(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b",
            "1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7",
            "bc3ff4def08e4b7a9de576d26586cec64b6116",
            "1ae10b594f09e26a7e902ecbd0600691"
        ));
        assert_eq!(&sealed[..12], &nonce);
        assert_eq!(&sealed[12..], &expected[..]);
        assert_eq!(open(&key, &aad, &sealed).unwrap(), pt);
    }

    /// Vectors computed independently (Python: hmac/hashlib, and a ChaCha20-Poly1305 written
    /// from RFC 8439 that reproduces the RFC vector above).
    #[test]
    fn platform_vectors() {
        let master = Key::from_bytes(core::array::from_fn(|i| i as u8));
        let label = "test.kit.crypto.seal.v1";
        let derived = master.derive(label);
        assert_eq!(
            derived.expose().to_vec(),
            hex("06a508bb2ab86e0be81d72f5aaab758dfb930442770b34bd4ddfd0d7354e8925")
        );
        assert_eq!(
            master.derive_hmac(label.as_bytes()).expose().to_vec(),
            hex("dd7ac4d19db419bc43f682eeb27abf0262762e29f5815a999ddf362edb6eccee")
        );
        assert_eq!(
            mac(&master, b"hello").to_vec(),
            hex("53c40272a70c15ca4ee0af4df1f155fd6c41e00ce2307d8987ecd4bb36a7e990")
        );
        let nonce: [u8; 12] = core::array::from_fn(|i| i as u8);
        let sealed =
            hex("000102030405060708090a0bf693be5ab431de8f5de6a52a66bbe638e543046c6fc7bbcb1d91c44d");
        assert_eq!(
            seal_with_nonce(&derived, &nonce, b"row-1", b"secret value").unwrap(),
            sealed
        );
        assert_eq!(open(&derived, b"row-1", &sealed).unwrap(), b"secret value");
    }

    #[test]
    fn open_refuses_every_change() {
        let key = Key::from_bytes([7; 32]);
        let nonce = [1; 12];
        let sealed = seal_with_nonce(&key, &nonce, b"a", b"data").unwrap();
        for i in 0..sealed.len() {
            let mut bad = sealed.clone();
            bad[i] ^= 1;
            assert_eq!(open(&key, b"a", &bad), Err(CryptoError::Open), "byte {i}");
        }
        assert_eq!(open(&key, b"b", &sealed), Err(CryptoError::Open));
        assert_eq!(
            open(&Key::from_bytes([8; 32]), b"a", &sealed),
            Err(CryptoError::Open)
        );
        assert_eq!(open(&key, b"a", &sealed[..27]), Err(CryptoError::Open));
        assert_eq!(open(&key, b"a", &[]), Err(CryptoError::Open));
    }

    #[cfg(feature = "rng")]
    #[test]
    fn seal_uses_a_fresh_nonce_each_time() {
        let key = Key::from_bytes([3; 32]);
        let a = seal(&key, b"", b"same").unwrap();
        let b = seal(&key, b"", b"same").unwrap();
        assert_ne!(a[..12], b[..12]);
        assert_eq!(open(&key, b"", &a).unwrap(), b"same");
        assert_eq!(a.len(), NONCE_LEN + 4 + TAG_LEN);
    }

    #[test]
    fn keys_and_compare() {
        let key = Key::from_bytes([9; 32]);
        assert_eq!(format!("{key:?}"), "Key(<secret>)");
        assert_eq!(
            Key::from_slice(&[0; 31]).unwrap_err(),
            CryptoError::KeyLength
        );
        assert_ne!(key.derive("a.v1").expose(), key.derive("b.v1").expose());
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
    }
}
