//! Extractors and small helpers shared by the handlers.

use std::collections::{HashMap, HashSet};

use axum::{
    extract::{FromRequestParts, Query},
    http::{HeaderMap, StatusCode, header, request::Parts},
};
use kit_api::Principal;
use kit_db::Uuid;
use kit_http::ApiError;
use serde::de::DeserializeOwned;

/// The signed-in staff member as the auth layer resolved it.
pub(crate) struct Caller {
    user: Option<Uuid>,
}

impl Caller {
    /// The user id (401 otherwise; the routes already enforce a permission).
    pub fn user(&self) -> Result<Uuid, ApiError> {
        self.user.ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "not_authenticated",
                "Sign in required",
            )
        })
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let user = parts
            .extensions
            .get::<Principal>()
            .and_then(|p| p.user_id.as_deref())
            .and_then(|s| Uuid::parse_str(s).ok());
        Ok(Caller { user })
    }
}

/// `axum::extract::Query` with rejections in the error envelope.
pub(crate) struct Qs<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for Qs<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(v)) => Ok(Qs(v)),
            Err(_) => Err(ApiError::validation().field("query", "template_invalid")),
        }
    }
}

/// Database failures are logged without parameters (template texts are not logged).
pub(crate) fn db_err(e: sqlx::Error) -> ApiError {
    tracing::error!(error = %e, "notify database error");
    ApiError::internal()
}

pub(crate) fn precondition_failed() -> ApiError {
    ApiError::new(
        StatusCode::PRECONDITION_FAILED,
        "precondition_failed",
        "The template changed meanwhile; reload it.",
    )
}

/// The template version in `If-Match`: `0` means "no override yet". Absent is 428; anything that
/// is not one of our ETags (including `*`) is 412.
pub(crate) fn if_match(headers: &HeaderMap) -> Result<i32, ApiError> {
    let raw = headers.get(header::IF_MATCH).ok_or_else(|| {
        ApiError::new(
            StatusCode::PRECONDITION_REQUIRED,
            "precondition_required",
            "If-Match header is required.",
        )
    })?;
    raw.to_str()
        .ok()
        .map(|s| s.trim().trim_start_matches("W/").trim_matches('"'))
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|v| *v >= 0)
        .ok_or_else(precondition_failed)
}

/// `ETag` text of a template version.
pub(crate) fn etag(version: i32) -> String {
    format!("\"{version}\"")
}

/// `user id -> display name` for the staff in one response: one directory call for the unique
/// ids, display names only (never an e-mail or phone), nothing when the port is not wired or
/// fails (the field is then absent).
pub(crate) async fn staff_names(n: &crate::Notify, ids: Vec<Uuid>) -> HashMap<Uuid, String> {
    let Some(port) = n.users() else {
        return HashMap::new();
    };
    let ids: Vec<Uuid> = ids
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return HashMap::new();
    }
    let found = async {
        let mut conn = n.db().pool().acquire().await.map_err(|e| e.to_string())?;
        port.summaries(&mut conn, &ids)
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    match found {
        Ok(v) => v
            .into_iter()
            .filter_map(|u| {
                let name = u.display_name?.trim().to_owned();
                (!name.is_empty()).then_some((u.id, name))
            })
            .collect(),
        Err(e) => {
            tracing::warn!(error = %e, "notify: staff names unavailable");
            HashMap::new()
        }
    }
}
