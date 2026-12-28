//! The body of an error answer, and how an application gives it another shape.

use std::collections::BTreeMap;

use axum::{
    body::Body,
    http::{HeaderValue, header},
    response::Response,
};
use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct Envelope<'a> {
    pub(crate) error: &'a ErrorBody,
}

/// What the answer of an [`ApiError`](crate::ApiError) says, in the language of the request. It is kept in the
/// extensions of the response for [`reshape_error`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct ErrorBody {
    /// The stable code.
    pub code: &'static str,
    /// The text for people.
    pub message: String,
    /// Texts per input field; empty when no field is to blame.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, Vec<String>>,
    /// Extra data for programs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

/// Gives the body of an error answer the shape that the clients of an older API expect. `body` gets the error and
/// returns the whole new body. Status and headers stay, and so does every answer that is not an
/// [`ApiError`](crate::ApiError).
///
/// Use it on the routes that need it, inside of layers that compress or sign bodies:
///
/// ```
/// use axum::{Router, middleware::map_response, response::Response, routing::get};
/// use kit_http::{ApiError, reshape_error};
/// use serde_json::json;
///
/// async fn legacy(resp: Response) -> Response {
///     reshape_error(resp, |e| json!({"error": e.message, "code": e.code}))
/// }
/// let app: Router = Router::new()
///     .route("/", get(|| async { ApiError::not_found() }))
///     .layer(map_response(legacy));
/// # let _ = app;
/// ```
pub fn reshape_error(
    mut resp: Response,
    body: impl FnOnce(&ErrorBody) -> serde_json::Value,
) -> Response {
    let Some(new) = resp.extensions().get::<ErrorBody>().map(body) else {
        return resp;
    };
    *resp.body_mut() = Body::from(new.to_string());
    let headers = resp.headers_mut();
    headers.remove(header::CONTENT_LENGTH);
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::reshape_error;
    use crate::ApiError;
    use axum::{
        body::Body,
        http::{Response, StatusCode, header},
        response::IntoResponse,
    };
    use http_body_util::BodyExt;
    use serde_json::json;

    #[tokio::test]
    async fn only_errors_change_and_keep_their_status_and_headers() {
        let e = ApiError::new(StatusCode::TOO_MANY_REQUESTS, "reshape_test", "Slow down")
            .retry_after(7)
            .field("name", "Too long");
        let resp = reshape_error(
            e.into_response(),
            |e| json!({"error": e.message, "code": e.code, "fields": e.fields}),
        );
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.headers()[header::RETRY_AFTER], "7");
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");
        assert!(resp.headers().get(header::CONTENT_LENGTH).is_none());
        let body = resp.into_body().collect().await.expect("body").to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            body,
            json!({"error": "Slow down", "code": "reshape_test", "fields": {"name": ["Too long"]}})
        );

        let other = Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("plain"))
            .expect("response");
        let same = reshape_error(other, |_| json!({}));
        let body = same.into_body().collect().await.expect("body").to_bytes();
        assert_eq!(body, "plain");
    }
}
