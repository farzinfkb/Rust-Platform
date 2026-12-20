//! Extractors and helpers shared by the handlers.

use std::collections::BTreeSet;

use axum::{
    Json,
    extract::{FromRequestParts, Query},
    http::{HeaderValue, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use kit_api::Principal;
use kit_db::Uuid;
use kit_http::ApiError;
use serde::{Serialize, de::DeserializeOwned};

/// The caller as the auth layer resolved it.
pub(crate) struct Caller {
    user: Option<Uuid>,
    perms: BTreeSet<String>,
}

impl Caller {
    pub fn user(&self) -> Result<Uuid, ApiError> {
        self.user.ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "not_authenticated",
                "Sign in required",
            )
        })
    }

    pub fn has(&self, perm: &str) -> bool {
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

/// `axum::extract::Query` with rejections in the error envelope.
pub(crate) struct Qs<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for Qs<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(v)) => Ok(Qs(v)),
            Err(_) => Err(ApiError::validation().field("query", "field_invalid")),
        }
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

/// A path id that does not parse cannot exist: 404.
pub(crate) fn parse_id(s: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(s).map_err(|_| ApiError::not_found())
}

/// 201 with `Location`.
pub(crate) fn created<T: Serialize>(location: &str, body: T) -> Response {
    let mut resp = (StatusCode::CREATED, Json(body)).into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}
