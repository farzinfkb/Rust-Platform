//! `JsonBody<T>`: like `axum::Json` but rejections use the error envelope (422 `validation_failed`).

use axum::{
    Json,
    extract::{FromRequest, Request, rejection::JsonRejection},
};
use serde::de::DeserializeOwned;

use crate::ApiError;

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
