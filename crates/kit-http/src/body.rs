//! `JsonBody<T>`: like `axum::Json` but rejections use the error envelope (422 `validation_failed`).

use axum::{
    Json,
    extract::{FromRequest, Request, rejection::JsonRejection},
    http::StatusCode,
};
use serde::de::DeserializeOwned;

use crate::ApiError;

/// The JSON request body. A body over the router's limit (axum's default is 2 MB) is 413
/// `payload_too_large`; every other rejection is 422 `validation_failed` on `body`.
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
            Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "The request body is too large",
            )),
            Err(e) => {
                let detail = match &e {
                    JsonRejection::MissingJsonContentType(_) => {
                        "Content-Type must be application/json"
                    }
                    JsonRejection::JsonSyntaxError(_) => "Malformed JSON",
                    JsonRejection::JsonDataError(_) => "Invalid or missing fields",
                    _ => "Invalid request body",
                };
                Err(ApiError::validation().field("body", detail))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, extract::DefaultBodyLimit, routing::post};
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
}
