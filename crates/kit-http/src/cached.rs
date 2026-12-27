//! JSON that a browser or a shared cache may keep and revalidate, and the comparison of
//! `If-None-Match` behind it.

use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::ApiError;

/// Answers with `body` as JSON, a strong `ETag` over its bytes and `cache_control`. When
/// `If-None-Match` in the request `headers` already names that tag, the answer is a 304 with the
/// same two headers and no body.
///
/// With a `public` policy, use it only where the URL alone decides the content: a shared cache may
/// give the answer to anyone who asks for that URL.
///
/// # Errors
///
/// 500 when `body` cannot be written as JSON.
pub fn cached_json<T: Serialize>(
    headers: &HeaderMap,
    body: &T,
    cache_control: &'static str,
) -> Result<Response, ApiError> {
    let bytes =
        serde_json::to_vec(body).map_err(|e| ApiError::logged("response serialization", e))?;
    let tag = body_etag(&Sha256::digest(&bytes));
    let mut resp = if none_match(headers, &tag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let json = HeaderValue::from_static("application/json");
        ([(header::CONTENT_TYPE, json)], bytes).into_response()
    };
    if let Ok(v) = HeaderValue::from_str(&tag) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    Ok(resp)
}

/// Does `If-None-Match`, in any of its lines, name `tag` (or `*`)? A weak validator on either side
/// compares equal here.
pub fn none_match(headers: &HeaderMap, tag: &str) -> bool {
    let tag = opaque(tag);
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|t| t == "*" || opaque(t) == tag)
}

/// An entity tag without its weakness mark.
fn opaque(tag: &str) -> &str {
    tag.strip_prefix("W/").unwrap_or(tag)
}

/// The first 12 bytes of a digest as quoted lowercase hex, in one allocation.
fn body_etag(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut tag = String::with_capacity(26);
    tag.push('"');
    for b in digest.iter().take(12) {
        tag.push(char::from(HEX[usize::from(b >> 4)]));
        tag.push(char::from(HEX[usize::from(b & 15)]));
    }
    tag.push('"');
    tag
}

#[cfg(test)]
mod tests {
    use super::*;

    const POLICY: &str = "private, no-cache";

    fn asking(lines: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for l in lines {
            h.append(
                header::IF_NONE_MATCH,
                HeaderValue::from_str(l).expect("header value"),
            );
        }
        h
    }

    #[test]
    fn the_tag_is_quoted_lowercase_hex_of_twelve_bytes() {
        let digest: Vec<u8> = (0u8..32).map(|i| i.wrapping_mul(37)).collect();
        let expected: String = digest[..12].iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(body_etag(&digest), format!("\"{expected}\""));
    }

    #[tokio::test]
    async fn a_matching_validator_answers_304_with_the_same_policy() {
        let first = cached_json(&HeaderMap::new(), &[1, 2], POLICY).expect("json");
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(first.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(first.headers()[header::CACHE_CONTROL], POLICY);
        let tag = first.headers()[header::ETAG].to_str().expect("ascii");
        for sent in [tag.to_owned(), format!("\"x\", W/{tag}"), "*".to_owned()] {
            let again = cached_json(&asking(&[&sent]), &[1, 2], POLICY).expect("json");
            assert_eq!(again.status(), StatusCode::NOT_MODIFIED, "{sent}");
            assert_eq!(again.headers()[header::ETAG], tag);
            assert_eq!(again.headers()[header::CACHE_CONTROL], POLICY);
        }
        let other = cached_json(&asking(&[tag]), &[1, 3], POLICY).expect("json");
        assert_eq!(other.status(), StatusCode::OK);
        let body = axum::body::to_bytes(other.into_body(), 64)
            .await
            .expect("body");
        assert_eq!(&body[..], b"[1,3]");
    }

    #[test]
    fn a_tag_is_found_in_every_line_weak_or_strong() {
        for lines in [
            &["\"a\""][..],
            &["W/\"a\""],
            &["\"x\", W/\"a\""],
            &["\"x\"", "\"a\""],
            &[" * "],
        ] {
            assert!(none_match(&asking(lines), "\"a\""), "{lines:?}");
            assert!(none_match(&asking(lines), "W/\"a\""), "{lines:?}");
        }
        for lines in [&[][..], &["\"x\""], &["a"], &["\"x\"", "\"y\""]] {
            assert!(!none_match(&asking(lines), "\"a\""), "{lines:?}");
        }
    }
}
