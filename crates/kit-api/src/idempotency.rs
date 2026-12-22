//! Reading the `Idempotency-Key` header the same way everywhere.
//!
//! The key is trimmed; it must then be 1..=[`MAX_LEN`] bytes of visible ASCII (`!`..=`~`).
//! A bad key is 422 `validation_failed` with `field_invalid` on `Idempotency-Key`; a missing key
//! on a route that requires one ([`crate::Route::idempotent_required`]) is `field_required`.

use axum::extract::FromRequestParts;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use kit_http::ApiError;

/// The header name, as documented.
pub const HEADER: &str = "Idempotency-Key";
/// Longest accepted key, in bytes.
pub const MAX_LEN: usize = 128;

fn invalid() -> ApiError {
    ApiError::validation().field(HEADER, "field_invalid")
}

/// The key when sent: `Ok(None)` when absent, 422 `field_invalid` when malformed.
pub fn key(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let mut values = headers.get_all(HEADER).iter();
    let Some(v) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(invalid());
    }
    let s = std::str::from_utf8(v.as_bytes())
        .map_err(|_| invalid())?
        .trim();
    if s.is_empty() || s.len() > MAX_LEN || !s.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid());
    }
    Ok(Some(s.to_owned()))
}

/// The key on a route that requires one: 422 `field_required` when absent.
pub fn require_key(headers: &HeaderMap) -> Result<String, ApiError> {
    key(headers)?.ok_or_else(|| ApiError::validation().field(HEADER, "field_required"))
}

/// Extractor for an optional `Idempotency-Key` (see [`key`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotencyKey(pub Option<String>);

/// Extractor for a required `Idempotency-Key` (see [`require_key`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredIdempotencyKey(pub String);

impl<S: Send + Sync> FromRequestParts<S> for IdempotencyKey {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        key(&parts.headers).map(Self)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for RequiredIdempotencyKey {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        require_key(&parts.headers).map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn h(v: &[u8]) -> HeaderMap {
        let mut m = HeaderMap::new();
        m.insert(HEADER, HeaderValue::from_bytes(v).expect("ok"));
        m
    }

    fn field(e: &ApiError) -> Vec<String> {
        e.fields.get(HEADER).cloned().unwrap_or_default()
    }

    #[test]
    fn absent_is_none_and_required_says_so() {
        assert_eq!(key(&HeaderMap::new()).expect("ok"), None);
        let e = require_key(&HeaderMap::new()).expect_err("err");
        assert_eq!(e.code, "validation_failed");
        assert_eq!(field(&e), ["field_required"]);
    }

    #[test]
    fn good_keys_are_trimmed() {
        assert_eq!(
            key(&h(b"  abc-123  ")).expect("ok").as_deref(),
            Some("abc-123")
        );
        assert_eq!(
            require_key(&h(&[b'k'; MAX_LEN])).expect("ok").len(),
            MAX_LEN
        );
    }

    #[test]
    fn bad_keys_are_field_invalid() {
        for v in [
            &b""[..],
            b"   ",
            b"a b",
            b"a\tb",
            &[b'k'; MAX_LEN + 1],
            "کلید".as_bytes(),
            b"\x80",
        ] {
            let e = key(&h(v)).expect_err("err");
            assert_eq!(e.code, "validation_failed", "{v:?}");
            assert_eq!(field(&e), ["field_invalid"], "{v:?}");
        }
        let mut two = h(b"a");
        two.append(HEADER, HeaderValue::from_static("b"));
        assert_eq!(field(&key(&two).expect_err("err")), ["field_invalid"]);
    }
}
