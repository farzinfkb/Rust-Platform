//! Optimistic locking: `ETag: "<version>"` on answers, `If-Match` on updates.
//!
//! A version is a row's counter, zero or more. Compare it under the row's lock, in the transaction that
//! writes:
//!
//! ```
//! use axum::{http::{HeaderMap, StatusCode}, response::Response};
//! use kit_http::{ApiError, etag};
//!
//! async fn rename(headers: HeaderMap) -> Result<Response, ApiError> {
//!     let expected = etag::require_if_match(&headers)?;
//!     let current = 3; // SELECT version … FOR UPDATE
//!     etag::check(Some(expected), current)?;
//!     Ok(etag::with_etag(StatusCode::OK, current + 1, "renamed"))
//! }
//! # let _: axum::Router = axum::Router::new().route("/", axum::routing::put(rename));
//! ```
//!
//! A weak validator (`W/"3"`) is read like a strong one, because proxies weaken the tag when they
//! compress an answer.

use axum::{
    Json,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::ApiError;

/// 412 `precondition_failed`: the item changed since the client read it.
pub fn stale() -> ApiError {
    ApiError::new(
        StatusCode::PRECONDITION_FAILED,
        "precondition_failed",
        "This item changed meanwhile; reload it.",
    )
}

/// The version in `If-Match`, for an update that must not overwrite blindly.
///
/// # Errors
///
/// 428 `precondition_required` without the header; [`stale`] for anything that is no version, `*`
/// included.
pub fn require_if_match(headers: &HeaderMap) -> Result<i32, ApiError> {
    let value = headers.get(header::IF_MATCH).ok_or_else(|| {
        ApiError::new(
            StatusCode::PRECONDITION_REQUIRED,
            "precondition_required",
            "If-Match header is required.",
        )
    })?;
    version(value).ok_or_else(stale)
}

/// The version in `If-Match`, for an update that may also overwrite whatever is there: `None` without the
/// header and for `*`.
///
/// # Errors
///
/// [`stale`] for anything else that is no version.
pub fn optional_if_match(headers: &HeaderMap) -> Result<Option<i32>, ApiError> {
    match headers.get(header::IF_MATCH) {
        None => Ok(None),
        Some(v) if v.as_bytes().trim_ascii() == b"*" => Ok(None),
        Some(v) => version(v).map(Some).ok_or_else(stale),
    }
}

/// Compares what the client expects with the current version; `None` accepts any.
///
/// # Errors
///
/// [`stale`] when they differ.
pub fn check(expected: Option<i32>, current: i32) -> Result<(), ApiError> {
    match expected {
        Some(v) if v != current => Err(stale()),
        _ => Ok(()),
    }
}

/// A JSON answer with `version` as its `ETag`.
pub fn with_etag(status: StatusCode, version: i32, body: impl Serialize) -> Response {
    (status, tag(version), Json(body)).into_response()
}

/// The `ETag` header of `version`, for an answer of another kind than [`with_etag`] makes.
pub fn tag(version: i32) -> [(HeaderName, HeaderValue); 1] {
    // Digits and quotes are always a header value.
    let value = HeaderValue::from_str(&format!("\"{version}\""));
    [(
        header::ETAG,
        value.unwrap_or(HeaderValue::from_static("\"\"")),
    )]
}

fn version(value: &HeaderValue) -> Option<i32> {
    let tag = value.to_str().ok()?.trim();
    let tag = tag.strip_prefix("W/").unwrap_or(tag);
    let digits = tag.trim_matches('"');
    digits.parse().ok().filter(|v| *v >= 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn if_match(value: &[u8]) -> HeaderMap {
        let value = HeaderValue::from_bytes(value).expect("header value");
        HeaderMap::from_iter([(header::IF_MATCH, value)])
    }

    #[test]
    fn a_version_is_read_strong_weak_and_bare() {
        for (value, want) in [("\"3\"", 3), ("W/\"4\"", 4), (" 5 ", 5), ("\"0\"", 0)] {
            let headers = if_match(value.as_bytes());
            assert_eq!(require_if_match(&headers).expect(value), want);
            assert_eq!(optional_if_match(&headers).expect(value), Some(want));
        }
    }

    #[test]
    fn only_the_optional_form_overwrites_blindly() {
        assert_eq!(optional_if_match(&HeaderMap::new()).expect("absent"), None);
        assert_eq!(optional_if_match(&if_match(b" * ")).expect("any"), None);
        let absent = require_if_match(&HeaderMap::new()).expect_err("absent");
        assert_eq!(absent.status, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(absent.code, "precondition_required");
        let any = require_if_match(&if_match(b"*")).expect_err("any");
        assert_eq!(any.status, StatusCode::PRECONDITION_FAILED);
    }

    #[test]
    fn anything_else_is_a_failed_precondition() {
        for junk in [
            &b"abc"[..],
            b"\"\"",
            b"",
            b"-1",
            b"3000000000",
            b"\"1\", \"2\"",
            b"\xff",
        ] {
            let headers = if_match(junk);
            let strict = require_if_match(&headers).expect_err("junk");
            let lenient = optional_if_match(&headers).expect_err("junk");
            for e in [strict, lenient] {
                assert_eq!(e.status, StatusCode::PRECONDITION_FAILED, "{junk:?}");
                assert_eq!(e.code, "precondition_failed");
            }
        }
    }

    #[test]
    fn the_answer_carries_the_version_the_next_update_sends() {
        let answer = with_etag(StatusCode::CREATED, 7, "x");
        assert_eq!(answer.status(), StatusCode::CREATED);
        assert_eq!(answer.headers()[header::ETAG], "\"7\"");
        let sent = if_match(answer.headers()[header::ETAG].as_bytes());
        let expected = Some(require_if_match(&sent).expect("version"));
        assert!(check(expected, 7).is_ok() && check(None, 8).is_ok());
        assert!(check(expected, 8).is_err());
    }
}
