//! `JsonBody<T>`: like `axum::Json` but rejections use the error envelope (422 `validation_failed`).

use axum::{
    Json,
    extract::{
        FromRequest, Request,
        rejection::{BytesRejection, JsonRejection},
    },
    http::StatusCode,
};
use serde::de::DeserializeOwned;

use crate::ApiError;

/// The JSON request body. A body over the router's limit (axum's default is 2 MB) is 413
/// `payload_too_large`; every other rejection is 422 `validation_failed` with one of these codes on
/// `body`: `body_content_type` (not sent as JSON), `body_malformed` (not JSON), `body_fields_invalid`
/// (a field is missing or of the wrong type; which one is not told), else `field_invalid`.
pub struct JsonBody<T>(pub T);

impl<S, T> FromRequest<S> for JsonBody<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(JsonBody(v)),
            Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => Err(too_large()),
            Err(e) => {
                let code = match &e {
                    JsonRejection::MissingJsonContentType(_) => "body_content_type",
                    JsonRejection::JsonSyntaxError(_) => "body_malformed",
                    JsonRejection::JsonDataError(_) => "body_fields_invalid",
                    _ => "field_invalid",
                };
                Err(ApiError::validation().field("body", code))
            }
        }
    }
}

fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        "The request body is too large",
    )
}

/// For handlers that read the raw body as `Result<Bytes, BytesRejection>`: `body?` answers like
/// [`JsonBody`], 413 `payload_too_large` or 422 on `body`.
impl From<BytesRejection> for ApiError {
    fn from(e: BytesRejection) -> Self {
        match e.status() {
            StatusCode::PAYLOAD_TOO_LARGE => too_large(),
            _ => ApiError::validation().field("body", "field_invalid"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{self, Locale};
    use axum::{Router, body::Body, extract::DefaultBodyLimit, middleware, routing::post};
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    async fn status(body: &str, content_type: &str) -> StatusCode {
        let app = Router::new()
            .route("/", post(|_: JsonBody<Vec<u8>>| async {}))
            .layer(DefaultBodyLimit::max(16));
        let req = Request::post("/")
            .header("content-type", content_type)
            .body(Body::from(body.to_owned()))
            .expect("request");
        app.oneshot(req).await.expect("response").status()
    }

    #[tokio::test]
    async fn rejections_map_to_413_and_422() {
        let json = "application/json";
        assert_eq!(status("[1,2]", json).await, StatusCode::OK);
        assert_eq!(
            status("[1,2,3,4,5,6,7,8,9]", json).await,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        for (body, ct) in [("[1,", json), ("{}", json), ("[1]", "text/plain")] {
            assert_eq!(status(body, ct).await, StatusCode::UNPROCESSABLE_ENTITY);
        }
    }

    #[tokio::test]
    async fn the_field_text_is_in_the_callers_language() {
        let app = Router::new()
            .route("/", post(|_: JsonBody<Vec<u8>>| async {}))
            .layer(middleware::from_fn(i18n::localize));
        for (body, ct, code) in [
            ("[1]", "text/plain", "body_content_type"),
            ("[1,", "application/json", "body_malformed"),
            ("{}", "application/json", "body_fields_invalid"),
        ] {
            for locale in [Locale::Fa, Locale::Ar, Locale::En] {
                let req = Request::post("/")
                    .header("content-type", ct)
                    .header("accept-language", locale.code())
                    .body(Body::from(body))
                    .expect("request");
                let resp = app.clone().oneshot(req).await.expect("response");
                let bytes = resp.into_body().collect().await.expect("body").to_bytes();
                let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
                let want = i18n::lookup(code, locale).expect("registered");
                assert_eq!(v["error"]["fields"]["body"][0], want, "{code}");
            }
        }
    }
}
