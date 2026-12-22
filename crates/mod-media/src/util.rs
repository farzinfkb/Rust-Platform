//! Extractors and helpers shared by the handlers.

use std::collections::BTreeSet;

use axum::{
    Json,
    extract::FromRequestParts,
    http::{HeaderValue, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use kit_api::Principal;
use kit_db::Uuid;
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

/// The caller as the auth layer resolved it.
pub(crate) struct Caller {
    user: Option<Uuid>,
    perms: BTreeSet<String>,
}

impl Caller {
    pub(crate) fn user(&self) -> Result<Uuid, ApiError> {
        self.user.ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "not_authenticated",
                "Sign in required",
            )
        })
    }

    pub(crate) fn has(&self, perm: &str) -> bool {
        self.perms.contains(perm)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let p = parts.extensions.get::<Principal>();
        Ok(Caller {
            user: p
                .and_then(|p| p.user_id.as_deref())
                .and_then(|s| Uuid::parse_str(s).ok()),
            perms: p.map(|p| p.permissions.clone()).unwrap_or_default(),
        })
    }
}

/// Database failures are logged without parameters (no file names, no PII).
pub(crate) fn db_err(e: sqlx::Error) -> ApiError {
    tracing::error!(error = %e, "media database error");
    ApiError::internal()
}

pub(crate) fn port_err(e: impl std::fmt::Display) -> ApiError {
    tracing::error!(error = %e, "media port error");
    ApiError::internal()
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
