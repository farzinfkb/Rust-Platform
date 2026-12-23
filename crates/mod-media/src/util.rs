//! Helpers shared by the handlers.

use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use kit_http::ApiError;
use serde::Serialize;

/// Longest stored file name, in characters.
pub(crate) const MAX_FILENAME_CHARS: usize = 255;

/// The file name as display text: control characters and path separators become `_`.
pub(crate) fn clean_filename(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| {
            if c.is_control() || c == '/' || c == '\\' {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// Database failures are logged without parameters (no file names, no PII).
pub(crate) fn db_err(e: sqlx::Error) -> ApiError {
    ApiError::logged("media database error", kit_db::Redacted(&e))
}

pub(crate) fn port_err(e: impl std::fmt::Display) -> ApiError {
    ApiError::logged("media port error", e)
}

/// Storage failures are logged without URLs or object keys.
pub(crate) fn storage_err(e: impl std::fmt::Display) -> ApiError {
    tracing::error!(error = %e, "media storage error");
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "media_storage_error",
        "The file storage did not answer as expected.",
    )
}

pub(crate) fn forbidden() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "permission_denied",
        "Permission denied",
    )
}

pub(crate) fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "media_unavailable",
        "File storage is not available.",
    )
}

pub(crate) fn unprocessable(code: &'static str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code, code)
}

/// 201 with `Location`.
pub(crate) fn created<T: Serialize>(location: &str, body: T) -> Response {
    let mut resp = (StatusCode::CREATED, Json(body)).into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}
